//! `thor`: run the agent inline in your terminal.
//!
//! The model's reply goes to stdout; everything else (header, tool rows,
//! permission questions, totals) goes to stderr, so `thor "…" > out.md`
//! captures the answer only.

mod acp;
mod auth_ui;
mod holding;
mod prompt_ui;
mod setup_ui;
mod tui;

use clap::{Parser, Subcommand};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use thor_core::tool::secret::{Kept, Vault};
use thor_core::agent::{Agent, Ask, Elicit, ElicitMode, Elicited, Host};
use thor_core::config::{Config, Endpoint};
use thor_core::events::{Decision, EventKind, StopReason};
use thor_core::lease::{Holder, Lease, Watch};
use thor_core::mcp::{self, McpClients};
use thor_core::permissions::Rules;
use thor_core::store::{Interface, Meta, Recorder, Saved, State, Store, StoreError};
use thor_core::term::Painter;
use tokio::sync::mpsc;
use tui::{say, say_out};

#[derive(Parser)]
#[command(
    name = "thor",
    version,
    about = "Run a coding agent against the endpoints in your thor.toml"
)]
struct Args {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Endpoint to use, by name (see `thor endpoints`). Defaults to the config's default.
    #[arg(long, short)]
    endpoint: Option<String>,
    /// Model to use for this session, instead of the endpoint's default.
    #[arg(long, short)]
    model: Option<String>,
    /// Continue a saved session by id or unique id prefix.
    #[arg(long, short)]
    resume: Option<String>,
    /// With --resume: take the session even if another device holds it. That
    /// device is cut off and its running turn stops.
    #[arg(long, requires = "resume")]
    claim: bool,
    /// Config file. Default: $THOR_CONFIG, ~/.config/thor/thor.toml, /etc/thor/thord.toml (read-only).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Working directory for the agent. Default: the current directory.
    #[arg(long, short = 'C')]
    cwd: Option<PathBuf>,
    /// Work without the network: tools that need it are listed as offline
    /// and refuse to run. Local models, system tools and skills still work.
    #[arg(long, global = true)]
    offline: bool,
    /// The prompt. Without one, thor reads prompts interactively (or all of stdin when piped).
    prompt: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the endpoints you can pick from, or add, remove and edit them.
    Endpoints {
        #[command(subcommand)]
        action: Option<EpCmd>,
    },
    /// Add a provider step by step: Anthropic, OpenAI, OpenRouter, Ollama or a custom URL.
    Setup,
    /// List the models an endpoint offers.
    Models {
        /// Endpoint name. Defaults to the config's default.
        name: Option<String>,
    },
    /// Probe each endpoint with a fake key; no model calls.
    SelfTest,
    /// List saved sessions.
    Sessions,
    /// Download a release of thor and thord from github.com/team-mirae/thor and
    /// install it over these binaries. It applies the next time they start.
    Update {
        /// A release tag (v0.2.0) or a commit sha a release was built from. Default: the latest release.
        version: Option<String>,
        /// Only say which release that is; install nothing.
        #[arg(long)]
        check: bool,
    },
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
    /// MCP servers: from thor.toml, ~/.config/thor/mcp.json and ./.mcp.json.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Tools from every source: system, skills, MCP, courier, secrets, subagents.
    Tool {
        #[command(subcommand)]
        cmd: ToolCmd,
    },
}

