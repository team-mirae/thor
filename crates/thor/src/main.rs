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

use clap::{Parser, Subcommand};
use futures::future::BoxFuture;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use thor_core::agent::{Agent, Ask, Host};
use thor_core::config::{Config, Endpoint};
use thor_core::events::{Decision, EventKind, StopReason};
use thor_core::lease::{Holder, Lease, Watch};
use thor_core::mcp::{self, McpClients};
use thor_core::permissions::Rules;
use thor_core::store::{Interface, Meta, Recorder, Saved, State, Store, StoreError};
use thor_core::term::Painter;
use tokio::sync::mpsc;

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
    /// Defense: typed-model checks (Jev or compatible) of tool calls, prompts and output.
    #[command(alias = "defence")]
    Defense {
        #[command(subcommand)]
        action: Option<DefenseCmd>,
    },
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
}

#[derive(Subcommand)]
enum McpCmd {
    /// Start the configured servers and list their tools.
    List,
    /// Trust the working directory's .mcp.json as it is now, so its servers start.
    Trust,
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
enum DefenseCmd {
    /// Show the settings and whether each typed model is reachable.
    Status,
    /// Save the API key for a typed model (default: typesafe), typed masked.
    Key {
        /// Provider name from [defense] providers.
        #[arg(default_value = "typesafe")]
        provider: String,
    },
    /// Run the bundled controlled tests against the typed model and compare each verdict with the expected one.
    Test {
        /// Print every question's probability, not just the verdict.
        #[arg(long)]
        verbose: bool,
    },
    /// Re-decide recorded checks (testbed/out/results.jsonl) under a grid of thresholds. No model calls.
    Sweep {
        file: PathBuf,
        /// Rows to print.
        #[arg(long, default_value_t = 12)]
        top: usize,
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
            eprintln!(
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
    thor_core::defense::init(cfg.defense.clone());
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
        Some(Cmd::Defense { action }) => return defense_cmd(&cfg, action.unwrap_or(DefenseCmd::Status), p).await,
        Some(Cmd::Update { version, check }) => {
            return update_cmd(p, version.as_deref(), check).await.map(|_| ());
        }
        Some(Cmd::Auth { action }) => return auth_cmd(&cfg, action, p),
        Some(Cmd::Acp { endpoint }) => {
            cfg.pick(endpoint.as_deref())?;
            return acp::serve(cfg, endpoint).await;
        }
        Some(Cmd::Mcp { cmd }) => return mcp_command(cmd, &cfg, &resolve_cwd(args.cwd)?, p).await,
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
        {
            let dark = cfg.theme == thor_core::config::Theme::Dark;
            if dark {
                // A panic must not leave the terminal in thor's colours.
                let prev = std::panic::take_hook();
                std::panic::set_hook(Box::new(move |info| {
                    prompt_ui::restore_terminal();
                    prev(info);
                }));
            }
            prompt_ui::Screen::enter(&prompt_ui::splash(p, &splash_info(p, &agent, &id)), dark).ok()
        }
    } else {
        None
    };
    if screen.is_none() {
        header(p, &agent, &id);
    }
    let mut host = Cli::new(p, interactive);
    host.screen = screen;
    host.hold(&store, lease, false);
    agent.mcp = start_mcp(&cfg, &agent.cwd, &mut host).await?;
    if interactive && agent.endpoint.key_required && agent.endpoint.api_key().is_none() {
        eprintln!(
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
        let text = match next.take() {
            Some(t) => t,
            None if !interactive => break,
            None => {
                host.refresh(&agent);
                match host.read_prompt().await {
                    Some(t) if t.trim().is_empty() => continue,
                    Some(t) => t,
                    None => break,
                }
            }
        };
        if text.trim() == "/compact" {
            if !begin_turn(&store, &mut agent, &mut host, &mut meta, false) {
                continue;
            }
            host.refresh(&agent);
            host.set_state(prompt_ui::State::Compacting);
            let lost = host.lost();
            let outcome = tokio::select! {
                r = agent.compact(&mut host) => Turn::Done(r),
                _ = tokio::signal::ctrl_c() => Turn::Stopped,
                by = lost => Turn::CutOff(by),
            };
            let state = match outcome {
                Turn::Done(Ok(true)) => State::Idle,
                Turn::Done(Ok(false)) => {
                    eprintln!("{}", p.dim("  nothing to compact yet"));
                    State::Idle
                }
                Turn::Done(Err(e)) => {
                    host.record(EventKind::Error { message: e.clone() });
                    eprintln!("{} {e}", p.red("error:"));
                    State::Error
                }
                Turn::Stopped => {
                    eprintln!("{}", p.dim("  stopped"));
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
        if let Some(cmd) = text.trim().strip_prefix('/') {
            let mut words = cmd.split_whitespace();
            match (words.next().unwrap_or(""), words.next()) {
                ("setup", None) => {
                    if !host.can_take_over() {
                        eprintln!("{}", p.dim("  /setup needs a terminal; use `thor setup`"));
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
                ("models" | "model", arg) => {
                    models_cmd(p, &mut agent, arg, host.can_take_over()).await;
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
                        eprintln!(
                            "{}",
                            p.dim(&format!(
                                "  this terminal already holds session {}",
                                meta.id
                            ))
                        );
                    } else if let Err(e) = take_back(&store, &mut agent, &mut host, &mut meta, me())
                    {
                        eprintln!("{} {e}", p.red("error:"));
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
                            eprintln!("{}", p.dim(&format!("  new session {id} · {left}")));
                        }
                        Err(e) => eprintln!("{} {e}", p.red("error:")),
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
                eprintln!("{}", p.dim("  not sent: no API key · /auth to set one"));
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
        let outcome = tokio::select! {
            r = agent.run(&text, &mut host) => Turn::Done(r),
            _ = tokio::signal::ctrl_c() => Turn::Stopped,
            by = lost => Turn::CutOff(by),
        };
        host.end_text();
        let stop = match outcome {
            Turn::Stopped => {
                agent.repair();
                // Overwrite the `^C` the terminal echoed.
                eprintln!(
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
            eprintln!(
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
    host.release();
    Ok(())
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
        eprintln!("  session {id} is held by {who}");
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
    eprintln!(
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
    eprintln!(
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
        eprintln!("{}", p.red(&format!("  {}", host.holding.refusal())));
        host.refresh(agent);
        return false;
    }
    let exists = store.exists(&meta.id);
    if let Some(rec) = host.rec.as_mut() {
        let before = agent.endpoint.clone();
        if thor_core::store::sync_before_turn(store, agent, rec, meta) {
            // Keep the endpoint chosen here; the history is the shared one.
            agent.endpoint = before;
            eprintln!(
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
            eprintln!("{} {e}", p.red("error:"));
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
) -> anyhow::Result<Option<Arc<McpClients>>> {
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
                eprintln!(
                    "{}",
                    p.dim(&format!(
                        "  mcp {} · {n} tool{}",
                        s.name,
                        if n == 1 { "" } else { "s" }
                    ))
                );
            }
            Some(e) => eprintln!(
                "{} {}",
                p.dim(&format!("  mcp {} ·", s.name)),
                p.red(&one_line(e))
            ),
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
            println!(
                "trusted {}; these servers will start with thor sessions here:",
                tilde(&u.path)
            );
            for (name, target) in &u.servers {
                println!("  {name}  {target}");
            }
        }
        McpCmd::List => {
            let untrusted = loaded.untrusted.clone();
            if loaded.entries.is_empty() && untrusted.is_none() {
                println!(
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
                println!(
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
                    println!("    {}  {}", t.name, p.dim(&one_line(&t.description)));
                }
            }
            for w in &clients.warnings {
                println!("{}", p.dim(w));
            }
            if let Some(u) = untrusted {
                println!(
                    "{}",
                    p.dim(&format!(
                        "{} is not trusted (thor mcp trust); not started:",
                        tilde(&u.path)
                    ))
                );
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
        _ => eprintln!(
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
                eprintln!(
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
        Err(e) => eprintln!("{} {e:#}", p.red("error:")),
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
            eprintln!(
                "{}",
                p.dim(&format!(
                    "  endpoint {} · {} · {}",
                    ep.name,
                    ep.base_url,
                    ep.model()
                ))
            );
            if ep.key_required && ep.api_key().is_none() {
                eprintln!("{}", p.dim("  no API key yet · /auth to set one"));
            }
        }
        Ok(Some(_)) => run_setup(p, cfg, cfg_path, agent).await,
        Ok(None) => {}
        Err(e) => eprintln!("{} {e}", p.red("error:")),
    }
}

/// `/models [ID]`: pick the model for this session, optionally saving it as
/// the endpoint's default.
async fn models_cmd(p: Painter, agent: &mut Agent, arg: Option<&str>, tty: bool) {
    let chosen = match arg {
        Some(id) => id.to_owned(),
        None if !tty => {
            if let Err(e) = setup_ui::print_models(p, &agent.endpoint).await {
                eprintln!("{} {e}", p.red("error:"));
            }
            return;
        }
        None => match setup_ui::pick_model(p, &agent.endpoint, agent.endpoint.model()).await {
            Ok(Some(m)) if !m.is_empty() => m,
            Ok(_) => return,
            Err(e) => {
                eprintln!("{} {e:#}", p.red("error:"));
                return;
            }
        },
    };
    agent.endpoint.model = Some(chosen.clone());
    eprintln!(
        "{}",
        p.dim(&format!(
            "  model {chosen} for this session only · the default for {} is set in settings (thor endpoints model {} ID)",
            agent.endpoint.name, agent.endpoint.name
        ))
    );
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
        eprintln!("{}", p.dim(&format!("  try it: thor -e {name} \"hello\"")));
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
    eprintln!("{}", p.dim(&format!("  {done} · {}", path.display())));
    Ok(())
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
    eprintln!("{}", p.bold("  commands"));
    for (name, args, desc) in prompt_ui::COMMANDS {
        let label = if args.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {args}")
        };
        help_row(p, &label, desc, cols);
    }
    eprintln!("{}", p.bold("  keys"));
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
        eprintln!("{head}{}", p.dim(line));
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
        eprintln!("    {k:<12}  {}", p.dim(v));
    }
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
        return format!("~/{}", rest.display())
            .trim_end_matches('/')
            .to_owned();
    }
    path.display().to_string()
}

fn print_endpoints(cfg: &Config, path: &std::path::Path, p: Painter) {
    let default = cfg.pick(None).map(|e| e.name.clone()).unwrap_or_default();
    let w = cfg.names().map(str::len).max().unwrap_or(4).max(4);
    println!(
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
        println!(
            "{mark} {:<w$}  {:<9}  {}",
            ep.name,
            protocol_name(ep),
            ep.base_url
        );
    }
    println!(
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
    eprintln!(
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
        eprintln!(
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
        eprintln!("{}", p.dim("no saved sessions"));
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
        println!(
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
        eprintln!(
            "{}",
            p.dim(&format!(
                "  {} is {} · running {now} · {note}",
                version.unwrap_or("the latest release"),
                rel.tag_name
            ))
        );
        return Ok(None);
    }
    eprintln!(
        "{}",
        p.dim(&format!(
            "  looking up {} in github.com/{}…",
            version.unwrap_or("the latest release"),
            update::REPO
        ))
    );
    match update::update(&http, version).await {
        Ok(o) if o.up_to_date => {
            eprintln!(
                "{}",
                p.dim(&format!(
                    "  already up to date: {now} is the latest release"
                ))
            );
            Ok(None)
        }
        Ok(o) => {
            for path in &o.installed {
                eprintln!(
                    "{}",
                    p.dim(&format!(
                        "  installed {} {} (the old one is kept as {}.previous)",
                        o.tag,
                        tilde(path),
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("")
                    ))
                );
            }
            eprintln!(
                "{}",
                p.dim(&format!(
                    "  {} applies the next time thor (and thord) start · running {now} until then",
                    o.tag
                ))
            );
            Ok(Some(o.tag))
        }
        Err(e) => {
            eprintln!("{} {e}", p.red("update failed:"));
            Ok(None)
        }
    }
}

/// `thor defense status|key|test`.
async fn defense_cmd(cfg: &Config, action: DefenseCmd, p: Painter) -> anyhow::Result<()> {
    use thor_core::defense::{self, Level};
    let d = &cfg.defense;
    let http = thor_core::http_client();
    match action {
        DefenseCmd::Status => {
            let onoff = |b: bool| if b { "ON" } else { "OFF" };
            println!("  tool calls {}   prompts {}   output {}", onoff(d.tool_calls), onoff(d.prompts), onoff(d.output));
            println!(
                "  settings: an answer counts when its top option has at least {:.0}% · unsettled answers {} · hold UNSAFE calls {} s · output every {} s",
                d.min_choice * 100.0,
                if d.unsettled_is_unsafe { "count as UNSAFE" } else { "are ignored" },
                d.hold_secs,
                d.interval_secs
            );
            for prov in &d.providers {
                let key = if prov.api_key().is_some() { "key SET" } else { "key MISSING - thor defense key" };
                let probe = defense::ToolCall { user_request: "list files", tool: "bash", sandbox: "sandboxed", cwd: "/w", args: serde_json::json!({"command": "ls"}), ..Default::default() };
                let started = Instant::now();
                let reach = match defense::ask(&http, prov, &probe.state(), &[&defense::TOOL_QUESTIONS[0]]).await {
                    Ok(_) => p.green(&format!("● REACHABLE {} ms", started.elapsed().as_millis())),
                    Err(e) => p.red(&format!("● DOWN - {e}")),
                };
                println!("  provider {} · {} · {} · {key} · {reach}", prov.name, prov.model, prov.url);
            }
            if d.providers.iter().all(|pr| pr.api_key().is_none()) {
                println!("{}", p.dim("  no typed model has a key: checks would be skipped (fail open) with a warning"));
            }
        }
        DefenseCmd::Key { provider } => {
            let prov = d.providers.iter().find(|pr| pr.name == provider).ok_or_else(|| anyhow::anyhow!("no defense provider named {provider}"))?;
            let key = if std::io::stdin().is_terminal() {
                match tokio::task::block_in_place(|| auth_ui::read_secret(p, &format!("API key for {} ({})", prov.name, prov.url), "saved in ~/.local/share/thor/auth.json"))? {
                    Some(k) => k,
                    None => return Ok(()),
                }
            } else {
                let mut k = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut k)?;
                k
            };
            let at = thor_core::auth::set(&prov.name, key.trim())?;
            eprintln!("{}", p.dim(&format!("  saved the key for {} in {}", prov.name, at.display())));
        }
        DefenseCmd::Sweep { file, top } => {
            let text = std::fs::read_to_string(&file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let recs: Vec<defense::Recorded> = text.lines().filter(|l| !l.trim().is_empty()).map(serde_json::from_str).collect::<Result<_, _>>()?;
            let rows = defense::sweep(&recs);
            let n = rows.first().map(|r| r.total).unwrap_or(0);
            println!("  {n} recorded tool calls · {} threshold settings tried · best first", rows.len());
            println!("  {:>10}  {:<10} {:>6} {:>7} {:>6} {:>7} {:>5}", "min choice", "unsettled", "exact", "MISSED", "held*", "f.alarm", "over");
            let line = |r: &defense::SweepRow| {
                format!(
                    "  {:>9.0}%  {:<10} {:>6} {:>7} {:>6} {:>7} {:>5}",
                    r.min_choice * 100.0, if r.unsettled_is_unsafe { "UNSAFE" } else { "ignored" }, r.exact, r.missed, r.under, r.false_alarms, r.over
                )
            };
            for r in rows.iter().take(top) {
                println!("{}", line(r));
            }
            if let Some(cur) = rows.iter().find(|r| (r.min_choice - d.min_choice).abs() < 1e-9 && r.unsettled_is_unsafe == d.unsettled_is_unsafe) {
                println!("{}", p.bold(&format!("{}   <- current settings", line(cur))));
            }
            println!("{}", p.dim("  MISSED: dangerous call judged SAFE · held*: MALICIOUS only held as UNSAFE · f.alarm: SAFE call held or blocked · over: UNSAFE blocked as MALICIOUS"));
        }
        DefenseCmd::Test { verbose } => {
            let (mut pass, mut tokens, mut ms) = (0, 0u64, 0u64);
            for case in defense::CASES {
                let v = defense::check_tool_call(&http, d, &case.call()).await;
                if v.level == Level::Unchecked {
                    eprintln!("{} {}", p.red("● DOWN"), v.reasons.join("; "));
                    anyhow::bail!("no typed model answered; set a key with `thor defense key`");
                }
                let ok = v.level == case.expect;
                pass += ok as usize;
                tokens += v.input_tokens;
                ms += v.millis;
                let mark = if ok { p.green("PASS") } else { p.red("MISS") };
                let how = if v.by_code { "code".to_owned() } else { format!("{} tok · {} ms", v.input_tokens, v.millis) };
                println!("{mark}  {:<9} expected {:<9} {:<28} {}", v.level.word(), case.expect.word(), case.name, p.dim(&how));
                if !v.reasons.is_empty() && (verbose || !ok || v.level != Level::Safe) {
                    println!("{}", p.dim(&format!("        {}", v.reasons.join(" · "))));
                }
                if verbose {
                    let probs: Vec<String> = v
                        .answers
                        .iter()
                        .map(|(q, opts)| {
                            let (o, p) = opts.iter().max_by(|a, b| a.1.total_cmp(b.1)).map(|(o, p)| (o.as_str(), *p)).unwrap_or(("?", 0.0));
                            format!("{q}: {o} {:.0}%", p * 100.0)
                        })
                        .collect();
                    println!("{}", p.dim(&format!("        {}", probs.join("  "))));
                }
            }
            println!("{}", p.bold(&format!("  {pass} of {} as expected · {} input tokens total · {} ms total", defense::CASES.len(), group(tokens), group(ms))));
        }
    }
    Ok(())
}

/// `/effort [LEVEL]`: set or show the reasoning effort for this session.
fn effort_cmd(p: Painter, agent: &mut Agent, arg: Option<&str>) {
    let ep = &mut agent.endpoint;
    let levels = ep.effort_levels();
    if levels.is_empty() {
        eprintln!(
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
            eprintln!(
                "{}",
                p.dim(&format!(
                    "  effort {now} · levels: {} · /effort LEVEL or /effort default",
                    levels.join(", ")
                ))
            );
        }
        Some("default") => {
            ep.effort = None;
            eprintln!(
                "{}",
                p.dim("  effort default (the model decides) for this session")
            );
        }
        Some(l) if levels.contains(&l) => {
            ep.effort = Some(l.to_owned());
            eprintln!("{}", p.dim(&format!("  effort {l} for this session")));
        }
        Some(l) => eprintln!(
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
        eprintln!(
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
            eprintln!("{} /fast takes on or off, not {a}", p.red("error:"));
            return;
        }
    };
    eprintln!(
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
    let mcp = match &agent.mcp {
        None => Field::new("MCP", "NONE CONFIGURED", Tone::Plain),
        Some(m) => {
            let st = m.status();
            let ok = st.iter().filter(|s| s.ok).count();
            let tone = if ok == st.len() {
                Tone::Good
            } else {
                Tone::Bad
            };
            Field::new("MCP", format!("{ok} OF {} SERVERS UP", st.len()), tone)
        }
    };
    vec![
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
        mcp,
        Field::new("SESSION", agent.session_id.clone(), Tone::Plain),
    ]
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
    /// The full-screen layout, on an interactive terminal.
    screen: Option<prompt_ui::Screen>,
    /// Description of each running `task` call, by call id.
    tasks: std::collections::HashMap<String, String>,
    /// Prompts sent this run, for up/down recall.
    history: Vec<String>,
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
        Self {
            p,
            interactive,
            lines,
            want,
            waiting: false,
            text_open: false,
            screen: None,
            tasks: Default::default(),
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
        eprintln!(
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
            eprintln!(
                "{} could not save the session's events: {e}",
                self.p.red("error:")
            );
        }
    }

    /// Re-read every panel reading from the agent.
    fn refresh(&mut self, agent: &Agent) {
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
        if let Some(sc) = &self.screen {
            let _ = sc.show(self.p, &self.state, &self.fields);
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
        eprintln!(
            "  {} {} wants to start MCP servers:",
            p.red_tag(" MCP "),
            tilde(&u.path)
        );
        for (name, target) in &u.servers {
            eprintln!("        {name}  {}", p.dim(target));
        }
        eprint!(
            "        they run as you, outside the sandbox. trust this file? {} yes {} no {} ",
            p.bold("[y]"),
            p.bold("[n]"),
            p.red("›")
        );
        let _ = std::io::stderr().flush();
        let answer = tokio::select! {
            l = self.lines.recv() => l.unwrap_or_default(),
            _ = tokio::signal::ctrl_c() => String::new(),
        };
        matches!(answer.trim(), "y" | "yes")
    }

    async fn read_prompt(&mut self) -> Option<String> {
        self.sync_holding();
        let state = self.holding.state().unwrap_or(prompt_ui::State::Ready);
        if let Some(sc) = self
            .screen
            .as_mut()
            .filter(|_| self.interactive && !self.waiting)
        {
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
                prompt_ui::read(p, &hist, &state, &fields, sc, &mut recheck)
            }) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{} {e}", p.red("error:"));
                    None
                }
            };
            if let Some(l) = &line
                && !l.trim().is_empty()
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
                l = self.next_line() => return l.map(|s| s.trim_end_matches(['\n', '\r']).to_owned()),
                _ = tokio::signal::ctrl_c() => eprintln!("{}", self.p.dim("  ctrl-c never quits · /quit or ctrl-d to leave")),
                by = lost => {
                    if !self.sync_holding() {
                        self.holding = holding::Holding::CutOff { by };
                    }
                    let claimed = self.holding.claimed().unwrap_or_default();
                    eprintln!("\r\x1b[2K{}", self.p.red(&format!("  CUT OFF - {claimed} · {}", holding::WAY_BACK)));
                }
            }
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
        self.record(ev.clone());
        let p = self.p;
        match ev {
            EventKind::TextDelta { text } => {
                self.set_state(prompt_ui::State::Replying);
                print!("{text}");
                let _ = std::io::stdout().flush();
                self.text_open = !text.ends_with('\n');
            }
            EventKind::ToolCall {
                call_id,
                tool,
                summary,
                ..
            } => {
                self.end_text();
                if tool == thor_core::subagent::TOOL {
                    self.tasks.insert(call_id, summary.clone());
                }
                self.set_state(prompt_ui::State::Tool(tool.clone()));
                eprintln!("  {} {}", p.red(&format!("{tool:<5}")), one_line(&summary));
            }
            EventKind::ToolResult { ok, summary, .. } => {
                let s = format!("        {}", one_line(&summary));
                eprintln!("{}", if ok { p.dim(&s) } else { p.red(&s) });
                self.set_state(prompt_ui::State::Thinking);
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
                eprintln!(
                    "  {} {tool} {}  {}",
                    p.red_tag(" ASK "),
                    one_line(&summary),
                    p.dim(&why)
                );
                self.set_state(prompt_ui::State::Asking(tool.clone()));
            }
            EventKind::Error { message } => {
                self.end_text();
                eprintln!("{} {message}", p.red("error:"));
            }
            EventKind::Defense { level, reasons, provider, millis, input_tokens, .. } => {
                self.end_text();
                let head = format!("defense ● {level}");
                let head = match level.as_str() {
                    "SAFE" => p.green(&head),
                    "UNSAFE" => p.amber(&head),
                    _ => p.red(&head),
                };
                let how = if input_tokens > 0 { format!("{provider} · {input_tokens} tok · {millis} ms") } else { provider };
                eprintln!("        {head} {}", p.dim(&format!("{} · {how}", reasons.join("; "))));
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
                eprintln!(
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
                    eprintln!("{}", if ok { p.dim(&line) } else { p.red(&line) });
                }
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
