//! `thor`: run the agent inline in your terminal.
//!
//! The model's reply goes to stdout; everything else (header, tool rows,
//! permission questions, totals) goes to stderr, so `thor "…" > out.md`
//! captures the answer only.

mod acp;
mod store;

use clap::{Parser, Subcommand};
use futures::future::BoxFuture;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use thor_core::agent::{Agent, Ask, Host};
use thor_core::config::{Config, Endpoint};
use thor_core::events::{Decision, EventKind, StopReason};
use thor_core::mcp::{self, McpClients};
use thor_core::permissions::Rules;
use thor_core::term::Painter;
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(name = "thor", version, about = "Run a coding agent against the endpoints your operator configured")]
struct Args {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Endpoint to use, by name (see `thor endpoints`). Defaults to the operator's default.
    #[arg(long, short)]
    endpoint: Option<String>,
    /// Continue a saved session by id or unique id prefix.
    #[arg(long, short)]
    resume: Option<String>,
    /// Operator config. Default: $THOR_CONFIG, /etc/thor/thord.toml, ~/.config/thor/thord.toml.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Working directory for the agent. Default: the current directory.
    #[arg(long, short = 'C')]
    cwd: Option<PathBuf>,
    /// The prompt. Without one, thor reads prompts interactively (or all of stdin when piped).
    prompt: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the endpoints you can pick from.
    Endpoints,
    /// Probe each endpoint with a fake key; no model calls.
    SelfTest,
    /// List saved sessions.
    Sessions,
    /// Speak the Agent Client Protocol on stdin/stdout, for editors.
    Acp {
        /// Endpoint to use, by name.
        #[arg(long, short)]
        endpoint: Option<String>,
    },
    /// MCP servers: from the operator config, ~/.config/thor/mcp.json and ./.mcp.json.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
}

#[derive(Subcommand)]
enum McpCmd {
    /// Start the configured servers and list their tools.
    List,
    /// Trust the working directory's .mcp.json as it is now, so its servers start.
    Trust,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let p = Painter::detect(true);
    if let Err(e) = run(args, p).await {
        eprintln!("{} {e:#}", p.red("error:"));
        std::process::exit(1);
    }
}

async fn run(args: Args, p: Painter) -> anyhow::Result<()> {
    let (cfg, cfg_path) = Config::load(args.config.as_deref())?;
    let _sandbox = thor_core::sandbox::init(thor_core::sandbox::Sandbox::from_config(&cfg.sandbox)?);
    match args.cmd {
        Some(Cmd::Endpoints) => {
            print_endpoints(&cfg, &cfg_path, Painter::detect(false));
            return Ok(());
        }
        Some(Cmd::SelfTest) => return self_test(&cfg, p).await,
        Some(Cmd::Sessions) => return list_sessions(p),
        Some(Cmd::Acp { endpoint }) => {
            cfg.pick(endpoint.as_deref())?;
            return acp::serve(cfg, endpoint).await;
        }
        Some(Cmd::Mcp { cmd }) => return mcp_command(cmd, &cfg, &resolve_cwd(args.cwd)?, p).await,
        None => {}
    }

    let cwd = resolve_cwd(args.cwd)?;
    let rules = Rules::load_user()?;

    let saved = match &args.resume {
        Some(prefix) => Some(store::load(prefix)?),
        None => None,
    };
    let choice = args.endpoint.as_deref().or(saved.as_ref().map(|s| s.endpoint.as_str()));
    let endpoint = cfg.pick(choice)?.clone();

    let interactive = std::io::stdin().is_terminal();
    let mut first = args.prompt.join(" ");
    if first.trim().is_empty() && !interactive {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
        first = s;
    }

    let mut agent = Agent::new(thor_core::http_client(), endpoint, cwd, rules);
    let id = match saved {
        Some(s) => {
            agent.history = s.history;
            agent.usage.input_tokens = s.input_tokens;
            agent.usage.output_tokens = s.output_tokens;
            s.id
        }
        None => store::new_id(),
    };

    header(p, &agent, &id);
    let mut host = Cli::new(p, interactive);
    agent.mcp = start_mcp(&cfg, &agent.cwd, &mut host).await?;

    let mut next = if first.trim().is_empty() { None } else { Some(first) };
    loop {
        let text = match next.take() {
            Some(t) => t,
            None if !interactive => break,
            None => match host.read_prompt().await {
                Some(t) if t.trim().is_empty() => continue,
                Some(t) => t,
                None => break,
            },
        };
        if let Some(cmd) = text.trim().strip_prefix('/') {
            if slash(cmd, &mut agent, &cfg, p) {
                break;
            }
            continue;
        }
        let started = Instant::now();
        let outcome = tokio::select! {
            r = agent.run(&text, &mut host) => Some(r),
            _ = tokio::signal::ctrl_c() => None,
        };
        host.end_text();
        let stop = match outcome {
            None => {
                agent.repair();
                eprintln!("{}", p.dim("  stopped"));
                Some(StopReason::Stopped)
            }
            Some(Ok(s)) => Some(s),
            Some(Err(_)) => None, // already printed as an error event
        };
        if stop == Some(StopReason::MaxTurns) {
            eprintln!("{}", p.red(&format!("  stopped after {} model calls", thor_core::agent::MAX_TURNS)));
        }
        store::save(&id, &agent)?;
        footer(p, &agent, &id, started);
        if !interactive {
            if outcome_failed(stop) {
                std::process::exit(1);
            }
            break;
        }
    }
    Ok(())
}