#[derive(Subcommand)]
enum ToolCmd {
    /// List every tool a session here would have: id, source, network,
    /// sandbox, state, where it comes from and the rule that applies.
    List {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Check a skill folder: its SKILL.md, the tools it asks for and the
    /// courier routes it brings. Prints what each would look like to the
    /// model. Exits 1 when something stops it from working.
    Check {
        /// The folder holding SKILL.md. Default: the current directory.
        path: Option<PathBuf>,
    },
    /// Bring tools in: a skill folder, an OpenAPI document, or another
    /// client's MCP server list.
    Import {
        #[command(subcommand)]
        what: ImportCmd,
    },
    /// Trust a courier manifest that came with the project, as it is now,
    /// so its routes are offered.
    Trust {
        /// The courier.toml to trust.
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum ImportCmd {
    /// Copy a skill folder (Claude, ChatGPT/Codex or thor: the same
    /// format) into ~/.config/thor/skills, after checking it.
    Skill {
        dir: PathBuf,
        /// Replace a skill of the same name.
        #[arg(long)]
        force: bool,
    },
    /// Turn an OpenAPI 3 JSON document (what ChatGPT Actions use) into a
    /// courier service in ~/.config/thor/courier.toml.
    Openapi {
        /// A file, or an http(s) URL to fetch it from.
        source: String,
        /// Name of the service: its tools are courier.NAME.<operation>.
        #[arg(long)]
        name: String,
        /// The key its credential is read from. Default: the service name.
        #[arg(long)]
        key: Option<String>,
        /// Base URL, when the document names none or the wrong one.
        #[arg(long)]
        base: Option<String>,
    },
    /// Add the MCP servers of a Claude Desktop, Claude Code or Codex config
    /// to ~/.config/thor/mcp.json.
    Mcp {
        file: PathBuf,
        /// Replace servers of the same name.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum McpCmd {
    /// Start the configured servers and list their tools.
    List,
    /// Trust the working directory's .mcp.json as it is now, so its servers start.
    Trust,
    /// Log in to an HTTP server that asks for it (OAuth). Prints a link to
    /// open; thor never opens a browser itself.
    Login { name: String },
    /// Forget the login saved for a server.
    Logout { name: String },
}

#[derive(Subcommand)]
enum EpCmd {
    /// Add an endpoint without prompts (see `thor setup` for the guided way).
    Add {
        name: String,
        /// Base URL, e.g. https://api.anthropic.com or http://127.0.0.1:11434/v1.
        #[arg(long)]
        url: String,
        /// anthropic or openai.
        #[arg(long, default_value = "openai")]
        protocol: String,
        #[arg(long)]
        model: Option<String>,
        /// Environment variable holding the key (defaults by protocol).
        #[arg(long)]
        key_env: Option<String>,
        /// The endpoint needs no key (e.g. local Ollama).
        #[arg(long)]
        no_key: bool,
        /// Also make it the default endpoint.
        #[arg(long)]
        default: bool,
    },
    /// Remove an endpoint.
    Remove { name: String },
    /// Make an endpoint the default.
    Default { name: String },
    /// Set the model an endpoint uses.
    Model { name: String, model: String },
    /// Set an extra HTTP header; `${VAR}` is read from the environment. An empty value removes it.
    Header {
        name: String,
        header: String,
        value: String,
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
        say!("{} {e:#}", p.red("error:"));
        std::process::exit(1);
    }
}

async fn run(args: Args, p: Painter) -> anyhow::Result<()> {
    // Commands that edit the config work before one exists.
    match &args.cmd {
        Some(Cmd::Setup) => return setup_cmd(&args, p).await,
        Some(Cmd::Endpoints { action: Some(a) }) => return endpoint_cmd(&args, a, p),
        _ => {}
    }
    let (mut cfg, cfg_path) = match Config::load(args.config.as_deref()) {
        Ok(v) => v,
        Err(thor_core::config::LoadError::NotFound(paths))
            if args.config.is_none()
                && std::io::stdin().is_terminal()
                && std::io::stderr().is_terminal() =>
        {
            say!(
                "{}",
                p.dim(&format!(
                    "  no config found (looked in {}) · let's add a provider",
                    paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            );
            let path = setup_ui::target_path(None)?;
            if setup_ui::wizard(p, None, &path).await?.is_none() {
                return Ok(());
            }
            Config::load(Some(&path))?
        }
        Err(e) => return Err(e.into()),
    };
    let _sandbox =
        thor_core::sandbox::init(thor_core::sandbox::Sandbox::from_config(&cfg.sandbox)?);
    match args.cmd {
        Some(Cmd::Setup) | Some(Cmd::Endpoints { action: Some(_) }) => unreachable!(),
        Some(Cmd::Models { name }) => {
            return setup_ui::print_models(p, cfg.pick(name.as_deref())?).await;
        }
        Some(Cmd::Endpoints { action: None }) => {
            print_endpoints(&cfg, &cfg_path, Painter::detect(false));
            return Ok(());
        }
        Some(Cmd::SelfTest) => return self_test(&cfg, p).await,
        Some(Cmd::Sessions) => return list_sessions(p),
        Some(Cmd::Update { version, check }) => {
            return update_cmd(p, version.as_deref(), check).await.map(|_| ());
        }
        Some(Cmd::Auth { action }) => return auth_cmd(&cfg, action, p),
        Some(Cmd::Acp { endpoint }) => {
            cfg.pick(endpoint.as_deref())?;
            return acp::serve(cfg, endpoint).await;
        }
        Some(Cmd::Mcp { cmd }) => return mcp_command(cmd, &cfg, &resolve_cwd(args.cwd)?, p).await,
        Some(Cmd::Tool { cmd }) => return tool_command(cmd, &cfg, &resolve_cwd(args.cwd)?, args.offline, p).await,
        None => {}
    }

    let cwd = resolve_cwd(args.cwd)?;
    let rules = Rules::load_user()?;

    // The session store shared with thord (the web UI) and thor acp (editors).
    let store = Store::open_default()?;
    let interactive = std::io::stdin().is_terminal();
    // This terminal holds its session for the whole run: one holder per
    // session, and a claim from another device cuts this one off.
    let client = thor_core::lease::new_client_id();
    let label = format!("thor in {}", tilde(&cwd));
    let me = || Holder::new(client.clone(), Interface::Cli, label.clone());
    let (lease, saved) = match &args.resume {
        Some(prefix) => {
            let id = store.find(prefix)?.session.id;
            let lease = take_session(&store, &id, me(), args.claim, interactive, p)?;
            (lease, Some(store.load(&id)?))
        }
        None => (store.acquire(&store.new_id(), me())?, None),
    };
    let lease = Arc::new(lease);
    let choice = args
        .endpoint
        .as_deref()
        .or(saved.as_ref().map(|s| s.session.endpoint.as_str()));
    let mut endpoint = cfg.pick(choice)?.clone();
    if let Some(m) = &args.model {
        endpoint.model = Some(m.clone());
    }

    if interactive {
        // Keep SIGINT registered for the whole session so ctrl-c only ever
        // stops the running turn (each select below listens for it) and
        // never kills thor, even between turns or inside a menu.
        tokio::spawn(async { while tokio::signal::ctrl_c().await.is_ok() {} });
    }
    let mut first = args.prompt.join(" ");
    if first.trim().is_empty() && !interactive {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
        first = s;
    }

    let mut agent = Agent::new(thor_core::http_client(), endpoint, cwd, rules);
    agent.compaction = cfg.compaction;
    agent.offline = args.offline;
    agent.secrets = Vault::open(store.dir());
    agent.secrets.sweep();
    agent.courier = cfg.courier.clone();
    let mut meta = match saved {
        Some(s) => {
            s.restore_into(&mut agent);
            s.session
        }
        None => Meta::new(
            lease.id(),
            &agent.endpoint.name,
            agent.endpoint.model(),
            &agent.cwd,
            Interface::Cli,
        ),
    };
    let id = meta.id.clone();
    agent.session_id = id.clone();

    let full = interactive && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let screen = if full {
        let dark = cfg.theme == thor_core::config::Theme::Dark;
        // A panic must not leave the terminal in thor's screen, raw mode or colours.
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            tui::leave_on_panic();
            prev(info);
        }));
        tui::enter(p, dark, &prompt_ui::splash(p, &splash_info(p, &agent, &id))).ok()
    } else {
        None
    };
    if screen.is_none() {
        header(p, &agent, &id);
    }
    let mut host = Cli::new(p, interactive);
    host.screen = screen;
    host.hold(&store, lease, false);
    let (mcp, notes) = start_mcp(&cfg, &agent.cwd, &mut host).await?;
    agent.mcp = mcp;
    agent.notes = notes;
    if interactive && agent.endpoint.key_required && agent.endpoint.api_key().is_none() {
        say!(
            "{}",
            p.dim(&format!(
                "  no API key for {} · /auth to set one",
                agent.endpoint.name
            ))
        );
    }

    let mut next = if first.trim().is_empty() {
        None
    } else {
        Some(first)
    };
    loop {
        // `typed`: the line may be a command. Text pasted or dropped into the
        // box is always a message, even when it starts with a slash.
        let (text, typed) = match next.take() {
            Some(t) => (t, true),
            None if !interactive => break,
            None => {
                host.refresh(&agent);
                match host.read_prompt().await {
                    Some(l) if l.text.trim().is_empty() => continue,
                    Some(l) => (l.text, l.command),
                    None => break,
                }
            }
        };
        // `/server:prompt`: the prompt an MCP server offers becomes the message.
        let offered = agent.mcp.as_ref().map(|m| m.prompts()).unwrap_or_default();
        let call = if typed { text.trim().strip_prefix('/').and_then(|c| prompt_call(c, &offered)) } else { None };
        let (text, typed) = match call {
            None => (text, typed),
            Some(Err(usage)) => {
                say!("{}", p.dim(&format!("  {usage}")));
                continue;
            }
            Some(Ok((server, name, args))) => {
                let got = match &agent.mcp {
                    Some(m) => m.get_prompt(&server, &name, &args, &mut mcp::wire::Quiet).await,
                    None => Err("no MCP servers".to_owned()),
                };
                match got {
                    Ok(t) => {
                        say!("{}", p.dim(&format!("  prompt {server}:{name} · {} characters from MCP server {server}", t.chars().count())));
                        (t, false)
                    }
                    Err(e) => {
                        say!("{} {e}", p.red("error:"));
                        continue;
                    }
                }
            }
        };
        let command = if typed { prompt_ui::command(&text) } else { None };
        if command == Some("compact") {
            if !begin_turn(&store, &mut agent, &mut host, &mut meta, false) {
                continue;
            }
            host.refresh(&agent);
            host.set_state(prompt_ui::State::Compacting);
            let lost = host.lost();
            let stop = interrupted(host.answer_tx.clone());
            let outcome = tokio::select! {
                r = agent.compact(&mut host) => Turn::Done(r),
                _ = stop => Turn::Stopped,
                by = lost => Turn::CutOff(by),
            };
            let state = match outcome {
                Turn::Done(Ok(true)) => State::Idle,
                Turn::Done(Ok(false)) => {
                    say!("{}", p.dim("  nothing to compact yet"));
                    State::Idle
                }
                Turn::Done(Err(e)) => {
                    host.record(EventKind::Error { message: e.clone() });
                    say!("{} {e}", p.red("error:"));
                    State::Error
                }
                Turn::Stopped => {
                    say!("{}", p.dim("  stopped"));
                    State::Idle
                }
                Turn::CutOff(by) => {
                    agent.repair();
                    host.cut_off(by, "compaction");
                    continue;
                }
            };
            if store.exists(&meta.id) {
                end_turn(&mut meta, &agent, state, &host)?;
            }
            continue;
        }
        if let Some(cmd) = command {
            let mut words = cmd.split_whitespace();
            match (words.next().unwrap_or(""), words.next()) {
                ("setup", None) => {
                    if !host.can_take_over() {
                        say!("{}", p.dim("  /setup needs a terminal; use `thor setup`"));
                    } else {
                        run_setup(p, &mut cfg, &cfg_path, &mut agent).await;
                    }
                    continue;
                }
                ("providers" | "provider", None) if host.can_take_over() => {
                    providers_menu(p, &mut cfg, &cfg_path, &mut agent).await;
                    continue;
                }
                ("help", None) => {
                    print_help(p);
                    continue;
                }
                ("status", None) => {
                    print_status(p, &status_lines(&agent, Some(&cfg_path)));
                    continue;
                }
                ("tools", None) => {
                    print_tools(p, &agent);
                    continue;
                }
                ("secret" | "secrets", _) => {
                    secret_cmd(p, &mut host, &agent, &cfg, cmd);
                    host.refresh(&agent);
                    continue;
                }
                ("models" | "model", arg) => {
                    models_cmd(p, &mut agent, &cfg, arg, host.can_take_over()).await;
                    continue;
                }
                ("update", arg) => {
                    if let Ok(Some(tag)) = update_cmd(p, arg, false).await {
                        host.staged = Some(tag);
                    }
                    continue;
                }
                ("effort", arg) => {
                    effort_cmd(p, &mut agent, arg);
                    continue;
                }
                ("fast", arg) => {
                    fast_cmd(p, &mut agent, arg);
                    continue;
                }
                ("claim", None) => {
                    host.sync_holding();
                    if !host.holding.is_cut_off() {
                        say!(
                            "{}",
                            p.dim(&format!(
                                "  this terminal already holds session {}",
                                meta.id
                            ))
                        );
                    } else if let Err(e) = take_back(&store, &mut agent, &mut host, &mut meta, me())
                    {
                        say!("{} {e}", p.red("error:"));
                    }
                    host.refresh(&agent);
                    continue;
                }
                ("new", None) => {
                    let old = meta.id.clone();
                    match store.acquire(&store.new_id(), me()) {
                        Ok(lease) => {
                            let was_mine = !host.holding.is_cut_off();
                            host.hold(&store, Arc::new(lease), false);
                            let id = host
                                .lease
                                .as_ref()
                                .map(|l| l.id().to_owned())
                                .unwrap_or_default();
                            agent.history.clear();
                            agent.usage = Default::default();
                            agent.session_id = id.clone();
                            meta = Meta::new(
                                &id,
                                &agent.endpoint.name,
                                agent.endpoint.model(),
                                &agent.cwd,
                                Interface::Cli,
                            );
                            let left = if was_mine {
                                format!("{old} is saved and free for other devices")
                            } else {
                                format!("{old} stays with its new holder")
                            };
                            say!("{}", p.dim(&format!("  new session {id} · {left}")));
                        }
                        Err(e) => say!("{} {e}", p.red("error:")),
                    }
                    host.refresh(&agent);
                    continue;
                }
                _ => {}
            }
            if slash(cmd, &mut agent, &cfg, p, &host) {
                break;
            }
            continue;
        }
        if interactive && agent.endpoint.key_required && agent.endpoint.api_key().is_none() {
            // Ask now rather than failing the turn; the prompt runs once a key is saved.
            if !host.can_take_over()
                || !tokio::task::block_in_place(|| auth_ui::set_key(p, &agent.endpoint))?
            {
                say!("{}", p.dim("  not sent: no API key · /auth to set one"));
                continue;
            }
        }
        if !begin_turn(&store, &mut agent, &mut host, &mut meta, true) {
            if !interactive {
                std::process::exit(1);
            }
            continue;
        }
        let started = Instant::now();
        host.refresh(&agent);
        host.set_state(prompt_ui::State::Thinking);
        let lost = host.lost();
        let stop = interrupted(host.answer_tx.clone());
        let outcome = tokio::select! {
            r = agent.run(&text, &mut host) => Turn::Done(r),
            _ = stop => Turn::Stopped,
            by = lost => Turn::CutOff(by),
        };
        host.end_text();
        tui::ask_end();
        let stop = match outcome {
            Turn::Stopped => {
                agent.repair();
                // Overwrite the `^C` the terminal echoed.
                say!(
                    "\r\x1b[2K{}",
                    p.dim("  stopped · the model was aborted; thor keeps running")
                );
                Some(StopReason::Stopped)
            }
            Turn::CutOff(by) => {
                // Dropping the run future aborted the model call and tools.
                agent.repair();
                host.cut_off(by, "turn");
                if !interactive {
                    std::process::exit(1);
                }
                continue;
            }
            Turn::Done(Ok(s)) => Some(s),
            Turn::Done(Err(_)) => None, // already printed as an error event
        };
        if stop == Some(StopReason::MaxTurns) {
            say!(
                "{}",
                p.red(&format!(
                    "  stopped after {} model calls",
                    thor_core::agent::MAX_TURNS
                ))
            );
        }
        let state = match stop {
            Some(reason) => {
                host.record(EventKind::TurnDone {
                    stop_reason: reason,
                });
                if reason == StopReason::Stopped {
                    State::Stopped
                } else {
                    State::Idle
                }
            }
            None => State::Error,
        };
        end_turn(&mut meta, &agent, state, &host)?;
        footer(p, &agent, &meta.id, started);
        if !interactive {
            if outcome_failed(stop) {
                std::process::exit(1);
            }
            break;
        }
    }
    if host.screen.take().is_some() {
        // Back on the terminal's own screen: say how to come back.
        eprintln!(
            "{}",
            p.dim(&format!(
                "thor · session {} · {} in · {} out · resume with thor --resume {}",
                meta.id,
                group(agent.usage.input_tokens),
                group(agent.usage.output_tokens),
                meta.id
            ))
        );
    }
    host.release();
    Ok(())
}

/// Resolves when the user asks to stop the running turn: ctrl-c, which in
/// the full-screen UI arrives as a key (watched here, along with scrolling
/// and permission answers for `answers`), else as SIGINT.
async fn interrupted(answers: mpsc::UnboundedSender<String>) {
    if tui::active() {
        tokio::select! {
            _ = tui::until_interrupt(&answers) => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// How a turn (or compaction) ended.
enum Turn<T> {
    Done(T),
    /// ctrl-c.
    Stopped,
    /// Another device claimed the session (its holder).
    CutOff(Option<Holder>),
}

/// Take a session for `--resume`. If another device holds it, say who and
/// claim it only with `--claim` or a yes at the terminal.
fn take_session(
    store: &Store,
    id: &str,
    me: Holder,
    claim: bool,
    ask: bool,
    p: Painter,
) -> anyhow::Result<Lease> {
    let holder = match store.acquire(id, me.clone()) {
        Ok(lease) => {
            thor_core::lease::settle_after_claim(&lease)?;
            return Ok(lease);
        }
        Err(StoreError::Held { holder, .. }) => holder,
        Err(e) => return Err(e.into()),
    };
    let who = format!(
        "{} since {}",
        holder.describe(),
        thor_core::local_hm(&holder.since)
    );
    if !claim {
        if !ask {
            anyhow::bail!(
                "session {id} is held by {who}; run again with --claim to take it (that cuts the other one off)"
            );
        }
        say!("  session {id} is held by {who}");
        eprint!(
            "  claim it? the other one is cut off and its running turn stops {} ",
            p.bold("[y/N]")
        );
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            anyhow::bail!("not resumed: session {id} stays with {who}");
        }
    }
    let (lease, _) = store.claim(id, me)?;
    thor_core::lease::settle_after_claim(&lease)?;
    say!(
        "{}",
        p.dim(&format!(
            "  claimed session {id} from {}; it was cut off",
            holder.describe()
        ))
    );
    Ok(lease)
}

/// `/claim`: take the session back after being cut off, and continue from
/// whatever the other device saved.
fn take_back(
    store: &Store,
    agent: &mut Agent,
    host: &mut Cli,
    meta: &mut Meta,
    me: Holder,
) -> anyhow::Result<()> {
    let (lease, before) = store.claim(&meta.id, me)?;
    thor_core::lease::settle_after_claim(&lease)?;
    host.hold(store, Arc::new(lease), true);
    if let Ok(saved) = store.load(&meta.id) {
        let endpoint = agent.endpoint.clone();
        saved.restore_into(agent);
        // Keep the endpoint chosen here; the history is the shared one.
        agent.endpoint = endpoint;
        *meta = saved.session;
    }
    let from = before
        .map(|h| format!(" from {}; it was cut off", h.describe()))
        .unwrap_or_default();
    say!(
        "{}",
        host.p.dim(&format!(
            "  this terminal holds session {} again{from}",
            meta.id
        ))
    );
    Ok(())
}

/// Start a turn (or a compaction) on the shared session: refuse if another
/// device claimed it, continue from whatever another interface (thord,
/// thor acp) saved since, and save it as running here. With `create` false,
/// a session that was never saved stays unsaved.
fn begin_turn(
    store: &Store,
    agent: &mut Agent,
    host: &mut Cli,
    meta: &mut Meta,
    create: bool,
) -> bool {
    let p = host.p;
    host.sync_holding();
    if host.holding.is_cut_off() {
        say!("{}", p.red(&format!("  {}", host.holding.refusal())));
        host.refresh(agent);
        return false;
    }
    let exists = store.exists(&meta.id);
    if let Some(rec) = host.rec.as_mut() {
        let before = agent.endpoint.clone();
        if thor_core::store::sync_before_turn(store, agent, rec, meta) {
            // Keep the endpoint chosen here; the history is the shared one.
            agent.endpoint = before;
            say!(
                "{}",
                p.dim(
                    "  this session changed in another interface; continuing from its latest state"
                )
            );
        }
    }
    if exists && meta.endpoint != agent.endpoint.name {
        host.record(EventKind::EndpointChanged {
            endpoint: agent.endpoint.name.clone(),
        });
    }
    if exists || create {
        meta.state = State::Running;
        meta.interface = Interface::Cli;
        if let Err(e) = save_session(meta, agent, host) {
            say!("{} {e}", p.red("error:"));
        }
    }
    true
}

/// Save the session in `state` at the end of a turn.
fn end_turn(meta: &mut Meta, agent: &Agent, state: State, host: &Cli) -> anyhow::Result<()> {
    meta.state = state;
    save_session(meta, agent, host)
}

/// Save through the lease: nothing is written once another device claimed
/// the session (the cockpit says so; that is not an error here).
fn save_session(meta: &mut Meta, agent: &Agent, host: &Cli) -> anyhow::Result<()> {
    meta.update_from(agent);
    let Some(lease) = &host.lease else {
        return Ok(());
    };
    match lease.save(&Saved {
        session: meta.clone(),
        history: agent.history.clone(),
    }) {
        Ok(()) | Err(StoreError::CutOff { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn resolve_cwd(dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    Ok(match dir {
        Some(d) => {
            std::fs::canonicalize(&d).map_err(|e| anyhow::anyhow!("{}: {e}", d.display()))?
        }
        None => std::env::current_dir()?,
    })
}

/// Start the session's MCP servers and print a line for each. An untrusted
/// project `.mcp.json` is offered for approval on a terminal and skipped
/// otherwise.
async fn start_mcp(
    cfg: &Config,
    cwd: &Path,
    host: &mut Cli,
) -> anyhow::Result<(Option<Arc<McpClients>>, Vec<thor_core::tool::Note>)> {
    let p = host.p;
    let mut notes = Vec::new();
    let mut trust = mcp::Trust::load_user();
    let mut loaded = mcp::load(&cfg.mcp_servers, Some(cwd), &trust);
    for problem in &loaded.problems {
        say!("  {} {problem}", p.red("mcp:"));
    }
    if let Some(u) = loaded.untrusted.clone() {
        if host.interactive && host.confirm_project_mcp(&u).await {
            trust.trust(&u.path, &u.content)?;
            loaded.accept_untrusted();
        } else {
            say!(
                "{}",
                p.dim(&format!(
                    "  mcp: {} is not trusted; its servers were not started (thor mcp trust)",
                    tilde(&u.path)
                ))
            );
            notes.push(thor_core::tool::Note {
                label: "project .mcp.json".into(),
                state: thor_core::tool::State::Untrusted("its servers were not started · thor mcp trust".into()),
            });
        }
    }
    if loaded.entries.is_empty() {
        return Ok((None, notes));
    }
    let opts = mcp::StartOptions::new(thor_core::http_client(), Some(cwd.to_path_buf()));
    let clients = McpClients::start(loaded.entries, &opts).await;
    print_mcp_lines(&clients, p);
    Ok((Some(Arc::new(clients)), notes))
}

/// `/tools` and `thor tool list`: every tool with its id, source, network,
/// sandbox, state, where it was defined and the rule that applies.
fn tool_rows(agent: &Agent) -> (String, Vec<[String; 7]>) {
    let registry = agent.tools();
    let rows = registry
        .metas()
        .into_iter()
        .map(|m| {
            let rule = match agent.rules.applies(&m.id) {
                Some(r) => format!("{:?} {}", r.action, r.pattern).to_lowercase(),
                None => "ask (no rule)".into(),
            };
            [m.id, m.source.name().into(), m.network.name().into(), m.sandbox.name().into(), m.state.label(), m.provenance, rule]
        })
        .collect();
    let mut reading = registry.tally().reading();
    for n in &registry.notes {
        reading.push_str(&format!("\n{}: {}", n.label, n.state.label()));
    }
    (reading, rows)
}

fn print_tools(p: Painter, agent: &Agent) {
    let (reading, rows) = tool_rows(agent);
    let w = |i: usize, head: &str| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0).max(head.len());
    let heads = ["TOOL", "SOURCE", "NETWORK", "SANDBOX", "STATE"];
    let widths: Vec<usize> = heads.iter().enumerate().map(|(i, h)| w(i, h)).collect();
    let line = |cells: &[&str]| cells.iter().zip(&widths).map(|(c, w)| format!("{c:<w$}")).collect::<Vec<_>>().join("  ");
    say_out!("  {}", p.bold(&line(&heads)));
    for r in &rows {
        let cells: Vec<&str> = r[..5].iter().map(String::as_str).collect();
        let text = line(&cells);
        say_out!("  {}", if r[4] == "ready" { text } else { p.red(&text) });
        say_out!("  {}", p.dim(&format!("    {} · {}", r[6], one_line(&r[5]))));
    }
    for l in reading.lines() {
        say_out!("  {}", p.dim(l));
    }
}

/// `thor tool list`.
async fn tool_command(cmd: ToolCmd, cfg: &Config, cwd: &Path, offline: bool, p: Painter) -> anyhow::Result<()> {
    use thor_core::tool::{courier, port};
    let dirs = thor_core::Dirs::from_env();
    match cmd {
        ToolCmd::Check { path } => {
            let dir = path.unwrap_or_else(|| cwd.to_path_buf());
            let report = port::check(&dir);
            for f in &report.facts {
                say_out!("  {f}");
            }
            for w in &report.warnings {
                say_out!("  {} {w}", p.dim("note:"));
            }
            for e in &report.errors {
                say_out!("  {} {e}", p.red("error:"));
            }
            if !report.ok() {
                std::process::exit(1);
            }
            say_out!("{}", p.dim(&format!("  ok · thor tool import skill {} installs it", tilde(&dir))));
        }
        ToolCmd::Import { what: ImportCmd::Skill { dir, force } } => {
            let (to, n) = port::install_skill(&dir, &dirs, force).map_err(anyhow::Error::msg)?;
            say_out!("installed {n} file{} in {}", if n == 1 { "" } else { "s" }, tilde(&to));
            for w in port::check(&to).warnings {
                say_out!("  {} {w}", p.dim("note:"));
            }
        }
        ToolCmd::Import { what: ImportCmd::Openapi { source, name, key, base } } => {
            let text = if source.starts_with("http://") || source.starts_with("https://") {
                thor_core::http_client().get(&source).send().await?.error_for_status()?.text().await?
            } else {
                std::fs::read_to_string(&source).map_err(|e| anyhow::anyhow!("{source}: {e}"))?
            };
            let doc: Value = serde_json::from_str(&text)
                .map_err(|e| anyhow::anyhow!("{source} is not JSON ({e}); a YAML document has to be converted to JSON first"))?;
            let (service, notes) = courier::openapi::import(&doc, key.as_deref().unwrap_or(&name), base.as_deref()).map_err(anyhow::Error::msg)?;
            let routes: Vec<String> = service.routes.iter().map(|r| format!("courier.{name}.{}  {} {}", r.id, r.method, r.path)).collect();
            let path = courier::manifest::save_services(&dirs, [(name.clone(), service)].into()).map_err(anyhow::Error::msg)?;
            say_out!("{} route{} of {name} saved in {}", routes.len(), if routes.len() == 1 { "" } else { "s" }, tilde(&path));
            for r in routes {
                say_out!("  {r}");
            }
            for n in notes {
                say_out!("  {} {n}", p.dim("note:"));
            }
        }
        ToolCmd::Import { what: ImportCmd::Mcp { file, force } } => {
            let text = std::fs::read_to_string(&file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let (servers, skipped) = port::read_mcp(&text).map_err(anyhow::Error::msg)?;
            let found: Vec<String> = servers.keys().cloned().collect();
            let path = mcp::user_path().ok_or_else(|| anyhow::anyhow!("$HOME is not set"))?;
            let added = port::save_mcp(&path, servers, force).map_err(anyhow::Error::msg)?;
            say_out!("{} of {} server{} added to {}: {}", added.len(), found.len(), if found.len() == 1 { "" } else { "s" }, tilde(&path), added.join(", "));
            for name in found.iter().filter(|n| !added.contains(n)) {
                say_out!("  {} {name} is already there; --force replaces it", p.dim("kept:"));
            }
            for s in skipped {
                say_out!("  {} {s}", p.dim("skipped:"));
            }
        }
        ToolCmd::Trust { file } => {
            let file = file.canonicalize().map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let text = std::fs::read_to_string(&file)?;
            let m = courier::Manifest::from_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            courier::manifest::trust(&dirs).trust(&file, &text)?;
            say_out!("trusted {} as it is now:", tilde(&file));
            for (svc, s) in &m.services {
                say_out!("  courier.{svc}.*  {} route{} to {}", s.routes.len(), if s.routes.len() == 1 { "" } else { "s" }, s.base);
            }
            for h in &m.hosts {
                say_out!("  courier.request may reach {h}");
            }
            for l in &m.listen {
                say_out!("  may listen on {}:{}", l.bind, l.port);
            }
        }
        ToolCmd::List { json } => {
            let endpoint = cfg.pick(None)?.clone();
            let rules = Rules::load_user()?;
            let mut agent = Agent::new(thor_core::http_client(), endpoint, cwd.to_path_buf(), rules);
            agent.offline = offline;
            agent.courier = cfg.courier.clone();
            let loaded = mcp::load(&cfg.mcp_servers, Some(cwd), &mcp::Trust::load_user());
            if loaded.untrusted.is_some() {
                agent.notes.push(thor_core::tool::Note {
                    label: "project .mcp.json".into(),
                    state: thor_core::tool::State::Untrusted("its servers were not started · thor mcp trust".into()),
                });
            }
            if !loaded.entries.is_empty() {
                let opts = mcp::StartOptions::new(thor_core::http_client(), Some(cwd.to_path_buf()));
                agent.mcp = Some(Arc::new(McpClients::start(loaded.entries, &opts).await));
            }
            if json {
                let registry = agent.tools();
                let v = serde_json::json!({"tools": registry.metas(), "notes": registry.notes, "tally": registry.tally()});
                say_out!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print_tools(p, &agent);
            }
        }
    }
    Ok(())
}

fn print_mcp_lines(clients: &McpClients, p: Painter) {
    for s in clients.status() {
        match &s.error {
            None => {
                let n = s.tools.len();
                say!(
                    "{}",
                    p.dim(&format!(
                        "  mcp {} · {n} tool{}",
                        s.name,
                        if n == 1 { "" } else { "s" }
                    ))
                );
            }
            Some(e) => say!(
                "{} {}",
                p.dim(&format!("  mcp {} ·", s.name)),
                p.red(&one_line(e))
            ),
        }
    }
    for w in &clients.warnings() {
        say!("{}", p.dim(&format!("  mcp: {w}")));
    }
}

/// A non-empty line from stdin; never resolves when stdin ends first.
async fn pasted_line() -> String {
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        loop {
            line.clear();
            match std::io::stdin().read_line(&mut line) {
                Ok(0) | Err(_) => return None,
                Ok(_) if line.trim().is_empty() => continue,
                Ok(_) => return Some(line.trim().to_owned()),
            }
        }
    })
    .await
    .ok()
    .flatten();
    match line {
        Some(l) => l,
        None => std::future::pending().await,
    }
}

/// The prompts MCP servers offer, as `/server:prompt` commands for the menu.
fn prompt_commands(agent: &Agent) -> Vec<(String, String, String)> {
    let Some(mcp) = &agent.mcp else { return Vec::new() };
    mcp.prompts()
        .into_iter()
        .map(|(server, pr)| {
            let args: Vec<String> = pr
                .arguments
                .iter()
                .map(|a| if a.required { format!("<{}>", a.name) } else { format!("[{}]", a.name) })
                .collect();
            let about = pr.description.trim().trim_end_matches('.');
            let desc = if about.is_empty() {
                format!("Prompt from MCP server {server}")
            } else {
                format!("{about} (MCP server {server})")
            };
            (format!("{server}:{}", pr.name), args.join(" "), desc)
        })
        .collect()
}

/// A server, one of its prompts, and the arguments to fill it with.
type PromptCall = (String, String, BTreeMap<String, String>);

/// `/server:prompt args…` as the prompt it names and its arguments: words
/// fill the prompt's arguments in order (the last takes the rest of the
/// line), and `name=value` sets one by name. `None` when no server offers
/// such a prompt, `Err` with the usage when a required argument is missing.
fn prompt_call(cmd: &str, offered: &[(String, mcp::Prompt)]) -> Option<Result<PromptCall, String>> {
    let cmd = cmd.trim();
    let (word, rest) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
    let (server, name) = word.split_once(':')?;
    let (_, pr) = offered.iter().find(|(s, pr)| s == server && pr.name == name)?;
    let mut args = BTreeMap::new();
    let mut rest = rest.trim();
    // Named ones first, wherever a leading word is `known=value`.
    loop {
        let (first, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        match first.split_once('=') {
            Some((k, v)) if pr.arguments.iter().any(|a| a.name == k) => {
                args.insert(k.to_owned(), v.to_owned());
                rest = tail.trim();
            }
            _ => break,
        }
    }
    let open: Vec<&str> = pr.arguments.iter().map(|a| a.name.as_str()).filter(|n| !args.contains_key(*n)).collect();
    for (i, n) in open.iter().enumerate() {
        if rest.is_empty() {
            break;
        }
        let (value, tail) = if i + 1 == open.len() { (rest, "") } else { rest.split_once(char::is_whitespace).unwrap_or((rest, "")) };
        args.insert((*n).to_owned(), value.to_owned());
        rest = tail.trim();
    }
    let missing: Vec<&str> =
        pr.arguments.iter().filter(|a| a.required && !args.contains_key(&a.name)).map(|a| a.name.as_str()).collect();
    if !missing.is_empty() {
        let usage: Vec<String> =
            pr.arguments.iter().map(|a| if a.required { format!("<{}>", a.name) } else { format!("[{}]", a.name) }).collect();
        return Some(Err(format!("/{word} needs {} · usage: /{word} {}", missing.join(", "), usage.join(" "))));
    }
    Some(Ok((server.to_owned(), name.to_owned(), args)))
}

/// What the user typed for one field of a form, as the JSON value its
/// schema asks for.
fn field_value(prop: &Value, answer: &str) -> Result<Value, String> {
    let answer = answer.trim();
    let choices = field_choices(prop);
    let pick = |a: &str| -> Result<Value, String> {
        let a = a.trim();
        if let Some((v, _)) = choices.iter().find(|(v, label)| v == a || label == a) {
            return Ok(json!(v));
        }
        match a.parse::<usize>() {
            Ok(n) if (1..=choices.len()).contains(&n) => Ok(json!(choices[n - 1].0)),
            _ => Err(format!("{a:?} is not one of the choices")),
        }
    };
    match prop["type"].as_str().unwrap_or("string") {
        "boolean" => match answer.to_ascii_lowercase().as_str() {
            "y" | "yes" | "true" | "1" => Ok(json!(true)),
            "n" | "no" | "false" | "0" => Ok(json!(false)),
            _ => Err("answer y or n".into()),
        },
        "integer" => answer.parse::<i64>().map(|n| json!(n)).map_err(|_| "answer a whole number".to_owned()),
        "number" => answer.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| json!(n)).ok_or_else(|| "answer a number".to_owned()),
        "array" => answer.split(',').filter(|a| !a.trim().is_empty()).map(pick).collect::<Result<Vec<_>, _>>().map(Value::Array),
        _ if !choices.is_empty() => pick(answer),
        _ => Ok(json!(answer)),
    }
}

/// The values a field may take and what each is called: `enum`, or
/// `oneOf`/`anyOf` of `const` + `title`, on the field or (for a list) its items.
fn field_choices(prop: &Value) -> Vec<(String, String)> {
    let of = if prop["type"] == "array" { &prop["items"] } else { prop };
    if let Some(values) = of["enum"].as_array() {
        let names = of["enumNames"].as_array();
        return values
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let v = v.as_str()?.to_owned();
                let label = names.and_then(|n| n.get(i)).and_then(Value::as_str).unwrap_or(&v).to_owned();
                Some((v, label))
            })
            .collect();
    }
    ["oneOf", "anyOf"]
        .iter()
        .filter_map(|k| of[*k].as_array())
        .flatten()
        .filter_map(|c| {
            let v = c["const"].as_str()?.to_owned();
            let label = c["title"].as_str().unwrap_or(&v).to_owned();
            Some((v, label))
        })
        .collect()
}

/// One line asking for a field: what it is, what to type, the default.
fn field_question(name: &str, prop: &Value, required: bool) -> String {
    let mut out = prop["title"].as_str().filter(|t| !t.is_empty()).unwrap_or(name).to_owned();
    if let Some(d) = prop["description"].as_str().filter(|d| !d.is_empty()) {
        out.push_str(&format!(" - {}", one_line(d)));
    }
    let choices = field_choices(prop);
    let kind = match prop["type"].as_str().unwrap_or("string") {
        "boolean" => "y or n".to_owned(),
        "integer" => "a whole number".to_owned(),
        "number" => "a number".to_owned(),
        "array" if !choices.is_empty() => format!("any of, with commas: {}", choice_list(&choices)),
        _ if !choices.is_empty() => format!("one of: {}", choice_list(&choices)),
        _ => match prop["format"].as_str() {
            Some("email") => "an email address".to_owned(),
            Some("uri") => "a URL".to_owned(),
            Some("date") => "a date, YYYY-MM-DD".to_owned(),
            Some("date-time") => "a date and time, ISO 8601".to_owned(),
            _ => "text".to_owned(),
        },
    };
    out.push_str(&format!(" ({kind})"));
    match &prop["default"] {
        Value::Null => {}
        Value::String(d) => out.push_str(&format!(" · enter for {d}")),
        d => out.push_str(&format!(" · enter for {d}")),
    }
    if !required && prop["default"].is_null() {
        out.push_str(" · enter to skip");
    }
    out
}

fn choice_list(choices: &[(String, String)]) -> String {
    choices
        .iter()
        .enumerate()
        .map(|(i, (v, label))| if v == label { format!("{} {v}", i + 1) } else { format!("{} {label}", i + 1) })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `thor mcp list`, `trust`, `login` and `logout`.
async fn mcp_command(cmd: McpCmd, cfg: &Config, cwd: &Path, p: Painter) -> anyhow::Result<()> {
    let mut trust = mcp::Trust::load_user();
    let loaded = mcp::load(&cfg.mcp_servers, Some(cwd), &trust);
    for problem in &loaded.problems {
        say!("{} {problem}", p.red("error:"));
    }
    match cmd {
        McpCmd::Login { name } => {
            let Some(entry) = loaded.entries.iter().find(|e| e.name == name) else {
                anyhow::bail!("no MCP server named `{name}` (see `thor mcp list`)");
            };
            let Some(url) = entry.config.url.clone() else {
                anyhow::bail!("`{name}` is a local (stdio) server; only HTTP servers log in");
            };
            let http = thor_core::http_client();
            let Some(challenge) = mcp::oauth::challenge(&http, &url).await.map_err(anyhow::Error::msg)? else {
                say_out!("{name} does not ask for a login");
                return Ok(());
            };
            let back = mcp::oauth::Loopback::bind().await?;
            let redirect = back.redirect_uri.clone();
            let pending = mcp::oauth::begin(&http, &url, &challenge, entry.config.oauth.as_ref(), &redirect)
                .await
                .map_err(anyhow::Error::msg)?;
            say_out!("Open this link to log in to {name}:");
            say_out!();
            say_out!("{}", pending.authorize_url);
            say_out!();
            say_out!(
                "{}",
                p.dim(&format!(
                    "waiting for the browser to come back to {redirect} · on another machine, paste the address it ended on here and press enter"
                ))
            );
            let callback = tokio::select! {
                r = back.wait() => r.map_err(anyhow::Error::msg)?,
                line = pasted_line() => line,
            };
            mcp::oauth::finish(&http, &name, &pending, &callback).await.map_err(anyhow::Error::msg)?;
            say_out!("logged in to {name}; its tools are offered from the next session on");
        }
        McpCmd::Logout { name } => {
            if mcp::oauth::logout(&name) {
                say_out!("forgot the login for {name}");
            } else {
                say_out!("no login saved for {name}");
            }
        }
        McpCmd::Trust => {
            let Some(u) = loaded.untrusted else {
                let file = cwd.join(".mcp.json");
                if file.exists() {
                    say!("{} is already trusted", tilde(&file));
                } else {
                    say!("no {} here", tilde(&file));
                }
                return Ok(());
            };
            trust.trust(&u.path, &u.content)?;
            say_out!(
                "trusted {}; these servers will start with thor sessions here:",
                tilde(&u.path)
            );
            for (name, target) in &u.servers {
                say_out!("  {name}  {target}");
            }
        }
        McpCmd::List => {
            let untrusted = loaded.untrusted.clone();
            if loaded.entries.is_empty() && untrusted.is_none() {
                say_out!(
                    "no MCP servers configured (see `.mcp.json`, ~/.config/thor/mcp.json, [mcp_servers])"
                );
                return Ok(());
            }
            let opts = mcp::StartOptions::new(thor_core::http_client(), Some(cwd.to_path_buf()));
            let clients = McpClients::start(loaded.entries, &opts).await;
            for s in clients.status() {
                let state = match &s.error {
                    None => format!(
                        "{} tool{}",
                        s.tools.len(),
                        if s.tools.len() == 1 { "" } else { "s" }
                    ),
                    Some(e) => p.red(&format!("error: {}", one_line(e))),
                };
                say_out!(
                    "{}  {}  {}",
                    p.bold(&s.name),
                    p.dim(&format!(
                        "{} · {} · {}",
                        s.source.name(),
                        s.transport,
                        s.target
                    )),
                    state
                );
                for t in &s.tools {
                    say_out!("    {}  {}", t.name, p.dim(&one_line(&t.description)));
                }
            }
            for w in &clients.warnings() {
                say_out!("{}", p.dim(w));
            }
            if let Some(u) = untrusted {
                say_out!(
                    "{}",
                    p.dim(&format!(
                        "{} is not trusted (thor mcp trust); not started:",
                        tilde(&u.path)
                    ))
                );
                for (name, target) in &u.servers {
                    say_out!("{}", p.dim(&format!("  {name}  {target}")));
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
fn slash(cmd: &str, agent: &mut Agent, cfg: &Config, p: Painter, host: &Cli) -> bool {
    let mut parts = cmd.split_whitespace();
    match parts.next().unwrap_or("") {
        "quit" | "exit" | "q" => return true,
        "auth" | "login" | "key" => {
            if !host.can_take_over() {
                say!("{}", p.dim("  /auth needs a terminal; use `thor auth set NAME`"));
            } else if let Err(e) = tokio::task::block_in_place(|| auth_ui::menu(p, cfg, Some(&agent.endpoint.name))) {
                say!("{} {e:#}", p.red("error:"));
            }
        }
        "endpoint" | "providers" | "provider" => match parts.next() {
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
                        say!("{}", p.dim(&format!("  endpoint {} · {}", ep.name, ep.base_url)));
                    }
                    Ok(None) => {}
                    Err(e) => say!("{} {e}", p.red("error:")),
                }
            }
            None => {
                for name in cfg.names() {
                    let mark = if name == agent.endpoint.name { "*" } else { " " };
                    say!("  {mark} {name}");
                }
            }
            Some(name) => match cfg.pick(Some(name)) {
                Ok(ep) => {
                    agent.endpoint = ep.clone();
                    say!("{}", p.dim(&format!("  endpoint {} · {}", ep.name, ep.base_url)));
                }
                Err(e) => say!("{} {e}", p.red("error:")),
            },
        },
        "clear" => {
            agent.history.clear();
            say!("{}", p.dim("  history cleared"));
        }
        _ => say!(
            "{}",
            p.dim("  /providers [NAME] · /models [ID] · /auth · /setup · /compact · /clear · /claim · /new · /quit")
        ),
    }
    false
}

/// Run the setup wizard, reload the config and switch to the new endpoint.
async fn run_setup(p: Painter, cfg: &mut Config, cfg_path: &std::path::Path, agent: &mut Agent) {
    match setup_ui::wizard(p, Some(cfg), cfg_path)
        .await
        .and_then(|added| Ok((added, Config::load(Some(cfg_path))?.0)))
    {
        Ok((Some(name), fresh)) => {
            *cfg = fresh;
            if let Ok(ep) = cfg.pick(Some(&name)) {
                agent.endpoint = ep.clone();
                say!(
                    "{}",
                    p.dim(&format!(
                        "  endpoint {} · {} · {}",
                        ep.name,
                        ep.base_url,
                        ep.model()
                    ))
                );
            }
        }
        Ok((None, _)) => {}
        Err(e) => say!("{} {e:#}", p.red("error:")),
    }
}

/// `/providers`: switch between configured endpoints, or add a new provider.
async fn providers_menu(
    p: Painter,
    cfg: &mut Config,
    cfg_path: &std::path::Path,
    agent: &mut Agent,
) {
    let w = cfg.names().map(str::len).max().unwrap_or(4);
    let mut rows: Vec<String> = cfg
        .endpoints
        .iter()
        .map(|e| {
            let key = if !e.key_required {
                "no key needed"
            } else if e.api_key().is_some() {
                "key set"
            } else {
                "no key"
            };
            format!(
                "{:<w$}  {}  {}",
                e.name,
                p.dim(&format!("{} · {}", e.model(), e.base_url)),
                p.dim(&format!("({key})"))
            )
        })
        .collect();
    rows.push(p.dim("+ add a provider…"));
    let start = cfg
        .names()
        .position(|n| n == agent.endpoint.name)
        .unwrap_or(0);
    match tokio::task::block_in_place(|| auth_ui::pick(p, "Providers", &rows, start)) {
        Ok(Some(i)) if i < cfg.endpoints.len() => {
            let ep = &cfg.endpoints[i];
            agent.endpoint = ep.clone();
            say!(
                "{}",
                p.dim(&format!(
                    "  endpoint {} · {} · {}",
                    ep.name,
                    ep.base_url,
                    ep.model()
                ))
            );
            if ep.key_required && ep.api_key().is_none() {
                say!("{}", p.dim("  no API key yet · /auth to set one"));
            }
        }
        Ok(Some(_)) => run_setup(p, cfg, cfg_path, agent).await,
        Ok(None) => {}
        Err(e) => say!("{} {e}", p.red("error:")),
    }
}

/// `/models [ID]`: pick the model for this session. With ID, the model is
/// looked up on every endpoint and the session moves to the one offering it.
async fn models_cmd(p: Painter, agent: &mut Agent, cfg: &Config, arg: Option<&str>, tty: bool) {
    let here = agent.endpoint.name.clone();
    let (endpoint, chosen) = match arg {
        Some(want) => match find_model(p, cfg, &here, want, tty).await {
            Some(found) => found,
            None => return,
        },
        None if !tty => {
            if let Err(e) = setup_ui::print_models(p, &agent.endpoint).await {
                say!("{} {e}", p.red("error:"));
            }
            return;
        }
        None => match setup_ui::pick_model(p, &agent.endpoint, agent.endpoint.model()).await {
            Ok(Some(m)) if !m.is_empty() => (here.clone(), m),
            Ok(_) => return,
            Err(e) => {
                say!("{} {e:#}", p.red("error:"));
                return;
            }
        },
    };
    if endpoint != here {
        let Ok(ep) = cfg.endpoint(&endpoint) else { return };
        agent.endpoint = ep.clone();
        agent.endpoint.model = Some(chosen.clone());
        say!(
            "{}",
            p.dim(&format!(
                "  endpoint {} · {} · model {chosen} for this session only",
                ep.name, ep.base_url
            ))
        );
        if ep.key_required && ep.api_key().is_none() {
            say!("{}", p.dim("  no API key yet · /auth to set one"));
        }
        return;
    }
    agent.endpoint.model = Some(chosen.clone());
    say!(
        "{}",
        p.dim(&format!(
            "  model {chosen} for this session only · the default for {} is set in settings (thor endpoints model {} ID)",
            agent.endpoint.name, agent.endpoint.name
        ))
    );
}

/// Where the model typed after `/models` lives: (endpoint, model id). Looks
/// at the models each endpoint has in the config and the ones it lists live.
/// None when the user was asked and did not pick.
async fn find_model(p: Painter, cfg: &Config, here: &str, want: &str, tty: bool) -> Option<(String, String)> {
    use thor_core::config::{ModelChoice, choose_model, match_models};
    let http = thor_core::http_client();
    // An endpoint that is down or has no key just contributes its config.
    let live = futures::future::join_all(cfg.endpoints.iter().map(|ep| {
        let http = &http;
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(4), thor_core::provider::list_models(http, ep))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        }
    }))
    .await;
    let offers: Vec<(&Endpoint, Vec<String>)> = cfg
        .endpoints
        .iter()
        .zip(live)
        .map(|(ep, listed)| {
            let mut ids = ep.model_choices();
            for m in listed {
                if !ids.contains(&m) {
                    ids.push(m);
                }
            }
            (ep, ids)
        })
        .collect();
    match choose_model(match_models(&offers, want), here) {
        ModelChoice::Use(hit) => Some((hit.endpoint, hit.model)),
        ModelChoice::Unknown => {
            say!(
                "{}",
                p.dim(&format!("  no endpoint lists a model matching {want} · sending it to {here} as typed"))
            );
            Some((here.to_owned(), want.to_owned()))
        }
        ModelChoice::Ask(hits) => {
            let w = hits.iter().map(|h| h.endpoint.len()).max().unwrap_or(0);
            let rows: Vec<String> = hits.iter().map(|h| format!("{:<w$}  {}", h.endpoint, h.model)).collect();
            if !tty {
                say!("{}", p.dim(&format!("  several models match {want}; nothing changed. Pick one with /providers NAME, then /models ID:")));
                for row in rows.iter().take(20) {
                    say!("    {row}");
                }
                return None;
            }
            match tokio::task::block_in_place(|| auth_ui::pick(p, &format!("Which {want}?"), &rows, 0)) {
                Ok(Some(i)) => hits.get(i).map(|h| (h.endpoint.clone(), h.model.clone())),
                Ok(None) => None,
                Err(e) => {
                    say!("{} {e}", p.red("error:"));
                    None
                }
            }
        }
    }
}

/// `thor setup`: the guided way to add a provider.
async fn setup_cmd(args: &Args, p: Painter) -> anyhow::Result<()> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        anyhow::bail!(
            "thor setup needs a terminal; use `thor endpoints add NAME --url URL` instead"
        );
    }
    let loaded = Config::load(args.config.as_deref()).ok();
    let path = match (&args.config, &loaded) {
        (Some(c), _) => c.clone(),
        (None, at) => setup_ui::target_path(at.as_ref().map(|(_, at)| at.as_path()))?,
    };
    let existing = loaded
        .as_ref()
        .filter(|(_, at)| *at == path)
        .map(|(c, _)| c);
    if let Some(name) = setup_ui::wizard(p, existing, &path).await? {
        say!("{}", p.dim(&format!("  try it: thor -e {name} \"hello\"")));
    }
    Ok(())
}

/// `thor endpoints add|remove|default|model|header`.
fn endpoint_cmd(args: &Args, action: &EpCmd, p: Painter) -> anyhow::Result<()> {
    use thor_core::setup;
    let path = match &args.config {
        Some(c) => c.clone(),
        None => setup_ui::target_path(Config::load(None).ok().map(|(_, at)| at).as_deref())?,
    };
    let done = match action {
        EpCmd::Add {
            name,
            url,
            protocol,
            model,
            key_env,
            no_key,
            default,
        } => {
            let protocol = setup_ui::parse_protocol(protocol)?;
            let ep = setup::NewEndpoint {
                name: name.clone(),
                base_url: url.trim_end_matches('/').to_owned(),
                protocol,
                model: model.clone(),
                models: vec![],
                api_key_env: key_env.clone(),
                key_required: !no_key,
            };
            // The first endpoint becomes the default either way.
            let first = Config::load(Some(&path))
                .map(|(c, _)| c.endpoints.is_empty())
                .unwrap_or(true);
            setup::add_endpoint(&path, &ep, *default || first)?;
            format!("added {name}")
        }
        EpCmd::Remove { name } => {
            setup::remove_endpoint(&path, name)?;
            let _ = thor_core::auth::remove(name);
            format!("removed {name} and its saved key")
        }
        EpCmd::Default { name } => {
            setup::set_default(&path, name)?;
            format!("{name} is the default")
        }
        EpCmd::Model { name, model } => {
            setup::set_model(&path, name, model)?;
            format!("{name} uses {model}")
        }
        EpCmd::Header {
            name,
            header,
            value,
        } => {
            setup::set_header(&path, name, header, value)?;
            if value.is_empty() {
                format!("removed {header} from {name}")
            } else {
                format!("{name} sends {header}")
            }
        }
    };
    say!("{}", p.dim(&format!("  {done} · {}", path.display())));
    Ok(())
}

fn header(p: Painter, agent: &Agent, id: &str) {
    say!(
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

/// Beside the mascot: version, endpoint, model, directory, session, and how
/// to get started.
fn splash_info(p: Painter, agent: &Agent, id: &str) -> Vec<String> {
    let ep = &agent.endpoint;
    vec![
        String::new(),
        format!(
            "{} {}",
            p.red(&p.bold("thor")),
            p.dim(env!("CARGO_PKG_VERSION"))
        ),
        format!(
            "{} {}",
            ep.name,
            p.dim(&format!("· {} · {}", ep.model(), ep.base_url))
        ),
        p.dim(&format!("{} · session {id}", tilde(&agent.cwd))),
        String::new(),
        format!("type a message, or {} for commands", p.bold("/")),
        p.dim("/help explains every command and key · /status shows the session"),
    ]
}

/// `/help`: every command and key, with what it does.
fn print_help(p: Painter) {
    let cols = crossterm::terminal::size()
        .map(|(c, _)| c as usize)
        .unwrap_or(80);
    say!("{}", p.bold("  commands"));
    for (name, args, desc) in prompt_ui::COMMANDS {
        let label = if args.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {args}")
        };
        help_row(p, &label, desc, cols);
    }
    say!("{}", p.bold("  keys"));
    for (k, desc) in prompt_ui::KEYS {
        help_row(p, k, desc, cols);
    }
}

/// One `/help` row: the label in a fixed column, the description wrapped
/// at word boundaries with continuation lines indented under it.
fn help_row(p: Painter, label: &str, desc: &str, cols: usize) {
    const INDENT: usize = 4 + 18 + 2;
    for (i, line) in wrap_words(desc, cols.saturating_sub(INDENT + 1).max(20))
        .iter()
        .enumerate()
    {
        let head = if i == 0 {
            format!("    {label:<18}  ")
        } else {
            " ".repeat(INDENT)
        };
        say!("{head}{}", p.dim(line));
    }
}

/// Split text into lines of at most `width` columns at spaces. A word longer
/// than the width gets a line of its own.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ') {
        if !cur.is_empty() && cur.width() + 1 + word.width() > width {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    lines.push(cur);
    lines
}

/// `/status`: the rows from `status_lines`.
fn print_status(p: Painter, rows: &[(String, String)]) {
    for (k, v) in rows {
        say!("    {k:<12}  {}", p.dim(v));
    }
}

fn footer(p: Painter, agent: &Agent, id: &str, started: Instant) {
    let s = started.elapsed().as_secs();
    say!(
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
        return format!("~/{}", rest.display())
            .trim_end_matches('/')
            .to_owned();
    }
    path.display().to_string()
}

fn print_endpoints(cfg: &Config, path: &std::path::Path, p: Painter) {
    let default = cfg.pick(None).map(|e| e.name.clone()).unwrap_or_default();
    let w = cfg.names().map(str::len).max().unwrap_or(4).max(4);
    say_out!(
        "  {:<w$}  {:<9}  {}",
        p.dim("NAME"),
        p.dim("PROTOCOL"),
        p.dim("BASE URL")
    );
    for ep in &cfg.endpoints {
        let mark = if ep.name == default {
            p.red("*")
        } else {
            " ".into()
        };
        say_out!(
            "{mark} {:<w$}  {:<9}  {}",
            ep.name,
            protocol_name(ep),
            ep.base_url
        );
    }
    say_out!(
        "{}",
        p.dim(&format!(
            "* default, set in {} · pick one with --endpoint NAME",
            path.display()
        ))
    );
}

fn protocol_name(ep: &Endpoint) -> &'static str {
    match ep.protocol {
        thor_core::config::Protocol::Anthropic => "anthropic",
        thor_core::config::Protocol::Openai => "openai",
    }
}

async fn self_test(cfg: &Config, p: Painter) -> anyhow::Result<()> {
    say!(
        "{}",
        p.dim("probing each endpoint with a fake key; no model calls")
    );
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
        say!(
            "  {tag} {:<16} {} {}",
            pr.endpoint,
            pr.detail,
            p.dim(&format!("{} ms", pr.ms))
        );
    }
    if bad {
        std::process::exit(1);
    }
    Ok(())
}

/// `thor sessions`: every session in the shared store, whichever interface
/// (thor, the web UI, an editor) ran it last.
fn list_sessions(p: Painter) -> anyhow::Result<()> {
    let store = Store::open_default()?;
    let list = store.list();
    if list.is_empty() {
        say!("{}", p.dim("no saved sessions"));
    }
    for s in list {
        let when = s
            .updated_at
            .get(..16)
            .unwrap_or(&s.updated_at)
            .replace('T', " ");
        let held = match store.holder(&s.id) {
            Some(h) => format!("  (held by {})", h.describe()),
            None => String::new(),
        };
        say_out!(
            "{}  {}  {:<4}  {:<12}  {}{held}",
            s.id,
            when,
            interface_name(s.interface),
            s.endpoint,
            s.title
        );
    }
    Ok(())
}

fn interface_name(i: Interface) -> &'static str {
    match i {
        Interface::Cli => "cli",
        Interface::Web => "web",
        Interface::Acp => "acp",
    }
}

/// Everything the prompt panel shows about the session, as label/value rows.
/// Nothing is abbreviated away: each row says what it is and where it comes from.
/// `thor update` and `/update`: install a release next to this binary.
/// Returns the tag installed, if any.
async fn update_cmd(
    p: Painter,
    version: Option<&str>,
    check: bool,
) -> anyhow::Result<Option<String>> {
    use thor_core::update;
    let http = thor_core::http_client();
    let now = update::current_tag();
    if check {
        let rel = update::check(&http, version).await?;
        let note = if rel.tag_name == now {
            "this is the version running"
        } else {
            "run thor update to install it"
        };
        say!(
            "{}",
            p.dim(&format!(
                "  {} is {} · running {now} · {note}",
                version.unwrap_or("the latest release"),
                rel.tag_name
            ))
        );
        return Ok(None);
    }
    say!(
        "{}",
        p.dim(&format!(
            "  looking up {} in github.com/{}…",
            version.unwrap_or("the latest release"),
            update::REPO
        ))
    );
    match update::update(&http, version).await {
        Ok(o) if o.up_to_date => {
            say!(
                "{}",
                p.dim(&format!(
                    "  already up to date: {now} is the latest release"
                ))
            );
            Ok(None)
        }
        Ok(o) => {
            for path in &o.installed {
                say!(
                    "{}",
                    p.dim(&format!(
                        "  installed {} {} (the old one is kept as {}.previous)",
                        o.tag,
                        tilde(path),
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("")
                    ))
                );
            }
            say!(
                "{}",
                p.dim(&format!(
                    "  {} applies the next time thor (and thord) start · running {now} until then",
                    o.tag
                ))
            );
            Ok(Some(o.tag))
        }
        Err(e) => {
            say!("{} {e}", p.red("update failed:"));
            Ok(None)
        }
    }
}

/// `/effort [LEVEL]`: set or show the reasoning effort for this session.
fn effort_cmd(p: Painter, agent: &mut Agent, arg: Option<&str>) {
    let ep = &mut agent.endpoint;
    let levels = ep.effort_levels();
    if levels.is_empty() {
        say!(
            "{}",
            p.dim(&format!(
                "  {} has no effort setting; nothing is sent",
                ep.name
            ))
        );
        return;
    }
    match arg {
        None => {
            let now = ep.effort_sent().unwrap_or("default (the model decides)");
            say!(
                "{}",
                p.dim(&format!(
                    "  effort {now} · levels: {} · /effort LEVEL or /effort default",
                    levels.join(", ")
                ))
            );
        }
        Some("default") => {
            ep.effort = None;
            say!(
                "{}",
                p.dim("  effort default (the model decides) for this session")
            );
        }
        Some(l) if levels.contains(&l) => {
            ep.effort = Some(l.to_owned());
            say!("{}", p.dim(&format!("  effort {l} for this session")));
        }
        Some(l) => say!(
            "{} {} takes {}, or default; not {l}",
            p.red("error:"),
            ep.name,
            levels.join(", ")
        ),
    }
}

/// `/fast [on|off]`: turn fast mode on or off for this session.
fn fast_cmd(p: Painter, agent: &mut Agent, arg: Option<&str>) {
    let ep = &mut agent.endpoint;
    if !ep.fast_supported() {
        say!(
            "{}",
            p.dim(&format!(
                "  fast mode is not offered by {} with {}",
                ep.name,
                ep.model()
            ))
        );
        return;
    }
    ep.fast = match arg {
        None => !ep.fast,
        Some("on") => true,
        Some("off") => false,
        Some(a) => {
            say!("{} /fast takes on or off, not {a}", p.red("error:"));
            return;
        }
    };
    say!(
        "{}",
        p.dim(&format!(
            "  fast mode {} for this session",
            if ep.fast { "on" } else { "off" }
        ))
    );
}

/// The CONTEXT reading: the last call's input against the window.
fn context_field(used: u64, window: u64) -> prompt_ui::Field {
    use prompt_ui::{Field, Tone};
    let pct = (used * 100).checked_div(window).unwrap_or(0);
    let tone = match pct {
        0..60 => Tone::Plain,
        60..80 => Tone::Busy,
        _ => Tone::Bad,
    };
    let note = if pct >= 80 { " - compacting next" } else { "" };
    Field::new(
        "CONTEXT",
        format!(
            "{} / {} tokens · {pct}% full{note}",
            group(used),
            group(window)
        ),
        tone,
    )
}

/// Every reading on the status panel after STATE, each spelled out in words.
fn panel_fields(agent: &Agent) -> Vec<prompt_ui::Field> {
    use prompt_ui::{Field, Tone};
    use thor_core::auth::KeySource;
    let ep = &agent.endpoint;
    let api = match ep.protocol {
        thor_core::config::Protocol::Anthropic => "Anthropic API",
        thor_core::config::Protocol::Openai => "OpenAI API",
    };
    let host = ep
        .base_url
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(&ep.base_url)
        .trim_end_matches('/');
    let effort = if ep.effort_levels().is_empty() {
        Field::new(
            "EFFORT",
            "N/A - this endpoint has no effort setting",
            Tone::Plain,
        )
    } else {
        match (ep.effort_sent(), &ep.effort) {
            (Some(e), _) => Field::new("EFFORT", e.to_uppercase(), Tone::Plain),
            (None, Some(e)) => Field::new(
                "EFFORT",
                format!("{e} NOT SENT - not a level here"),
                Tone::Bad,
            ),
            (None, None) => Field::new("EFFORT", "DEFAULT - the model decides", Tone::Plain),
        }
    };
    let fast = if !ep.fast_supported() {
        Field::new("FAST", "N/A - not offered for this model", Tone::Plain)
    } else if ep.fast {
        Field::new("FAST", "ON", Tone::Good)
    } else {
        Field::new("FAST", "OFF", Tone::Plain)
    };
    let key = if !ep.key_required {
        Field::new("KEY", "NOT NEEDED", Tone::Plain)
    } else {
        match ep.key_source() {
            KeySource::Env(v) => Field::new("KEY", format!("SET - from ${v}"), Tone::Good),
            KeySource::Saved => Field::new("KEY", "SET - saved with /auth", Tone::Good),
            KeySource::None => Field::new("KEY", "MISSING - /auth to add", Tone::Bad),
        }
    };
    let sandbox = match thor_core::sandbox::active().backend {
        thor_core::sandbox::Backend::None => {
            Field::new("SANDBOX", "OFF - commands run unrestricted", Tone::Bad)
        }
        b => Field::new("SANDBOX", format!("ON - {}", b.name()), Tone::Good),
    };
    // One reading for every source of tools, with the first problem named.
    let tally = agent.tools().tally();
    let tone = if tally.all_ready() {
        Tone::Good
    } else if tally.down.is_empty() {
        Tone::Busy
    } else {
        Tone::Bad
    };
    // Short while all is well; the way to the details when it is not.
    let tools = if tally.all_ready() {
        Field::new("TOOLS", tally.reading(), tone)
    } else {
        Field::new("TOOLS", format!("{} · /tools lists them", tally.reading()), tone)
    };
    // Shown only when there is something to say, so the panel stays small:
    // `/status` always lists both.
    let secrets = (agent.secrets.count(&agent.session_id) > 0).then(|| secrets_field(agent));
    let courier = Some(courier_reading(agent)).filter(|r| !r.starts_with("OFF")).map(|r| Field::new("COURIER", r, Tone::Plain));
    let mut fields = vec![
        Field::new("MODEL", ep.model(), Tone::Plain),
        Field::new(
            "PROVIDER",
            format!("{} · {api} · {host}", ep.name),
            Tone::Plain,
        ),
        effort,
        fast,
        key,
        Field::new("DIR", tilde(&agent.cwd), Tone::Plain),
        context_field(agent.usage.input_tokens, ep.context_window()),
        sandbox,
        tools,
    ];
    fields.extend(secrets);
    fields.extend(courier);
    fields.push(Field::new("SESSION", agent.session_id.clone(), Tone::Plain));
    fields
}

/// How many secrets the session holds, and how long they last.
fn secrets_reading(agent: &Agent) -> String {
    match (agent.secrets.count(&agent.session_id), agent.secrets.kept()) {
        (0, _) => "NONE IN SESSION · /secret set NAME adds one".into(),
        (n, Kept::Keychain) => format!("{n} IN SESSION · values hidden from the model · /secret lists them"),
        (n, Kept::Memory) => format!("{n} IN SESSION · in memory only, lost when thor stops"),
    }
}

/// What courier may reach from this session.
fn courier_reading(agent: &Agent) -> String {
    let skills = thor_core::skills::discover(&agent.cwd, &agent.dirs);
    let m = thor_core::tool::courier::manifest::load(&agent.courier, &agent.dirs, &skills).manifest;
    let routes: usize = m.services.values().map(|s| s.routes.len()).sum();
    let mut parts = Vec::new();
    if routes > 0 {
        parts.push(format!("{routes} ROUTE{} TO {}", if routes == 1 { "" } else { "S" }, m.services.keys().cloned().collect::<Vec<_>>().join(", ")));
    }
    if !m.hosts.is_empty() {
        parts.push(format!("REQUESTS TO {}", m.hosts.join(", ")));
    }
    match &agent.listeners {
        Some(l) => parts.push(l.reading(&agent.session_id)),
        None if !m.listen.is_empty() => parts.push("NOT LISTENING - ports open in sessions run by thord (the web UI)".into()),
        None => {}
    }
    if parts.is_empty() { "OFF - nothing declared under [courier]".into() } else { parts.join(" · ") }
}

fn secrets_field(agent: &Agent) -> prompt_ui::Field {
    use prompt_ui::{Field, Tone};
    let tone = match (agent.secrets.count(&agent.session_id), agent.secrets.kept()) {
        (0, _) => Tone::Plain,
        (_, Kept::Keychain) => Tone::Good,
        (_, Kept::Memory) => Tone::Busy,
    };
    Field::new("SECRETS", secrets_reading(agent), tone)
}

/// What the screen shows while a secret is revealed.
fn secret_overlay(p: Painter, name: &str, value: &str) -> Vec<String> {
    vec![
        format!("  {} {}", p.red_tag(" SECRET "), p.bold(name)),
        String::new(),
        format!("  {value}"),
        String::new(),
        format!("  {}", p.dim(thor_core::tool::secret::REVEAL_WARNING)),
    ]
}

/// `/secret …`: list, show, set, delete and keep the session's secrets.
fn secret_cmd(p: Painter, host: &mut Cli, agent: &Agent, cfg: &Config, cmd: &str) {
    use thor_core::tool::secret::Origin;
    let (vault, session) = (&agent.secrets, agent.session_id.as_str());
    let words: Vec<&str> = cmd.split_whitespace().skip(1).collect();
    let missing = |name: &str| say!("{}", p.dim(&format!("  no secret named {name} in this session · /secret lists them")));
    match words.as_slice() {
        [] => {
            let list = vault.list(session);
            if list.is_empty() {
                say!("{}", p.dim("  no secrets in this session · /secret set NAME adds one; the agent can make its own"));
            }
            for info in list {
                say!("  {}", info.line());
            }
        }
        ["show", name] => {
            let Some(value) = vault.reveal(session, name) else { return missing(name) };
            if host.screen.is_none() {
                say!("{}", p.dim("  /secret show needs thor's full-screen terminal, so the value stays out of your scrollback"));
                return;
            }
            host.set_state(prompt_ui::State::Showing((*name).to_owned()));
            tui::set_overlay(secret_overlay(p, name, &value));
            tokio::task::block_in_place(|| {
                use crossterm::event::{Event, KeyCode};
                while let Ok(ev) = tui::next_event() {
                    if matches!(ev, Event::Key(k) if matches!(k.code, KeyCode::Enter | KeyCode::Esc)) {
                        break;
                    }
                }
            });
            tui::clear_overlay();
            host.set_state(prompt_ui::State::Ready);
            say!("{}", p.dim(&format!("  secret {name} was shown and is hidden again")));
        }
        ["set", name] => {
            if !host.can_take_over() {
                say!("{}", p.dim("  /secret set needs a terminal to type the value on"));
                return;
            }
            let typed = tokio::task::block_in_place(|| {
                auth_ui::read_secret(p, &format!("Value of secret {name}"), "typed masked · enter saves · esc cancels")
            });
            let Ok(Some(value)) = typed else {
                say!("{}", p.dim("  cancelled"));
                return;
            };
            match vault.set(session, name, &value, Origin::User, true) {
                Ok(info) => say!("  {}", info.line()),
                Err(e) => say!("{} {e}", p.red("error:")),
            }
        }
        ["delete", name] => match vault.delete(session, name) {
            Ok(true) => say!("{}", p.dim(&format!("  secret {name} deleted"))),
            Ok(false) => missing(name),
            Err(e) => say!("{} {e}", p.red("error:")),
        },
        ["keep", name, endpoint] => {
            let Some(value) = vault.reveal(session, name) else { return missing(name) };
            if !cfg.names().any(|n| n == *endpoint) {
                say!("{}", p.dim(&format!("  no endpoint named {endpoint} · /providers lists them")));
                return;
            }
            match thor_core::auth::set(endpoint, &value) {
                Ok(path) => say!("{}", p.dim(&format!("  secret {name} saved as the API key of {endpoint} in {}", tilde(&path)))),
                Err(e) => say!("{} {e}", p.red("error:")),
            }
        }
        _ => say!("{}", p.dim("  usage: /secret · /secret show NAME · /secret set NAME · /secret delete NAME · /secret keep NAME ENDPOINT")),
    }
}

fn status_lines(agent: &Agent, cfg_path: Option<&Path>) -> Vec<(String, String)> {
    use thor_core::auth::KeySource;
    let ep = &agent.endpoint;
    let protocol = match ep.protocol {
        thor_core::config::Protocol::Anthropic => "Anthropic Messages API",
        thor_core::config::Protocol::Openai => "OpenAI Chat Completions API",
    };
    let key = if !ep.key_required {
        "not needed (this endpoint takes no key)".to_owned()
    } else {
        match ep.key_source() {
            KeySource::Env(v) => format!("from the environment variable {v}"),
            KeySource::Saved => "saved with /auth in ~/.local/share/thor/auth.json".to_owned(),
            KeySource::None => format!("missing - /auth to save one, or set {}", ep.key_env()),
        }
    };
    let window = ep.context_window();
    let used = agent.usage.input_tokens;
    let compaction = match agent.compaction {
        thor_core::compact::Compaction::Summary => {
            "summarise older turns automatically at 80% of the window"
        }
        thor_core::compact::Compaction::Truncate => {
            "drop older turns automatically at 80% of the window"
        }
        thor_core::compact::Compaction::Off => "off - only /compact shortens the history",
    };
    let sb = thor_core::sandbox::active();
    let sandbox = match sb.backend {
        thor_core::sandbox::Backend::None => {
            "none - bash and file writes run unrestricted".to_owned()
        }
        b => format!(
            "{} - bash and writes limited to the working directory and temp dirs",
            b.name()
        ),
    };
    let rules = agent.rules.rules().len();
    let rules_from = agent
        .rules
        .source
        .as_ref()
        .map(|p| tilde(p))
        .unwrap_or_else(|| "built-in defaults".into());
    let mcp = match &agent.mcp {
        None => "none configured".to_owned(),
        Some(m) => {
            let st = m.status();
            let ok = st.iter().filter(|s| s.ok).count();
            let tools: usize = st.iter().map(|s| s.tools.len()).sum();
            format!(
                "{ok} of {} servers running, {tools} tools · `thor mcp list` for details",
                st.len()
            )
        }
    };
    vec![
        (
            "endpoint".into(),
            format!("{} · {} · {}", ep.name, protocol, ep.base_url),
        ),
        (
            "model".into(),
            format!("{} · /models to change", ep.model()),
        ),
        (
            "effort".into(),
            match (ep.effort_levels(), ep.effort_sent()) {
                ([], _) => "n/a - this endpoint has no effort setting".to_owned(),
                (l, Some(e)) => format!("{e} · levels: {} · /effort to change", l.join(", ")),
                (l, None) => format!(
                    "default (the model decides) · levels: {} · /effort to change",
                    l.join(", ")
                ),
            },
        ),
        (
            "fast mode".into(),
            match (ep.fast_supported(), ep.fast) {
                (false, _) => "n/a - not offered for this endpoint and model".to_owned(),
                (true, on) => format!("{} · /fast to toggle", if on { "on" } else { "off" }),
            },
        ),
        ("API key".into(), key),
        ("directory".into(), tilde(&agent.cwd)),
        (
            "session".into(),
            format!(
                "{} · resume later with thor --resume {}",
                agent.session_id, agent.session_id
            ),
        ),
        (
            "tokens".into(),
            format!(
                "{} in, {} out so far · context window {}",
                group(used),
                group(agent.usage.output_tokens),
                group(window)
            ),
        ),
        ("compaction".into(), compaction.into()),
        ("sandbox".into(), sandbox),
        (
            "permissions".into(),
            format!(
                "{rules} rules from {rules_from}; the last matching rule wins, unmatched tools ask"
            ),
        ),
        ("MCP".into(), mcp),
        ("tools".into(), format!("{} · /tools lists them", agent.tools().tally().reading())),
        ("secrets".into(), secrets_reading(agent)),
        ("courier".into(), courier_reading(agent)),
        (
            "config".into(),
            cfg_path.map(tilde).unwrap_or_else(|| "none found".into()),
        ),
    ]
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
    /// The full-screen UI, on an interactive terminal. While it is up every
    /// line printed with `say!` goes into its transcript.
    screen: Option<tui::Session>,
    /// Permission answers typed in the full-screen UI's box.
    answers: mpsc::UnboundedReceiver<String>,
    answer_tx: mpsc::UnboundedSender<String>,
    /// Running tool calls by id, as shown: for progress notes.
    calls: HashMap<String, String>,
    /// Description of each running `task` call, by call id.
    tasks: std::collections::HashMap<String, String>,
    /// Prompts sent this run, for up/down recall.
    history: Vec<prompt_ui::Line>,
    /// The readings on the status panel, refreshed at every prompt and turn.
    fields: Vec<prompt_ui::Field>,
    /// What thor is doing, the first reading on the panel.
    state: prompt_ui::State,
    /// The endpoint's context window, for the CONTEXT reading mid-turn.
    window: u64,
    /// A release installed by /update this run, applied on the next start.
    staged: Option<String>,
    /// Appends every event to the session's log in the shared store, so the
    /// web UI and editors can show this session's full feed.
    rec: Option<Recorder>,
    /// A failed write to the log was reported already.
    rec_failed: bool,
    /// The lease on the session this terminal holds; every write checks it.
    lease: Option<Arc<Lease>>,
    /// Keeps the lease alive and notices when another device claims it.
    watch: Option<Watch>,
    /// Whether this terminal still holds its session.
    holding: holding::Holding,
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
                    if !std::io::stdin().read_line(&mut buf).is_ok_and(|n| n > 0)
                        || tx.send(buf).is_err()
                    {
                        break;
                    }
                }
            });
        }
        let (answer_tx, answers) = mpsc::unbounded_channel();
        Self {
            p,
            interactive,
            lines,
            want,
            waiting: false,
            text_open: false,
            screen: None,
            answers,
            answer_tx,
            tasks: Default::default(),
            calls: Default::default(),
            history: Vec::new(),
            fields: Vec::new(),
            state: prompt_ui::State::Ready,
            window: 0,
            staged: None,
            rec: None,
            rec_failed: false,
            lease: None,
            watch: None,
            holding: holding::Holding::Mine {
                since: thor_core::now_rfc3339(),
            },
        }
    }

    /// Hold `lease`'s session from now on: its log, heartbeat and watcher.
    /// With `replaces_own`, the previous lease was this client's on the same
    /// session (a `/claim`) and must not remove the new record when dropped.
    fn hold(&mut self, store: &Store, lease: Arc<Lease>, replaces_own: bool) {
        if let Some(old) = self.lease.take() {
            if replaces_own {
                old.disarm();
            }
            old.release();
        }
        self.watch = Some(Watch::start(lease.clone()));
        self.rec = Some(Recorder::guarded(store, lease.clone()));
        self.rec_failed = false;
        self.holding = holding::Holding::mine(lease.holder());
        self.lease = Some(lease);
    }

    /// Give the session up (on quit): it is free for other devices at once.
    fn release(&mut self) {
        self.watch = None;
        if let Some(l) = self.lease.take() {
            l.release();
        }
    }

    /// Take in what the lease watcher saw. True if this terminal was just cut off.
    fn sync_holding(&mut self) -> bool {
        match &self.watch {
            Some(w) => self.holding.observe(&w.state()),
            None => false,
        }
    }

    /// Resolves when another device claims the session.
    fn lost(&self) -> BoxFuture<'static, Option<Holder>> {
        match &self.watch {
            Some(w) => Box::pin(thor_core::lease::lost(w.subscribe())),
            None => Box::pin(std::future::pending()),
        }
    }

    /// Another device claimed the session while `what` (a turn) ran: it was
    /// aborted. Say so in the transcript and on the cockpit.
    fn cut_off(&mut self, by: Option<Holder>, what: &str) {
        self.end_text();
        if !self.sync_holding() && !self.holding.is_cut_off() {
            self.holding = holding::Holding::CutOff { by };
        }
        let claimed = self.holding.claimed().unwrap_or_default();
        say!(
            "{}",
            self.p.red(&format!(
                "  CUT OFF - {claimed} · the running {what} was aborted · {}",
                holding::WAY_BACK
            ))
        );
        if let Some(i) = self.fields.iter().position(|f| f.label == "HOLDER") {
            self.fields[i] = self.holding.field();
        }
        let state = self.holding.state().unwrap_or(prompt_ui::State::Ready);
        self.set_state(state);
    }

    /// Append an event to the session's log. Nothing is written once the
    /// session was claimed elsewhere; the cockpit says so.
    fn record(&mut self, ev: EventKind) {
        let Some(rec) = self.rec.as_mut() else { return };
        if let Err(e) = rec.record(ev)
            && !matches!(e, StoreError::CutOff { .. })
            && !self.rec_failed
        {
            self.rec_failed = true;
            self.end_text();
            say!(
                "{} could not save the session's events: {e}",
                self.p.red("error:")
            );
        }
    }

    /// Re-read every panel reading from the agent.
    fn refresh(&mut self, agent: &Agent) {
        prompt_ui::set_extra_commands(prompt_commands(agent));
        self.sync_holding();
        self.window = agent.endpoint.context_window();
        self.fields = vec![self.holding.field()];
        self.fields.extend(panel_fields(agent));
        let version = match &self.staged {
            None => prompt_ui::Field::new(
                "VERSION",
                thor_core::update::current_tag(),
                prompt_ui::Tone::Plain,
            ),
            Some(t) => prompt_ui::Field::new(
                "VERSION",
                format!(
                    "{} RUNNING · {t} INSTALLED - restart thor to use it",
                    thor_core::update::current_tag()
                ),
                prompt_ui::Tone::Busy,
            ),
        };
        self.fields.push(version);
    }

    /// Change the state reading and redraw the panel if it changed.
    fn set_state(&mut self, state: prompt_ui::State) {
        if self.state != state {
            self.state = state;
            self.show();
        }
    }

    fn show(&self) {
        if self.screen.is_some() {
            tui::set_panel(self.state.clone(), self.fields.clone());
        }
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

    /// Ask whether to start the servers in a project `.mcp.json`.
    async fn confirm_project_mcp(&mut self, u: &mcp::Untrusted) -> bool {
        let p = self.p;
        say!(
            "  {} {} wants to start MCP servers:",
            p.red_tag(" MCP "),
            tilde(&u.path)
        );
        for (name, target) in &u.servers {
            say!("        {name}  {}", p.dim(target));
        }
        if self.screen.is_some() {
            let rows = [
                "yes - trust this file and start them".to_owned(),
                "no - skip them this time".to_owned(),
            ];
            let title = "They run as you, outside the sandbox. Trust this file?";
            return matches!(
                tokio::task::block_in_place(|| auth_ui::pick(p, title, &rows, 1)),
                Ok(Some(0))
            );
        }
        eprint!(
            "        they run as you, outside the sandbox. trust this file? {} yes {} no {} ",
            p.bold("[y]"),
            p.bold("[n]"),
            p.red("›")
        );
        let _ = std::io::stderr().flush();
        let answer = tokio::select! {
            l = self.next_line() => l.unwrap_or_default(),
            _ = tokio::signal::ctrl_c() => String::new(),
        };
        matches!(answer.trim(), "y" | "yes")
    }

    /// The next message. Its `command` is false when its leading `/` was
    /// pasted or dropped into the full-screen UI rather than typed.
    async fn read_prompt(&mut self) -> Option<prompt_ui::Line> {
        self.sync_holding();
        let state = self.holding.state().unwrap_or(prompt_ui::State::Ready);
        if self.screen.is_some() {
            let (p, hist, fields) = (self.p, self.history.clone(), self.fields.clone());
            self.state = state.clone();
            // While waiting for keys, notice a claim from another device and
            // redraw the cockpit as cut off, keeping the line being typed.
            let seen = self.watch.as_ref().map(|w| w.subscribe());
            let mut holding = self.holding.clone();
            let mut recheck = move || {
                let seen = seen.as_ref()?.borrow().clone();
                if !holding.observe(&seen) {
                    return None;
                }
                let mut f = fields.clone();
                if let Some(i) = f.iter().position(|x| x.label == "HOLDER") {
                    f[i] = holding.field();
                }
                Some((holding.state()?, f))
            };
            let fields = self.fields.clone();
            let line = match tokio::task::block_in_place(|| {
                prompt_ui::read(p, &hist, &state, &fields, &mut recheck)
            }) {
                Ok(l) => l,
                Err(e) => {
                    say!("{} {e}", p.red("error:"));
                    None
                }
            };
            if let Some(l) = &line
                && !l.text.trim().is_empty()
                && self.history.last() != Some(l)
            {
                self.history.push(l.clone());
            }
            if self.sync_holding() {
                self.state = self.holding.state().unwrap_or(prompt_ui::State::Ready);
            }
            return line;
        }
        loop {
            eprint!("{} ", self.p.red("›"));
            let _ = std::io::stderr().flush();
            let lost = if self.holding.is_cut_off() {
                Box::pin(std::future::pending())
            } else {
                self.lost()
            };
            // ctrl-c never quits: drop the line and prompt again.
            tokio::select! {
                l = self.next_line() => return l.map(|s| prompt_ui::Line::typed(s.trim_end_matches(['\n', '\r']))),
                _ = tokio::signal::ctrl_c() => say!("{}", self.p.dim("  ctrl-c never quits · /quit or ctrl-d to leave")),
                by = lost => {
                    if !self.sync_holding() {
                        self.holding = holding::Holding::CutOff { by };
                    }
                    let claimed = self.holding.claimed().unwrap_or_default();
                    say!("\r\x1b[2K{}", self.p.red(&format!("  CUT OFF - {claimed} · {}", holding::WAY_BACK)));
                }
            }
        }
    }

    fn end_text(&mut self) {
        if self.text_open {
            say_out!();
            let _ = std::io::stdout().flush();
            self.text_open = false;
        }
    }

    /// Wait for an answer typed in the full-screen UI's box.
    /// One line from the user in the middle of a turn: typed in the box of
    /// the full-screen UI, else at `prompt` on the terminal.
    async fn answer_line(&mut self, prompt: &str) -> Option<String> {
        if self.screen.is_some() {
            tui::ask_begin();
            let line = self.answers.recv().await;
            if let Some(l) = &line {
                say!("        {} {}", self.p.red("›"), l.trim());
            }
            return line;
        }
        eprint!("        {prompt} {} ", self.p.red("›"));
        let _ = std::io::stderr().flush();
        self.next_line().await
    }

    /// Put a tool's question to the user: a link to open, or a form asked
    /// one field at a time.
    async fn question(&mut self, q: &Elicit) -> Elicited {
        use thor_core::events::ElicitAction;
        let p = self.p;
        let answered = |action| Elicited { action, content: None };
        let mut lines = q.message.lines();
        say!("  {} {}: {}", p.red("ask  "), q.source, lines.next().unwrap_or(""));
        for l in lines {
            say!("        {l}");
        }
        let schema = match &q.mode {
            ElicitMode::Url { url } => {
                say!("{}", p.dim("        it wants you to open this link (thor does not open it):"));
                say!();
                say!("        {url}");
                say!();
                loop {
                    say!("{}", p.dim("        a agree · d decline"));
                    match self.answer_line("a agree  d decline").await.as_deref().map(str::trim) {
                        None => return Elicited::cancel(),
                        Some("a" | "y" | "yes") => return answered(ElicitAction::Accept),
                        Some("d" | "n" | "no") => return answered(ElicitAction::Decline),
                        Some(_) => {}
                    }
                }
            }
            ElicitMode::Form { schema } => schema,
        };
        let required: Vec<&str> = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let empty = serde_json::Map::new();
        let props = schema["properties"].as_object().unwrap_or(&empty);
        // Required fields first.
        let mut names: Vec<&String> = props.keys().collect();
        names.sort_by_key(|n| !required.contains(&n.as_str()));
        say!("{}", p.dim("        /decline refuses to answer · ctrl-c stops the turn"));
        let mut content = serde_json::Map::new();
        for name in names {
            let prop = &props[name];
            let must = required.contains(&name.as_str());
            let asking = field_question(name, prop, must);
            loop {
                say!("        {asking}");
                let Some(line) = self.answer_line(name).await else { return Elicited::cancel() };
                let line = line.trim();
                if line == "/decline" {
                    return answered(ElicitAction::Decline);
                }
                if line.is_empty() {
                    if !prop["default"].is_null() {
                        content.insert(name.clone(), prop["default"].clone());
                    } else if must {
                        say!("{}", p.dim("        this one is needed"));
                        continue;
                    }
                    break;
                }
                match field_value(prop, line) {
                    Ok(v) => {
                        content.insert(name.clone(), v);
                        break;
                    }
                    Err(why) => say!("{}", p.dim(&format!("        {why}"))),
                }
            }
        }
        Elicited { action: ElicitAction::Accept, content: Some(Value::Object(content)) }
    }

    async fn ask_in_box(&mut self, ask: &Ask) -> Decision {
        let p = self.p;
        say!(
            "        {}",
            p.dim(&format!(
                "answer in the box: a allow once · A always allow {} · d deny",
                ask.always_pattern
            ))
        );
        tui::ask_begin();
        let d = loop {
            let Some(line) = self.answers.recv().await else {
                break Decision::Deny;
            };
            if let Some(d) = parse_answer(&line) {
                say!("        {} {}", p.red("›"), line.trim());
                break d;
            }
            say!(
                "        {}",
                p.dim(&format!("{:?} is not an answer · a, A or d", line.trim()))
            );
        };
        tui::ask_end();
        self.set_state(prompt_ui::State::Thinking);
        d
    }
}

