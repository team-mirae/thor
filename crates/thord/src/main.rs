//! thord: serves agent sessions over HTTP on a unix socket and a loopback
//! address. The API is described in `docs/api.md`.

mod sessions;

use axum::extract::{Path as UrlPath, Query, State as AxState};
use axum::http::StatusCode;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use futures::stream::{self, Stream, StreamExt};
use serde::Deserialize;
use serde_json::json;
use sessions::{Factory, Meta, Session, SessionHost, State, Store};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use thor_core::agent::Agent;
use thor_core::config::Config;
use thor_core::events::{Decision, EventKind};
use thor_core::mcp::{self, McpClients};
use thor_core::permissions::Rules;
use thor_core::selftest::Probe;

#[derive(Parser)]
#[command(name = "thord", version, about = "thor daemon: agent sessions over HTTP")]
struct Args {
    /// Config file. Default: $THOR_CONFIG, ~/.config/thor/thor.toml, /etc/thor/thord.toml (read-only).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Run the endpoint self-test, print the results and exit.
    #[arg(long)]
    selftest: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Serve sessions (the default when no command is given).
    Serve,
    /// Download a release of thor and thord from github.com/team-mirae/thor and
    /// install it over these binaries. A running thord keeps the old version
    /// until it is restarted.
    Update {
        /// A release tag (v0.2.0) or a commit sha a release was built from. Default: the latest release.
        version: Option<String>,
        /// Only say which release that is; install nothing.
        #[arg(long)]
        check: bool,
    },
}

struct App {
    cfg: Config,
    http: thor_core::reqwest::Client,
    rules: Rules,
    /// MCP servers started once at startup and shared by every session.
    mcp: Arc<McpClients>,
    store: Store,
    ready: AtomicBool,
    selftest: RwLock<(Vec<Probe>, Option<String>)>,
    unix: String,
    web: String,
    /// Flips to true on shutdown so open SSE streams end.
    shutdown: tokio::sync::watch::Sender<bool>,
}

type Shared = Arc<App>;

impl App {
    fn make_agent(&self, endpoint: &str, cwd: &Path) -> Option<Agent> {
        let ep = self.cfg.endpoint(endpoint).ok()?.clone();
        let mut agent = Agent::new(self.http.clone(), ep, cwd.to_path_buf(), self.rules.clone());
        agent.mcp = shared_mcp(&self.mcp);
        agent.compaction = self.cfg.compaction;
        Some(agent)
    }
}

fn shared_mcp(m: &Arc<McpClients>) -> Option<Arc<McpClients>> {
    (!m.is_empty()).then(|| m.clone())
}

/// Start `[mcp_servers]` from thor.toml and `~/.config/thor/mcp.json`.
/// Project `.mcp.json` files are not read: the daemon serves many working
/// directories and has no terminal to ask about trusting one.
async fn start_mcp(cfg: &Config, http: &thor_core::reqwest::Client) -> McpClients {
    let loaded = mcp::load(&cfg.mcp_servers, None, &mcp::Trust::default());
    for p in &loaded.problems {
        eprintln!("thord: mcp: {p}");
    }
    McpClients::start(loaded.entries, &mcp::StartOptions::new(http.clone(), None)).await
}