fn resolve_cwd(dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    Ok(match dir {
        Some(d) => std::fs::canonicalize(&d).map_err(|e| anyhow::anyhow!("{}: {e}", d.display()))?,
        None => std::env::current_dir()?,
    })
}

/// Start the session's MCP servers and print a line for each. An untrusted
/// project `.mcp.json` is offered for approval on a terminal and skipped
/// otherwise.
async fn start_mcp(cfg: &Config, cwd: &Path, host: &mut Cli) -> anyhow::Result<Option<Arc<McpClients>>> {
    let p = host.p;
    let mut trust = mcp::Trust::load_user();
    let mut loaded = mcp::load(&cfg.mcp_servers, Some(cwd), &trust);
    for problem in &loaded.problems {
        eprintln!("  {} {problem}", p.red("mcp:"));
    }
    if let Some(u) = loaded.untrusted.clone() {
        if host.interactive && host.confirm_project_mcp(&u).await {
            trust.trust(&u.path, &u.content)?;
            loaded.accept_untrusted();
        } else {
            eprintln!(
                "{}",
                p.dim(&format!(
                    "  mcp: {} is not trusted; its servers were not started (thor mcp trust)",
                    tilde(&u.path)
                ))
            );
        }
    }
    if loaded.entries.is_empty() {
        return Ok(None);
    }
    let opts = mcp::StartOptions::new(thor_core::http_client(), Some(cwd.to_path_buf()));
    let clients = McpClients::start(loaded.entries, &opts).await;
    print_mcp_lines(&clients, p);
    Ok(Some(Arc::new(clients)))
}

fn print_mcp_lines(clients: &McpClients, p: Painter) {
    for s in clients.status() {
        match &s.error {
            None => {
                let n = s.tools.len();
                eprintln!("{}", p.dim(&format!("  mcp {} · {n} tool{}", s.name, if n == 1 { "" } else { "s" })));
            }
            Some(e) => eprintln!("{} {}", p.dim(&format!("  mcp {} ·", s.name)), p.red(&one_line(e))),
        }
    }
    for w in &clients.warnings {
        eprintln!("{}", p.dim(&format!("  mcp: {w}")));
    }
}