impl Host for Cli {
    fn emit(&mut self, ev: EventKind) {
        self.record(ev.clone());
        let p = self.p;
        match ev {
            EventKind::TextDelta { text } => {
                self.set_state(prompt_ui::State::Replying);
                tui::text_out(&text);
                self.text_open = !text.ends_with('\n');
            }
            EventKind::ToolCall {
                call_id,
                tool,
                summary,
                ..
            } => {
                self.end_text();
                self.calls.insert(call_id.clone(), thor_core::tool::short(&tool).to_owned());
                if tool == thor_core::subagent::TOOL {
                    self.tasks.insert(call_id, summary.clone());
                }
                self.set_state(prompt_ui::State::Tool(tool.clone()));
                say!("  {} {}", p.red(&format!("{:<5}", thor_core::tool::short(&tool))), one_line(&summary));
                tui::render_now();
            }
            EventKind::ToolResult { call_id, ok, summary, .. } => {
                self.calls.remove(&call_id);
                let s = format!("        {}", one_line(&summary));
                say!("{}", if ok { p.dim(&s) } else { p.red(&s) });
                self.set_state(prompt_ui::State::Thinking);
                tui::render_now();
            }
            EventKind::Usage { input_tokens, .. } => {
                if let Some(f) = self.fields.iter_mut().find(|f| f.label == "CONTEXT") {
                    *f = context_field(input_tokens, self.window);
                }
                self.show();
            }
            EventKind::PermissionRequest {
                tool,
                summary,
                rule,
                ..
            } => {
                self.end_text();
                let why = match rule {
                    Some(r) => format!("rule {r}"),
                    None => "no rule matched".into(),
                };
                say!(
                    "  {} {tool} {}  {}",
                    p.red_tag(" ASK "),
                    one_line(&summary),
                    p.dim(&why)
                );
                self.set_state(prompt_ui::State::Asking(tool.clone()));
            }
            EventKind::Error { message } => {
                self.end_text();
                say!("{} {message}", p.red("error:"));
            }
            EventKind::Notice { text } => {
                self.end_text();
                say!("{}", p.dim(&format!("  {text}")));
            }
            EventKind::SecretShown { name, .. } => {
                say!("{}", p.dim(&format!("        secret {name} was shown on your screen, not to the model")));
            }
            EventKind::Compacted {
                before_tokens,
                after_messages,
                strategy,
            } => {
                self.end_text();
                if let Some(f) = self.fields.iter_mut().find(|f| f.label == "CONTEXT") {
                    *f = context_field(0, self.window);
                }
                self.show();
                say!(
                    "{}",
                    p.dim(&compacted_line(before_tokens, after_messages, &strategy))
                );
            }
            EventKind::Subagent { call_id, event } => {
                self.end_text();
                let label = self
                    .tasks
                    .get(&call_id)
                    .map(String::as_str)
                    .unwrap_or("task");
                if let Some((line, ok)) = subagent_line(label, &event) {
                    say!("{}", if ok { p.dim(&line) } else { p.red(&line) });
                }
            }
            _ => {}
        }
    }