fn print_mcp(clients: &McpClients) {
    for s in clients.status() {
        match &s.error {
            None => eprintln!("  mcp       {} · {} tools", s.name, s.tools.len()),
            Some(e) => eprintln!("  mcp       {} · error: {e}", s.name),
        }
    }
    for w in &clients.warnings {
        eprintln!("thord: mcp: {w}");
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if let Some(Cmd::Update { version, check }) = &args.cmd {
        return update(version.as_deref(), *check).await;
    }
    let (cfg, cfg_path) = Config::load(args.config.as_deref())?;
    let sandbox = thor_core::sandbox::init(thor_core::sandbox::Sandbox::from_config(&cfg.sandbox)?);
    let http = thor_core::http_client();

    if args.selftest {
        let probes = thor_core::selftest::run(&http, &cfg).await;
        print_probes(&probes);
        let failed = probes.iter().any(|p| p.status != thor_core::selftest::Status::Ok);
        std::process::exit(if failed { 1 } else { 0 });
    }

    let rules = Rules::load_user()?;
    let socket = cfg.daemon.socket_path();
    let web_addr = cfg.daemon.web.clone();
    check_loopback(&web_addr)?;

    let mcp = Arc::new(start_mcp(&cfg, &http).await);
    // The session store shared with `thor` and `thor acp`.
    let files = thor_core::store::Store::open_default()?;
    let dir = files.dir().to_path_buf();
    // Builds agents for sessions found in the store, now and on re-scans.
    let factory: Factory = {
        let (cfg, http, rules, mcp) = (cfg.clone(), http.clone(), rules.clone(), mcp.clone());
        Box::new(move |name: &str, cwd: &Path| -> Option<Agent> {
            let ep = cfg.endpoint(name).ok()?.clone();
            let mut agent = Agent::new(http.clone(), ep, cwd.to_path_buf(), rules.clone());
            agent.mcp = shared_mcp(&mcp);
            agent.compaction = cfg.compaction;
            Some(agent)
        })
    };
    let (store, problems) = Store::open(files, factory);
    for p in problems {
        eprintln!("thord: {p}");
    }

    let app = Arc::new(App {
        http: http.clone(),
        rules: rules.clone(),
        mcp,
        store,
        ready: AtomicBool::new(false),
        selftest: RwLock::new((Vec::new(), None)),
        unix: socket.display().to_string(),
        web: format!("http://{web_addr}"),
        shutdown: tokio::sync::watch::Sender::new(false),
        cfg,
    });

    eprintln!("thord {} · config {}", env!("CARGO_PKG_VERSION"), cfg_path.display());
    eprintln!("  sessions  {}", dir.display());
    eprintln!("  auth      stub: every request is allowed");
    eprintln!("  sandbox   {}", sandbox.backend.name());
    print_mcp(&app.mcp);

    // Self-test in the background; /readyz turns 200 when it finishes.
    {
        let app = app.clone();
        tokio::spawn(async move {
            let probes = thor_core::selftest::run(&app.http, &app.cfg).await;
            print_probes(&probes);
            *app.selftest.write().unwrap() = (probes, Some(thor_core::now_rfc3339()));
            app.ready.store(true, Ordering::SeqCst);
        });
    }

    let router = router(app.clone());

    // Unix socket. A stale file from a previous run is removed; a live one is not.
    if socket.exists() {
        if tokio::net::UnixStream::connect(&socket).await.is_ok() {
            anyhow::bail!("another thord is listening on {}", socket.display());
        }
        std::fs::remove_file(&socket)?;
    }
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let unix = tokio::net::UnixListener::bind(&socket)?;
    set_mode_0600(&socket)?;
    let tcp = tokio::net::TcpListener::bind(&web_addr).await?;
    eprintln!("  listen    unix:{} and {}", socket.display(), app.web);

    {
        let app = app.clone();
        tokio::spawn(async move {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => {}
            }
            eprintln!("thord: shutting down");
            app.shutdown.send_replace(true);
        });
    }
    let shutdown = || {
        let mut rx = app.shutdown.subscribe();
        async move {
            let _ = rx.wait_for(|v| *v).await;
        }
    };
    let a = axum::serve(unix, router.clone()).with_graceful_shutdown(shutdown());
    let b = axum::serve(tcp, router).with_graceful_shutdown(shutdown());
    let r = tokio::try_join!(async { a.await }, async { b.await });
    let _ = std::fs::remove_file(&socket);
    for s in app.store.loaded() {
        if s.running_here() {
            let _ = s.stop().await;
        }
    }
    r?;
    Ok(())
}