/// `thor mcp list` and `thor mcp trust`.
async fn mcp_command(cmd: McpCmd, cfg: &Config, cwd: &Path, p: Painter) -> anyhow::Result<()> {
    let mut trust = mcp::Trust::load_user();
    let loaded = mcp::load(&cfg.mcp_servers, Some(cwd), &trust);
    for problem in &loaded.problems {
        eprintln!("{} {problem}", p.red("error:"));
    }
    match cmd {
        McpCmd::Trust => {
            let Some(u) = loaded.untrusted else {
                let file = cwd.join(".mcp.json");
                if file.exists() {
                    eprintln!("{} is already trusted", tilde(&file));
                } else {
                    eprintln!("no {} here", tilde(&file));
                }
                return Ok(());
            };
            trust.trust(&u.path, &u.content)?;
            println!("trusted {}; these servers will start with thor sessions here:", tilde(&u.path));
            for (name, target) in &u.servers {
                println!("  {name}  {target}");
            }
        }
        McpCmd::List => {
            let untrusted = loaded.untrusted.clone();
            if loaded.entries.is_empty() && untrusted.is_none() {
                println!("no MCP servers configured (see `.mcp.json`, ~/.config/thor/mcp.json, [mcp_servers])");
                return Ok(());
            }
            let opts = mcp::StartOptions::new(thor_core::http_client(), Some(cwd.to_path_buf()));
            let clients = McpClients::start(loaded.entries, &opts).await;
            for s in clients.status() {
                let state = match &s.error {
                    None => format!("{} tool{}", s.tools.len(), if s.tools.len() == 1 { "" } else { "s" }),
                    Some(e) => p.red(&format!("error: {}", one_line(e))),
                };
                println!("{}  {}  {}", p.bold(&s.name), p.dim(&format!("{} · {} · {}", s.source.name(), s.transport, s.target)), state);
                for t in &s.tools {
                    println!("    {}  {}", t.name, p.dim(&one_line(&t.description)));
                }
            }
            for w in &clients.warnings {
                println!("{}", p.dim(w));
            }
            if let Some(u) = untrusted {
                println!("{}", p.dim(&format!("{} is not trusted (thor mcp trust); not started:", tilde(&u.path))));
                for (name, target) in &u.servers {
                    println!("{}", p.dim(&format!("  {name}  {target}")));
                }
            }
        }
    }
    Ok(())
}

fn outcome_failed(stop: Option<StopReason>) -> bool {
    !matches!(stop, Some(StopReason::EndTurn))
}

/// Handle `/command` lines. Returns true to quit.
fn slash(cmd: &str, agent: &mut Agent, cfg: &Config, p: Painter) -> bool {
    let mut parts = cmd.split_whitespace();
    match parts.next().unwrap_or("") {
        "quit" | "exit" | "q" => return true,
        "endpoint" => match parts.next() {
            None => {
                for name in cfg.names() {
                    let mark = if name == agent.endpoint.name { "*" } else { " " };
                    eprintln!("  {mark} {name}");
                }
            }
            Some(name) => match cfg.pick(Some(name)) {
                Ok(ep) => {
                    agent.endpoint = ep.clone();
                    eprintln!("{}", p.dim(&format!("  endpoint {} · {}", ep.name, ep.base_url)));
                }
                Err(e) => eprintln!("{} {e}", p.red("error:")),
            },
        },
        "clear" => {
            agent.history.clear();
            eprintln!("{}", p.dim("  history cleared"));
        }
        _ => eprintln!("{}", p.dim("  /endpoint [NAME] · /clear · /quit")),
    }
    false
}

fn header(p: Painter, agent: &Agent, id: &str) {
    eprintln!(
        "{} {}",
        p.red(&p.bold("thor")),
        p.dim(&format!(
            "{} · endpoint {} · {} · {} · session {id}",
            env!("CARGO_PKG_VERSION"),
            agent.endpoint.name,
            agent.endpoint.base_url,
            tilde(&agent.cwd),
        ))
    );
}

fn footer(p: Painter, agent: &Agent, id: &str, started: Instant) {
    let s = started.elapsed().as_secs();
    eprintln!(
        "{}",
        p.dim(&format!(
            "{} in · {} out · {:02}:{:02}:{:02} · resume with thor --resume {id}",
            group(agent.usage.input_tokens),
            group(agent.usage.output_tokens),
            s / 3600,
            s / 60 % 60,
            s % 60
        ))
    );
}

/// 12431 -> "12,431".
fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn tilde(path: &std::path::Path) -> String {
    if let Some(h) = thor_core::home_dir()
        && let Ok(rest) = path.strip_prefix(&h)
    {
        return format!("~/{}", rest.display()).trim_end_matches('/').to_owned();
    }
    path.display().to_string()
}