    fn elicit(&mut self, question: Elicit) -> BoxFuture<'_, Elicited> {
        Box::pin(async move {
            self.end_text();
            if !self.interactive {
                say!(
                    "{}",
                    self.p.dim(&format!("        {} has a question; cancelled: no terminal to answer on", question.source))
                );
                return Elicited::cancel();
            }
            self.set_state(prompt_ui::State::Question(question.source.clone()));
            let answer = self.question(&question).await;
            tui::ask_end();
            self.set_state(prompt_ui::State::Thinking);
            answer
        })
    }

    fn reveal(&mut self, secret: thor_core::tool::secret::Reveal) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            // Only on thor's own screen: anywhere else the value would stay
            // in a scrollback or a redirected file.
            if self.screen.is_none() {
                return false;
            }
            self.end_text();
            self.set_state(prompt_ui::State::Showing(secret.name.clone()));
            tui::set_overlay(secret_overlay(self.p, &secret.name, &secret.value));
            // Hidden again even when ctrl-c drops the turn mid-wait.
            struct Hide;
            impl Drop for Hide {
                fn drop(&mut self) {
                    tui::ask_end();
                    tui::clear_overlay();
                }
            }
            let hide = Hide;
            tui::ask_begin();
            let hidden = self.answers.recv().await.is_some();
            drop(hide);
            self.set_state(prompt_ui::State::Thinking);
            hidden
        })
    }

    fn progress(&mut self, call_id: &str, note: &str) {
        let tool = self.calls.get(call_id).cloned().unwrap_or_else(|| "a tool".to_owned());
        self.set_state(prompt_ui::State::Tool(format!("{tool} · {}", one_line(note))));
    }

    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision> {
        Box::pin(async move {
            let p = self.p;
            if !self.interactive {
                say!("{}", p.dim("        denied: no terminal to ask on (add an allow rule to permissions.toml)"));
                return Decision::Deny;
            }
            if self.screen.is_some() {
                return self.ask_in_box(&ask).await;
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
                    say!();
                    return Decision::Deny;
                };
                if let Some(d) = parse_answer(&line) {
                    self.set_state(prompt_ui::State::Thinking);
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
                say!("removed the saved key for {name}");
            } else {
                say!("{name} has no saved key");
            }
        }
        Some(AuthCmd::Set { name: Some(name) }) if !tty => {
            cfg.endpoint(&name)?;
            let mut key = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut key)?;
            let path = thor_core::auth::set(&name, &key)?;
            say!("saved the key for {name} in {}", path.display());
        }
        Some(AuthCmd::Set { name: Some(name) }) => {
            auth_ui::set_key(p, cfg.endpoint(&name)?)?;
        }
        Some(AuthCmd::Set { name: None }) | None => {
            if !tty {
                anyhow::bail!(
                    "no terminal for the picker; use `thor auth set NAME` with the key on stdin"
                );
            }
            auth_ui::menu(p, cfg, cfg.default_endpoint.as_deref())?;
        }
    }
    Ok(())
}