fn print_probes(probes: &[Probe]) {
    for p in probes {
        let tag = match p.status {
            thor_core::selftest::Status::Ok => "ok  ",
            thor_core::selftest::Status::Warn => "WARN",
            thor_core::selftest::Status::Error => "ERR ",
        };
        eprintln!("  selftest  {tag} {:<16} {} ({} ms)", p.endpoint, p.detail, p.ms);
    }
}

/// The web address must be loopback: auth is a stub.
fn check_loopback(addr: &str) -> anyhow::Result<()> {
    let sa: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| anyhow::anyhow!("daemon.web `{addr}` must be ip:port ({e})"))?;
    if !sa.ip().is_loopback() {
        anyhow::bail!("daemon.web `{addr}` is not a loopback address; auth is a stub, so thord only listens on loopback");
    }
    Ok(())
}

fn set_mode_0600(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))
}

fn router(app: Shared) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/endpoints", get(endpoints))
        .route("/permissions", get(permissions))
        .route("/mcp", get(mcp_servers))
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/{id}", get(get_session))
        .route("/sessions/{id}/messages", post(post_message))
        .route("/sessions/{id}/endpoint", post(set_endpoint))
        .route("/sessions/{id}/permissions/{request_id}", post(decide))
        .route("/sessions/{id}/stop", post(stop))
        .route("/sessions/{id}/compact", post(compact))
        .route("/sessions/{id}/events", get(events))
        .fallback(|| async { err(StatusCode::NOT_FOUND, "not found") });
    let base = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .nest("/api", api);

    let root = app
        .cfg
        .daemon
        .web_root
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("web/dist"));
    let base = base.with_state(app);
    if root.join("index.html").is_file() {
        // Client-side routes (/sessions/x, /settings) get index.html.
        let serve = tower_http::services::ServeDir::new(&root)
            .fallback(tower_http::services::ServeFile::new(root.join("index.html")));
        base.fallback_service(serve)
    } else {
        base.route(
            "/",
            get(move || async move {
                format!("thord is running. The web UI is not built (no {}/index.html).\n", root.display())
            }),
        )
    }
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({ "error": msg.into() }))).into_response()
}

fn find(app: &App, id: &str) -> Result<Arc<Session>, Response> {
    app.store.get(id).ok_or_else(|| err(StatusCode::NOT_FOUND, format!("no session `{id}`")))
}

async fn readyz(AxState(app): AxState<Shared>) -> Response {
    if app.ready.load(Ordering::SeqCst) {
        "ready".into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "self-test running").into_response()
    }
}

async fn status(AxState(app): AxState<Shared>) -> Json<serde_json::Value> {
    let (probes, at) = app.selftest.read().unwrap().clone();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "listen": { "unix": app.unix, "web": app.web },
        "auth": "stub",
        "sandbox": thor_core::sandbox::active().backend.name(),
        "selftest": probes,
        "selftest_at": at,
    }))
}

async fn endpoints(AxState(app): AxState<Shared>) -> Json<serde_json::Value> {
    let default = app.cfg.pick(None).ok().map(|e| e.name.clone());
    let list: Vec<_> = app
        .cfg
        .endpoints
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "protocol": e.protocol,
                "base_url": e.base_url,
                "model": e.model(),
                "default": Some(&e.name) == default.as_ref(),
            })
        })
        .collect();
    Json(json!(list))
}

async fn permissions(AxState(app): AxState<Shared>) -> Json<serde_json::Value> {
    Json(json!({ "source": app.rules.source, "rules": app.rules.rules() }))
}

async fn mcp_servers(AxState(app): AxState<Shared>) -> Json<Vec<mcp::ServerStatus>> {
    Json(app.mcp.status())
}

async fn list_sessions(AxState(app): AxState<Shared>) -> Json<Vec<Meta>> {
    Json(app.store.list())
}

#[derive(Deserialize)]
struct CreateBody {
    endpoint: Option<String>,
    cwd: Option<String>,
}