fn print_endpoints(cfg: &Config, path: &std::path::Path, p: Painter) {
    let default = cfg.pick(None).map(|e| e.name.clone()).unwrap_or_default();
    let w = cfg.names().map(str::len).max().unwrap_or(4).max(4);
    println!("  {:<w$}  {:<9}  {}", p.dim("NAME"), p.dim("PROTOCOL"), p.dim("BASE URL"));
    for ep in &cfg.endpoints {
        let mark = if ep.name == default { p.red("*") } else { " ".into() };
        println!("{mark} {:<w$}  {:<9}  {}", ep.name, protocol_name(ep), ep.base_url);
    }
    println!(
        "{}",
        p.dim(&format!("* default, set by the operator in {} · pick one with --endpoint NAME", path.display()))
    );
}

fn protocol_name(ep: &Endpoint) -> &'static str {
    match ep.protocol {
        thor_core::config::Protocol::Anthropic => "anthropic",
        thor_core::config::Protocol::Openai => "openai",
    }
}

async fn self_test(cfg: &Config, p: Painter) -> anyhow::Result<()> {
    eprintln!("{}", p.dim("probing each endpoint with a fake key; no model calls"));
    let probes = thor_core::selftest::run(&thor_core::http_client(), cfg).await;
    let mut bad = false;
    for pr in &probes {
        let tag = match pr.status {
            thor_core::selftest::Status::Ok => p.dim("ok  "),
            thor_core::selftest::Status::Warn => p.red("WARN"),
            thor_core::selftest::Status::Error => {
                bad = true;
                p.red("ERR ")
            }
        };
        eprintln!("  {tag} {:<16} {} {}", pr.endpoint, pr.detail, p.dim(&format!("{} ms", pr.ms)));
    }
    if bad {
        std::process::exit(1);
    }
    Ok(())
}

fn list_sessions(p: Painter) -> anyhow::Result<()> {
    let list = store::list()?;
    if list.is_empty() {
        eprintln!("{}", p.dim("no saved sessions"));
    }
    for s in list {
        println!("{}  {}  {:<12}  {}", s.id, s.updated_at[..16].replace('T', " "), s.endpoint, s.title);
    }
    Ok(())
}

/// The terminal host: prints events and asks permission on stdin.
struct Cli {
    p: Painter,
    interactive: bool,
    lines: mpsc::UnboundedReceiver<String>,
    /// Model text is mid-line on stdout.
    text_open: bool,
}

impl Cli {
    fn new(p: Painter, interactive: bool) -> Self {
        let (tx, lines) = mpsc::unbounded_channel();
        if interactive {
            // A blocking reader thread; the channel closes on EOF (Ctrl+D).
            std::thread::spawn(move || {
                let mut buf = String::new();
                while std::io::stdin().read_line(&mut buf).is_ok_and(|n| n > 0) {
                    if tx.send(std::mem::take(&mut buf)).is_err() {
                        break;
                    }
                }
            });
        }
        Self { p, interactive, lines, text_open: false }
    }

    /// Ask whether to start the servers in a project `.mcp.json`.
    async fn confirm_project_mcp(&mut self, u: &mcp::Untrusted) -> bool {
        let p = self.p;
        eprintln!("  {} {} wants to start MCP servers:", p.red_tag(" MCP "), tilde(&u.path));
        for (name, target) in &u.servers {
            eprintln!("        {name}  {}", p.dim(target));
        }
        eprint!("        they run as you, outside the sandbox. trust this file? {} yes {} no {} ", p.bold("[y]"), p.bold("[n]"), p.red("›"));
        let _ = std::io::stderr().flush();
        let answer = tokio::select! {
            l = self.lines.recv() => l.unwrap_or_default(),
            _ = tokio::signal::ctrl_c() => String::new(),
        };
        matches!(answer.trim(), "y" | "yes")
    }