/// The dim line shown when the history was compacted.
fn compacted_line(before_tokens: u64, after_messages: usize, strategy: &str) -> String {
    format!(
        "  ── context compacted ({strategy}) · {} tokens → {after_messages} messages",
        group(before_tokens)
    )
}

/// One compact line for a subagent's activity, and whether it went well.
fn subagent_line(label: &str, ev: &EventKind) -> Option<(String, bool)> {
    let label = one_line(label);
    match ev {
        EventKind::ToolCall { tool, summary, .. } => Some((
            format!("    ┆ {label} · {tool} {}", one_line(summary)),
            true,
        )),
        EventKind::ToolResult {
            ok: false, summary, ..
        } => Some((
            format!("    ┆ {label} · failed: {}", one_line(summary)),
            false,
        )),
        EventKind::Error { message } => Some((
            format!("    ┆ {label} · error: {}", one_line(message)),
            false,
        )),
        EventKind::Compacted { .. } => Some((format!("    ┆ {label} · context compacted"), true)),
        _ => None,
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
    if cut.len() < s.len() {
        format!("{cut}…")
    } else {
        cut.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered() -> Vec<(String, mcp::Prompt)> {
        let arg = |name: &str, required: bool| mcp::PromptArg { name: name.into(), description: String::new(), required };
        vec![(
            "notes".to_owned(),
            mcp::Prompt { name: "summarize".into(), description: "Summarize a file.".into(), arguments: vec![arg("path", true), arg("style", false)] },
        )]
    }

    #[test]
    fn server_prompts_take_words_and_named_arguments() {
        let o = offered();
        let args = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>();
        let ok = |cmd: &str| prompt_call(cmd, &o).unwrap().unwrap();
        assert_eq!(ok("notes:summarize README.md"), ("notes".into(), "summarize".into(), args(&[("path", "README.md")])));
        // The last argument takes the rest of the line.
        assert_eq!(ok("notes:summarize a.md in three lines").2, args(&[("path", "a.md"), ("style", "in three lines")]));
        assert_eq!(ok("notes:summarize style=short a.md").2, args(&[("path", "a.md"), ("style", "short")]));
        // A word with `=` that names no argument is a value.
        assert_eq!(ok("notes:summarize x=1.md").2, args(&[("path", "x=1.md")]));
        let usage = prompt_call("notes:summarize", &o).unwrap().unwrap_err();
        assert!(usage.contains("needs path") && usage.contains("<path> [style]"), "{usage}");
        // Not a prompt any server offers: left for the command dispatcher.
        assert!(prompt_call("notes:other x", &o).is_none());
        assert!(prompt_call("models opus", &o).is_none());
        assert!(prompt_call("Users/me/a:b.png", &o).is_none());
    }

    #[test]
    fn form_answers_become_the_values_the_schema_asks_for() {
        assert_eq!(field_value(&json!({"type": "string"}), " octocat "), Ok(json!("octocat")));
        assert_eq!(field_value(&json!({"type": "boolean"}), "Y"), Ok(json!(true)));
        assert_eq!(field_value(&json!({"type": "boolean"}), "no"), Ok(json!(false)));
        assert!(field_value(&json!({"type": "boolean"}), "maybe").is_err());
        assert_eq!(field_value(&json!({"type": "integer"}), "42"), Ok(json!(42)));
        assert!(field_value(&json!({"type": "integer"}), "4.2").is_err());
        assert_eq!(field_value(&json!({"type": "number"}), "4.5"), Ok(json!(4.5)));
        assert!(field_value(&json!({"type": "number"}), "nan").is_err());
        // Choices by value, by label or by number.
        let seat = json!({"type": "string", "enum": ["window", "aisle"]});
        assert_eq!(field_value(&seat, "aisle"), Ok(json!("aisle")));
        assert_eq!(field_value(&seat, "1"), Ok(json!("window")));
        assert!(field_value(&seat, "middle").is_err());
        let titled = json!({"type": "string", "oneOf": [{"const": "sea", "title": "Sea view"}, {"const": "city", "title": "City view"}]});
        assert_eq!(field_value(&titled, "City view"), Ok(json!("city")));
        let many = json!({"type": "array", "items": {"type": "string", "enum": ["a", "b", "c"]}});
        assert_eq!(field_value(&many, "a, 3"), Ok(json!(["a", "c"])));
        assert!(field_value(&many, "a, z").is_err());
    }

    #[test]
    fn form_questions_say_what_to_type() {
        let q = field_question("age", &json!({"type": "integer", "title": "Your age", "description": "In years."}), true);
        assert_eq!(q, "Your age - In years. (a whole number)");
        let q = field_question("seat", &json!({"type": "string", "enum": ["window", "aisle"], "default": "aisle"}), false);
        assert_eq!(q, "seat (one of: 1 window, 2 aisle) · enter for aisle");
        let q = field_question("view", &json!({"type": "string", "oneOf": [{"const": "sea", "title": "Sea view"}]}), false);
        assert_eq!(q, "view (one of: 1 Sea view) · enter to skip");
        assert_eq!(field_question("mail", &json!({"type": "string", "format": "email"}), true), "mail (an email address)");
    }

    #[test]
    fn wrap_words_keeps_lines_within_width() {
        let lines = wrap_words("one two three four five six seven", 10);
        assert_eq!(lines, ["one two", "three four", "five six", "seven"]);
        assert!(lines.iter().all(|l| l.len() <= 10));
        assert_eq!(wrap_words("short", 10), ["short"]);
        assert_eq!(wrap_words("abcdefghijkl x", 5), ["abcdefghijkl", "x"]);
    }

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
    fn compaction_and_subagent_lines() {
        assert_eq!(
            compacted_line(102_400, 5, "summary"),
            "  ── context compacted (summary) · 102,400 tokens → 5 messages"
        );
        let call = EventKind::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            summary: "cargo test".into(),
            input: serde_json::json!({}),
        };
        assert_eq!(
            subagent_line("find uses", &call),
            Some(("    ┆ find uses · bash cargo test".into(), true))
        );
        let ok = EventKind::ToolResult {
            call_id: "c1".into(),
            ok: true,
            summary: "ok".into(),
            output: String::new(),
        };
        assert_eq!(subagent_line("x", &ok), None);
        let bad = EventKind::ToolResult {
            call_id: "c1".into(),
            ok: false,
            summary: "exit 1".into(),
            output: String::new(),
        };
        assert_eq!(
            subagent_line("x", &bad),
            Some(("    ┆ x · failed: exit 1".into(), false))
        );
    }

    #[test]
    fn prompt_and_subcommands_parse() {
        let a = Args::try_parse_from(["thor", "-e", "pxpipe", "fix", "the", "bug"]).unwrap();
        assert_eq!(a.prompt.join(" "), "fix the bug");
        assert_eq!(a.endpoint.as_deref(), Some("pxpipe"));
        assert!(matches!(
            Args::try_parse_from(["thor", "endpoints"]).unwrap().cmd,
            Some(Cmd::Endpoints { action: None })
        ));
        assert!(matches!(
            Args::try_parse_from([
                "thor",
                "endpoints",
                "add",
                "x",
                "--url",
                "https://x",
                "--no-key"
            ])
            .unwrap()
            .cmd,
            Some(Cmd::Endpoints {
                action: Some(EpCmd::Add { no_key: true, .. })
            })
        ));
        assert!(matches!(
            Args::try_parse_from(["thor", "setup"]).unwrap().cmd,
            Some(Cmd::Setup)
        ));
        // A prompt word that isn't a subcommand still reads as a prompt.
        assert!(
            Args::try_parse_from(["thor", "set", "up", "ci"])
                .unwrap()
                .cmd
                .is_none()
        );
        assert!(matches!(
            Args::try_parse_from(["thor", "-C", "/tmp", "mcp", "list"])
                .unwrap()
                .cmd,
            Some(Cmd::Mcp { cmd: McpCmd::List })
        ));
    }
}