async fn create_session(AxState(app): AxState<Shared>, body: Option<Json<CreateBody>>) -> Response {
    let body = body.map(|b| b.0).unwrap_or(CreateBody { endpoint: None, cwd: None });
    let ep = match app.cfg.pick(body.endpoint.as_deref()) {
        Ok(ep) => ep.name.clone(),
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let cwd = match body.cwd {
        Some(c) => PathBuf::from(c),
        None => thor_core::home_dir().unwrap_or_else(|| PathBuf::from("/")),
    };
    if !cwd.is_absolute() || !cwd.is_dir() {
        return err(StatusCode::BAD_REQUEST, format!("cwd `{}` is not an absolute path to a directory", cwd.display()));
    }
    let Some(agent) = app.make_agent(&ep, &cwd) else {
        return err(StatusCode::BAD_REQUEST, format!("unknown endpoint `{ep}`"));
    };
    let s = app.store.create(&cwd, agent).await;
    (StatusCode::CREATED, Json(s.snapshot())).into_response()
}

async fn get_session(AxState(app): AxState<Shared>, UrlPath(id): UrlPath<String>) -> Response {
    match find(&app, &id) {
        Ok(s) => Json(json!({ "session": s.snapshot(), "events": s.events_after(0) })).into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct MessageBody {
    text: String,
}

async fn post_message(
    AxState(app): AxState<Shared>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<MessageBody>,
) -> Response {
    let s = match find(&app, &id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if body.text.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "text is empty");
    }
    let lock = match s.try_start() {
        Ok(l) => l,
        Err(m) => return err(StatusCode::CONFLICT, m),
    };
    // Continue from whatever another interface last saved.
    app.store.reload(&s);
    let s2 = s.clone();
    let task = tokio::spawn(async move {
        let _lock = lock;
        let mut agent = s2.agent.lock().await;
        let mut host = SessionHost(s2.clone());
        let result = agent.run(&body.text, &mut host).await;
        drop(agent);
        match result {
            Ok(reason) => {
                s2.emit(EventKind::TurnDone { stop_reason: reason });
                s2.set_state(State::Idle);
            }
            // The agent has already emitted the error event.
            Err(_) => s2.set_state(State::Error),
        }
        s2.save().await;
        s2.done();
    });
    s.set_task(task.abort_handle());
    StatusCode::ACCEPTED.into_response()
}

#[derive(Deserialize)]
struct EndpointBody {
    endpoint: String,
}

async fn set_endpoint(
    AxState(app): AxState<Shared>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<EndpointBody>,
) -> Response {
    let s = match find(&app, &id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let ep = match app.cfg.endpoint(&body.endpoint) {
        Ok(ep) => ep.clone(),
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    if let Some(e) = s.held_elsewhere() {
        return err(StatusCode::CONFLICT, e.to_string());
    }
    if s.running_here() {
        return err(StatusCode::CONFLICT, "stop the running turn before switching endpoints");
    }
    let changed = {
        let mut agent = s.agent.lock().await;
        let changed = agent.endpoint.name != ep.name;
        agent.endpoint = ep;
        changed
    };
    if changed {
        s.emit(EventKind::EndpointChanged { endpoint: body.endpoint });
        s.save().await;
    }
    Json(s.snapshot()).into_response()
}

#[derive(Deserialize)]
struct DecisionBody {
    decision: Decision,
}

async fn decide(
    AxState(app): AxState<Shared>,
    UrlPath((id, request_id)): UrlPath<(String, String)>,
    Json(body): Json<DecisionBody>,
) -> Response {
    let s = match find(&app, &id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if s.decide(&request_id, body.decision) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        err(StatusCode::NOT_FOUND, format!("no open permission request `{request_id}`"))
    }
}

/// Compact the session's history now. Runs like a turn: `202`, then a
/// `compacted` event and the session back to `idle` (or `error`).
async fn compact(AxState(app): AxState<Shared>, UrlPath(id): UrlPath<String>) -> Response {
    let s = match find(&app, &id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let lock = match s.try_start() {
        Ok(l) => l,
        Err(m) => return err(StatusCode::CONFLICT, m),
    };
    app.store.reload(&s);
    let too_short = {
        let agent = s.agent.lock().await;
        thor_core::compact::split_point(&agent.history, thor_core::compact::KEEP_EXCHANGES).is_none()
    };
    if too_short {
        s.set_state(State::Idle);
        s.done();
        drop(lock);
        return err(StatusCode::BAD_REQUEST, "the conversation is too short to compact");
    }
    let s2 = s.clone();
    let task = tokio::spawn(async move {
        let _lock = lock;
        let mut agent = s2.agent.lock().await;
        let mut host = SessionHost(s2.clone());
        let result = agent.compact(&mut host).await;
        drop(agent);
        match result {
            Ok(_) => s2.set_state(State::Idle),
            Err(message) => {
                s2.emit(EventKind::Error { message });
                s2.set_state(State::Error);
            }
        }
        s2.save().await;
        s2.done();
    });
    s.set_task(task.abort_handle());
    StatusCode::ACCEPTED.into_response()
}

async fn stop(AxState(app): AxState<Shared>, UrlPath(id): UrlPath<String>) -> Response {
    match find(&app, &id) {
        Ok(s) => match s.stop().await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(m) => err(StatusCode::CONFLICT, m),
        },
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct After {
    #[serde(default)]
    after: u64,
}

async fn events(
    AxState(app): AxState<Shared>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<After>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, Response> {
    let s = find(&app, &id)?;
    // Subscribe before replaying so nothing falls between the two.
    let rx = s.subscribe();
    let backlog = s.events_after(q.after);
    let last = backlog.last().map(|e| e.seq).unwrap_or(q.after);
    let stop = app.shutdown.subscribe();
    // A turn running in another interface (thor in a terminal, an editor)
    // writes only to the store: poll its event log so it shows up live.
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let tail = (app.clone(), s.clone(), tick);
    let live = stream::unfold((rx, last, stop, tail), |(mut rx, last, mut stop, mut tail)| async move {
        loop {
            let got = tokio::select! {
                r = rx.recv() => r,
                _ = stop.wait_for(|v| *v) => return None,
                _ = tail.2.tick() => {
                    tail.0.store.refresh(&tail.1);
                    continue;
                }
            };
            match got {
                Ok(ev) if ev.seq <= last => continue,
                Ok(ev) => {
                    let seq = ev.seq;
                    return Some((ev, (rx, seq, stop, tail)));
                }
                // A slow client fell behind the buffer: end the stream so it
                // reconnects with ?after= and replays from disk-backed memory.
                Err(_) => return None,
            }
        }
    });
    let all = stream::iter(backlog).chain(live).map(|ev| {
        let data = serde_json::to_string(&ev).unwrap_or_default();
        Ok(SseEvent::default().id(ev.seq.to_string()).data(data))
    });
    Ok(Sse::new(all).keep_alive(KeepAlive::default()))
}

async fn update(version: Option<&str>, check: bool) -> anyhow::Result<()> {
    use thor_core::update;
    let http = thor_core::http_client();
    let now = update::current_tag();
    if check {
        let rel = update::check(&http, version).await?;
        eprintln!("thord: {} is {} · running {now}", version.unwrap_or("the latest release"), rel.tag_name);
        return Ok(());
    }
    let o = update::update(&http, version).await?;
    if o.up_to_date {
        eprintln!("thord: already up to date ({now})");
    } else {
        for path in &o.installed {
            eprintln!("thord: installed {} at {} (old one kept as .previous)", o.tag, path.display());
        }
        eprintln!("thord: restart thord to run {} · a running daemon stays on {now}", o.tag);
    }
    Ok(())
}