    async fn read_prompt(&mut self) -> Option<String> {
        eprint!("{} ", self.p.red("›"));
        let _ = std::io::stderr().flush();
        tokio::select! {
            l = self.lines.recv() => l.map(|s| s.trim_end_matches(['\n', '\r']).to_owned()),
            _ = tokio::signal::ctrl_c() => { eprintln!(); None }
        }
    }

    fn end_text(&mut self) {
        if self.text_open {
            println!();
            let _ = std::io::stdout().flush();
            self.text_open = false;
        }
    }
}

impl Host for Cli {
    fn emit(&mut self, ev: EventKind) {
        let p = self.p;
        match ev {
            EventKind::TextDelta { text } => {
                print!("{text}");
                let _ = std::io::stdout().flush();
                self.text_open = !text.ends_with('\n');
            }
            EventKind::ToolCall { tool, summary, .. } => {
                self.end_text();
                eprintln!("  {} {}", p.red(&format!("{tool:<5}")), one_line(&summary));
            }
            EventKind::ToolResult { ok, summary, .. } => {
                let s = format!("        {}", one_line(&summary));
                eprintln!("{}", if ok { p.dim(&s) } else { p.red(&s) });
            }
            EventKind::PermissionRequest { tool, summary, rule, .. } => {
                self.end_text();
                let why = match rule {
                    Some(r) => format!("rule {r}"),
                    None => "no rule matched".into(),
                };
                eprintln!("  {} {tool} {}  {}", p.red_tag(" ASK "), one_line(&summary), p.dim(&why));
            }
            EventKind::Error { message } => {
                self.end_text();
                eprintln!("{} {message}", p.red("error:"));
            }
            _ => {}
        }
    }

    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision> {
        Box::pin(async move {
            let p = self.p;
            if !self.interactive {
                eprintln!("{}", p.dim("        denied: no terminal to ask on (add an allow rule to permissions.toml)"));
                return Decision::Deny;
            }
            loop {
                eprint!(
                    "        {} allow once  {} always allow {}  {} deny {} ",
                    p.bold("[a]"),
                    p.bold("[A]"),
                    ask.always_pattern,
                    p.bold("[d]"),
                    p.red("›")
                );
                let _ = std::io::stderr().flush();
                let Some(line) = self.lines.recv().await else {
                    eprintln!();
                    return Decision::Deny;
                };
                if let Some(d) = parse_answer(&line) {
                    return d;
                }
            }
        })
    }
}

fn parse_answer(line: &str) -> Option<Decision> {
    match line.trim() {
        "a" | "y" | "yes" => Some(Decision::AllowOnce),
        "A" | "always" => Some(Decision::AllowAlways),
        "d" | "n" | "no" | "D" => Some(Decision::Deny),
        _ => None,
    }
}

fn one_line(s: &str) -> String {
    let first = s.lines().next().unwrap_or("");
    let cut = thor_core::truncate(first, 160);
    if cut.len() < s.len() { format!("{cut}…") } else { cut.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_thousands() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1208), "1,208");
        assert_eq!(group(1234567), "1,234,567");
    }

    #[test]
    fn answers() {
        assert_eq!(parse_answer("a\n"), Some(Decision::AllowOnce));
        assert_eq!(parse_answer("A"), Some(Decision::AllowAlways));
        assert_eq!(parse_answer(" d "), Some(Decision::Deny));
        assert_eq!(parse_answer("x"), None);
    }

    #[test]
    fn one_line_cuts() {
        assert_eq!(one_line("a\nb"), "a…");
        assert_eq!(one_line("abc"), "abc");
    }

    #[test]
    fn prompt_and_subcommands_parse() {
        let a = Args::try_parse_from(["thor", "-e", "pxpipe", "fix", "the", "bug"]).unwrap();
        assert_eq!(a.prompt.join(" "), "fix the bug");
        assert_eq!(a.endpoint.as_deref(), Some("pxpipe"));
        assert!(matches!(Args::try_parse_from(["thor", "endpoints"]).unwrap().cmd, Some(Cmd::Endpoints)));
        assert!(matches!(
            Args::try_parse_from(["thor", "-C", "/tmp", "mcp", "list"]).unwrap().cmd,
            Some(Cmd::Mcp { cmd: McpCmd::List })
        ));
    }
}
