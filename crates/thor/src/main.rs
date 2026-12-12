//! `thor`: run the agent inline in your terminal.
//!
//! The model's reply goes to stdout; everything else (header, tool rows,
//! permission questions, totals) goes to stderr, so `thor "…" > out.md`
//! captures the answer only.

mod acp;
mod auth_ui;
mod store;

use clap::{Parser, Subcommand};
use futures::future::BoxFuture;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Instant;
use thor_core::agent::{Agent, Ask, Host};
use thor_core::config::{Config, Endpoint};
use thor_core::events::{Decision, EventKind, StopReason};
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
    /// Save, list or remove endpoint API keys. Without a subcommand, opens a picker.
    Auth {
        #[command(subcommand)]
        action: Option<AuthCmd>,
    },
    /// Speak the Agent Client Protocol on stdin/stdout, for editors.
    Acp {
        /// Endpoint to use, by name.
        #[arg(long, short)]
        endpoint: Option<String>,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Show where each endpoint gets its key.
    List,
    /// Save a key for an endpoint. Prompts (masked) on a terminal, else reads stdin.
    Set {
        /// Endpoint name. Without one on a terminal, pick from a list.
        name: Option<String>,
    },
    /// Remove the saved key for an endpoint.
    Logout { name: String },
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
        Some(Cmd::Auth { action }) => return auth_cmd(&cfg, action, p),
        Some(Cmd::Acp { endpoint }) => {
            cfg.pick(endpoint.as_deref())?;
            return acp::serve(cfg, endpoint).await;
        }
        None => {}
    }

    let cwd = match args.cwd {
        Some(d) => std::fs::canonicalize(&d).map_err(|e| anyhow::anyhow!("{}: {e}", d.display()))?,
        None => std::env::current_dir()?,
    };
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
    if interactive && agent.endpoint.api_key().is_none() {
        eprintln!("{}", p.dim(&format!("  no API key for {} · /auth to set one", agent.endpoint.name)));
    }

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
            if slash(cmd, &mut agent, &cfg, p, &host) {
                break;
            }
            continue;
        }
        if interactive && agent.endpoint.api_key().is_none() {
            // Ask now rather than failing the turn; the prompt runs once a key is saved.
            if !host.can_take_over() || !tokio::task::block_in_place(|| auth_ui::set_key(p, &agent.endpoint))? {
                eprintln!("{}", p.dim("  not sent: no API key · /auth to set one"));
                continue;
            }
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

fn outcome_failed(stop: Option<StopReason>) -> bool {
    !matches!(stop, Some(StopReason::EndTurn))
}

/// Handle `/command` lines. Returns true to quit.
fn slash(cmd: &str, agent: &mut Agent, cfg: &Config, p: Painter, host: &Cli) -> bool {
    let mut parts = cmd.split_whitespace();
    match parts.next().unwrap_or("") {
        "quit" | "exit" | "q" => return true,
        "auth" | "login" | "key" => {
            if !host.can_take_over() {
                eprintln!("{}", p.dim("  /auth needs a terminal; use `thor auth set NAME`"));
            } else if let Err(e) = tokio::task::block_in_place(|| auth_ui::menu(p, cfg, Some(&agent.endpoint.name))) {
                eprintln!("{} {e:#}", p.red("error:"));
            }
        }
        "endpoint" => match parts.next() {
            None if host.can_take_over() => {
                let names: Vec<&str> = cfg.names().collect();
                let rows: Vec<String> = cfg
                    .endpoints
                    .iter()
                    .map(|e| format!("{:<w$}  {}", e.name, p.dim(&e.base_url), w = names.iter().map(|n| n.len()).max().unwrap_or(4)))
                    .collect();
                let start = names.iter().position(|n| *n == agent.endpoint.name).unwrap_or(0);
                match tokio::task::block_in_place(|| auth_ui::pick_endpoint(p, &rows, start)) {
                    Ok(Some(i)) => {
                        let ep = &cfg.endpoints[i];
                        agent.endpoint = ep.clone();
                        eprintln!("{}", p.dim(&format!("  endpoint {} · {}", ep.name, ep.base_url)));
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("{} {e}", p.red("error:")),
                }
            }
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
        _ => eprintln!("{}", p.dim("  /endpoint [NAME] · /auth · /clear · /quit")),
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
    /// Asks the reader thread for one more line. The thread only touches
    /// stdin when asked, so raw-mode pickers can read keys without a race.
    want: std::sync::mpsc::Sender<()>,
    /// A line was asked for and has not arrived (e.g. the wait was cancelled).
    waiting: bool,
    /// Model text is mid-line on stdout.
    text_open: bool,
}

impl Cli {
    fn new(p: Painter, interactive: bool) -> Self {
        let (tx, lines) = mpsc::unbounded_channel();
        let (want, want_rx) = std::sync::mpsc::channel::<()>();
        if interactive {
            // A blocking reader thread; the channel closes on EOF (Ctrl+D).
            std::thread::spawn(move || {
                while want_rx.recv().is_ok() {
                    let mut buf = String::new();
                    if !std::io::stdin().read_line(&mut buf).is_ok_and(|n| n > 0) || tx.send(buf).is_err() {
                        break;
                    }
                }
            });
        }
        Self { p, interactive, lines, want, waiting: false, text_open: false }
    }

    async fn next_line(&mut self) -> Option<String> {
        if !self.waiting {
            self.want.send(()).ok()?;
            self.waiting = true;
        }
        let line = self.lines.recv().await;
        self.waiting = false;
        line
    }

    /// Whether a full-terminal picker may read keys now: both ends are a
    /// terminal and no line read is in flight.
    fn can_take_over(&self) -> bool {
        self.interactive && !self.waiting && std::io::stderr().is_terminal()
    }

    async fn read_prompt(&mut self) -> Option<String> {
        eprint!("{} ", self.p.red("›"));
        let _ = std::io::stderr().flush();
        tokio::select! {
            l = self.next_line() => l.map(|s| s.trim_end_matches(['\n', '\r']).to_owned()),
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
                let Some(line) = self.next_line().await else {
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

/// `thor auth …`.
fn auth_cmd(cfg: &Config, action: Option<AuthCmd>, p: Painter) -> anyhow::Result<()> {
    let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    match action {
        Some(AuthCmd::List) => auth_ui::list(Painter::detect(false), cfg),
        Some(AuthCmd::Logout { name }) => {
            cfg.endpoint(&name)?;
            if thor_core::auth::remove(&name)? {
                eprintln!("removed the saved key for {name}");
            } else {
                eprintln!("{name} has no saved key");
            }
        }
        Some(AuthCmd::Set { name: Some(name) }) if !tty => {
            cfg.endpoint(&name)?;
            let mut key = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut key)?;
            let path = thor_core::auth::set(&name, &key)?;
            eprintln!("saved the key for {name} in {}", path.display());
        }
        Some(AuthCmd::Set { name: Some(name) }) => {
            auth_ui::set_key(p, cfg.endpoint(&name)?)?;
        }
        Some(AuthCmd::Set { name: None }) | None => {
            if !tty {
                anyhow::bail!("no terminal for the picker; use `thor auth set NAME` with the key on stdin");
            }
            auth_ui::menu(p, cfg, cfg.default_endpoint.as_deref())?;
        }
    }
    Ok(())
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
    }
}
