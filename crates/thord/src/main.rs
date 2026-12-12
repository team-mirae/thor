//! thord: serves agent sessions over HTTP on a unix socket and a loopback
//! address. The API is described in `docs/api.md`.

mod sessions;
mod settings;

use axum::extract::{Path as UrlPath, Query, State as AxState};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use clap::Parser;
use futures::stream::{self, Stream, StreamExt};
use serde::Deserialize;
use serde_json::json;
use sessions::{Factory, Refused, Session, SessionHost, State, Store};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use thor_core::tool::courier::inbound::Listeners;
use thor_core::tool::secret::{Kept, SecretError, Vault};
use thor_core::agent::Agent;
use thor_core::config::Config;
use thor_core::events::{Decision, EventKind};
use thor_core::lease::Holder;
use thor_core::mcp::{self, McpClients};
use thor_core::permissions::Rules;
use thor_core::selftest::Probe;
use thor_core::store::Interface;

#[derive(Parser)]
#[command(
    name = "thord",
    version,
    about = "thor daemon: agent sessions over HTTP"
)]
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
    /// The config, re-read after the web UI saves defaults: new sessions use
    /// them, running ones keep theirs.
    cfg: Arc<RwLock<Config>>,
    /// Where the config was read from, and where defaults are saved.
    cfg_path: PathBuf,
    http: thor_core::reqwest::Client,
    rules: Rules,
    /// MCP servers started once at startup and shared by every session.
    mcp: Arc<McpClients>,
    store: Store,
    /// Session secrets, kept beside the sessions.
    secrets: Vault,
    /// Courier's open ports. They belong to sessions, not to whoever holds
    /// them, so they keep listening when another device claims one.
    listeners: Listeners,
    ready: AtomicBool,
    selftest: RwLock<(Vec<Probe>, Option<String>)>,
    unix: String,
    web: String,
    /// Flips to true on shutdown so open SSE streams end.
    shutdown: tokio::sync::watch::Sender<bool>,
}

type Shared = Arc<App>;

impl App {
    fn cfg(&self) -> std::sync::RwLockReadGuard<'_, Config> {
        self.cfg.read().unwrap_or_else(|e| e.into_inner())
    }

    fn make_agent(&self, endpoint: &str, cwd: &Path) -> Option<Agent> {
        let cfg = self.cfg();
        let ep = cfg.endpoint(endpoint).ok()?.clone();
        let mut agent = Agent::new(self.http.clone(), ep, cwd.to_path_buf(), self.rules.clone());
        agent.mcp = shared_mcp(&self.mcp);
        agent.compaction = cfg.compaction;
        agent.secrets = self.secrets.clone();
        agent.courier = cfg.courier.clone();
        agent.listeners = Some(self.listeners.clone());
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
    for w in &clients.warnings() {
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
        let failed = probes
            .iter()
            .any(|p| p.status != thor_core::selftest::Status::Ok);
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
    let secrets = Vault::open(&dir);
    secrets.sweep();
    let listeners = Listeners::new();
    // Builds agents for sessions found in the store, now and on re-scans.
    let web_root = cfg.daemon.web_root.clone();
    let cfg = Arc::new(RwLock::new(cfg));
    let factory: Factory = {
        let (cfg, http, rules, mcp, secrets, listeners) =
            (cfg.clone(), http.clone(), rules.clone(), mcp.clone(), secrets.clone(), listeners.clone());
        Box::new(move |name: &str, cwd: &Path| -> Option<Agent> {
            let cfg = cfg.read().unwrap_or_else(|e| e.into_inner());
            let ep = cfg.endpoint(name).ok()?.clone();
            let mut agent = Agent::new(http.clone(), ep, cwd.to_path_buf(), rules.clone());
            agent.mcp = shared_mcp(&mcp);
            agent.compaction = cfg.compaction;
            agent.secrets = secrets.clone();
            agent.courier = cfg.courier.clone();
            agent.listeners = Some(listeners.clone());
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
        secrets,
        listeners,
        ready: AtomicBool::new(false),
        selftest: RwLock::new((Vec::new(), None)),
        unix: socket.display().to_string(),
        web: format!("http://{web_addr}"),
        shutdown: tokio::sync::watch::Sender::new(false),
        cfg,
        cfg_path: cfg_path.clone(),
    });

    eprintln!(
        "thord {} · config {}",
        env!("CARGO_PKG_VERSION"),
        cfg_path.display()
    );
    eprintln!("  sessions  {}", dir.display());
    eprintln!("  auth      stub: every request is allowed");
    eprintln!("  sandbox   {}", sandbox.backend.name());
    print_mcp(&app.mcp);

    // Self-test in the background; /readyz turns 200 when it finishes.
    {
        let app = app.clone();
        tokio::spawn(async move {
            let cfg = app.cfg().clone();
            let probes = thor_core::selftest::run(&app.http, &cfg).await;
            print_probes(&probes);
            *app.selftest.write().unwrap() = (probes, Some(thor_core::now_rfc3339()));
            app.ready.store(true, Ordering::SeqCst);
        });
    }

    // Sessions whose tabs went quiet are given up, for other devices.
    {
        let app = app.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(thor_core::lease::HEARTBEAT_EVERY);
            loop {
                tick.tick().await;
                app.store.release_idle();
            }
        });
    }

    let router = router(app.clone(), web_root);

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
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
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
            s.stop().await;
        }
    }
    app.store.release_all();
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
        eprintln!(
            "  selftest  {tag} {:<16} {} ({} ms)",
            p.endpoint, p.detail, p.ms
        );
    }
}

/// The web address must be loopback: auth is a stub.
fn check_loopback(addr: &str) -> anyhow::Result<()> {
    let sa: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| anyhow::anyhow!("daemon.web `{addr}` must be ip:port ({e})"))?;
    if !sa.ip().is_loopback() {
        anyhow::bail!(
            "daemon.web `{addr}` is not a loopback address; auth is a stub, so thord only listens on loopback"
        );
    }
    Ok(())
}

fn set_mode_0600(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))
}

fn router(app: Shared, web_root: Option<String>) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/endpoints", get(endpoints))
        .route("/endpoints/{name}", put(settings::put_endpoint))
        .route("/endpoints/{name}/models", get(settings::endpoint_models))
        .route(
            "/settings",
            get(settings::get_settings).put(settings::put_settings),
        )
        .route("/permissions", get(permissions))
        .route("/mcp", get(mcp_servers))
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/{id}", get(get_session))
        .route("/sessions/{id}/claim", post(claim))
        .route("/sessions/{id}/messages", post(post_message))
        .route("/sessions/{id}/endpoint", post(set_endpoint))
        .route("/sessions/{id}/permissions/{request_id}", post(decide))
        .route("/sessions/{id}/questions/{request_id}", post(answer))
        .route("/sessions/{id}/secrets", get(list_secrets))
        .route("/sessions/{id}/courier", get(courier_status))
        .route("/sessions/{id}/secrets/{name}", get(show_secret).put(put_secret).delete(delete_secret))
        .route("/sessions/{id}/stop", post(stop))
        .route("/sessions/{id}/compact", post(compact))
        .route("/sessions/{id}/events", get(events))
        .fallback(|| async { err(StatusCode::NOT_FOUND, "not found") });
    let base = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .nest("/api", api);

    let root = web_root
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("web/dist"));
    let base = base.with_state(app);
    if root.join("index.html").is_file() {
        // Client-side routes (/sessions/x, /settings) get index.html.
        let serve = tower_http::services::ServeDir::new(&root).fallback(
            tower_http::services::ServeFile::new(root.join("index.html")),
        );
        base.fallback_service(serve)
    } else {
        base.route(
            "/",
            get(move || async move {
                format!(
                    "thord is running. The web UI is not built (no {}/index.html).\n",
                    root.display()
                )
            }),
        )
    }
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({ "error": msg.into() }))).into_response()
}

fn find(app: &App, id: &str) -> Result<Arc<Session>, Response> {
    app.store
        .get(id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, format!("no session `{id}`")))
}

/// The client id a request comes from: the `X-Thor-Client` header (one per
/// browser tab), or `?client=` for an event stream. Callers without one
/// (curl) share the id `http`.
fn client_id(headers: &HeaderMap) -> String {
    headers
        .get("x-thor-client")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 128)
        .unwrap_or("http")
        .to_owned()
}

/// The browser named by a User-Agent, for holder labels.
fn browser(user_agent: &str) -> Option<&'static str> {
    let ua = user_agent;
    if ua.contains("Edg/") {
        Some("Edge")
    } else if ua.contains("Firefox/") {
        Some("Firefox")
    } else if ua.contains("Chrome/") || ua.contains("Chromium/") {
        Some("Chrome")
    } else if ua.contains("Safari/") {
        Some("Safari")
    } else if ua.starts_with("curl/") {
        Some("curl")
    } else {
        None
    }
}

/// The holder record for the client making a request.
fn requester(headers: &HeaderMap) -> Holder {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let label = match browser(ua) {
        Some(b) => format!("web ({b})"),
        None => "web".to_owned(),
    };
    Holder::new(client_id(headers), Interface::Web, label)
}

/// A holder as sent to a client: the lock record plus `you` (the holder is
/// this client) and a ready human `description`.
fn holder_view(h: &Holder, client: &str) -> serde_json::Value {
    let mut v = serde_json::to_value(h).unwrap_or_default();
    v["you"] = json!(h.client == client);
    v["description"] = json!(h.describe());
    v
}

fn holder_json(h: Option<&Holder>, client: &str) -> serde_json::Value {
    h.map_or(serde_json::Value::Null, |h| holder_view(h, client))
}

/// A session's metadata with its holder.
fn session_view(s: &Session, client: &str) -> serde_json::Value {
    let mut v = serde_json::to_value(s.snapshot()).unwrap_or_default();
    v["holder"] = holder_json(s.holder().as_ref(), client);
    v
}

/// A refused mutating request: `409 {error, holder}` when another client
/// holds the session.
fn refused(e: Refused, client: &str) -> Response {
    match &e {
        Refused::Held(h) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": e.to_string(), "holder": holder_view(h, client) })),
        )
            .into_response(),
        Refused::Other(m) => err(StatusCode::INTERNAL_SERVER_ERROR, m.clone()),
    }
}

/// Find a session for a mutating request and make sure the caller holds it
/// (taking it if it is free).
fn held(app: &App, id: &str, headers: &HeaderMap) -> Result<Arc<Session>, Response> {
    let s = find(app, id)?;
    let me = requester(headers);
    let client = me.client.clone();
    s.take(me).map_err(|e| refused(e, &client))?;
    Ok(s)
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
    let cfg = app.cfg();
    let default = cfg.pick(None).ok().map(|e| e.name.clone());
    let list: Vec<_> = cfg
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

async fn list_sessions(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
) -> Json<Vec<serde_json::Value>> {
    let client = client_id(&headers);
    let list = app
        .store
        .list()
        .into_iter()
        .map(|meta| {
            let holder = app.store.files.holder(&meta.id);
            let mut v = serde_json::to_value(meta).unwrap_or_default();
            v["holder"] = holder_json(holder.as_ref(), &client);
            v
        })
        .collect();
    Json(list)
}

#[derive(Deserialize)]
struct CreateBody {
    endpoint: Option<String>,
    cwd: Option<String>,
}

async fn create_session(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    body: Option<Json<CreateBody>>,
) -> Response {
    let body = body.map(|b| b.0).unwrap_or(CreateBody {
        endpoint: None,
        cwd: None,
    });
    let ep = match app.cfg().pick(body.endpoint.as_deref()) {
        Ok(ep) => ep.name.clone(),
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let cwd = match body.cwd {
        Some(c) => PathBuf::from(c),
        None => thor_core::home_dir().unwrap_or_else(|| PathBuf::from("/")),
    };
    if !cwd.is_absolute() || !cwd.is_dir() {
        return err(
            StatusCode::BAD_REQUEST,
            format!(
                "cwd `{}` is not an absolute path to a directory",
                cwd.display()
            ),
        );
    }
    let Some(agent) = app.make_agent(&ep, &cwd) else {
        return err(StatusCode::BAD_REQUEST, format!("unknown endpoint `{ep}`"));
    };
    let me = requester(&headers);
    let client = me.client.clone();
    match app.store.create(&cwd, agent, me).await {
        Ok(s) => (StatusCode::CREATED, Json(session_view(&s, &client))).into_response(),
        Err(e) => refused(e, &client),
    }
}

/// A session, its events and its holder. Viewing does not take the session.
async fn get_session(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let client = client_id(&headers);
    match find(&app, &id) {
        Ok(s) => {
            s.touch(&client);
            let session = session_view(&s, &client);
            let holder = session["holder"].clone();
            Json(json!({ "session": session, "events": s.events_after(0), "holder": holder }))
                .into_response()
        }
        Err(r) => r,
    }
}

/// Take the session from whoever holds it. The old holder (another tab, a
/// terminal, an editor) is cut off: its running turn stops and it writes
/// nothing more.
async fn claim(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let s = match find(&app, &id) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let me = requester(&headers);
    let client = me.client.clone();
    match s.claim(me).await {
        Ok(before) => {
            // Pick up the stopped turn the claim recorded for the old holder.
            app.store.reload(&s);
            let holder = s.holder();
            Json(json!({
                "holder": holder_json(holder.as_ref(), &client),
                "before": holder_json(before.as_ref(), &client),
            }))
            .into_response()
        }
        Err(e) => refused(e, &client),
    }
}

#[derive(Deserialize)]
struct MessageBody {
    text: String,
}

async fn post_message(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<MessageBody>,
) -> Response {
    if body.text.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "text is empty");
    }
    let s = match held(&app, &id, &headers) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(m) = s.try_start() {
        return err(StatusCode::CONFLICT, m);
    }
    // Continue from whatever another interface last saved.
    app.store.reload(&s);
    let s2 = s.clone();
    let task = tokio::spawn(async move {
        let mut agent = s2.agent.lock().await;
        let mut host = SessionHost(s2.clone());
        let result = agent.run(&body.text, &mut host).await;
        drop(agent);
        match result {
            Ok(reason) => {
                s2.emit(EventKind::TurnDone {
                    stop_reason: reason,
                });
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
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<EndpointBody>,
) -> Response {
    let ep = match app.cfg().endpoint(&body.endpoint) {
        Ok(ep) => ep.clone(),
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let s = match held(&app, &id, &headers) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if s.running_here() {
        return err(
            StatusCode::CONFLICT,
            "stop the running turn before switching endpoints",
        );
    }
    let changed = {
        let mut agent = s.agent.lock().await;
        let changed = agent.endpoint.name != ep.name;
        agent.endpoint = ep;
        changed
    };
    if changed {
        s.emit(EventKind::EndpointChanged {
            endpoint: body.endpoint,
        });
        s.save().await;
    }
    Json(session_view(&s, &client_id(&headers))).into_response()
}

#[derive(Deserialize)]
struct DecisionBody {
    decision: Decision,
}

async fn decide(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath((id, request_id)): UrlPath<(String, String)>,
    Json(body): Json<DecisionBody>,
) -> Response {
    let s = match held(&app, &id, &headers) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if s.decide(&request_id, body.decision) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        err(
            StatusCode::NOT_FOUND,
            format!("no open permission request `{request_id}`"),
        )
    }
}

#[derive(Deserialize)]
struct AnswerBody {
    action: thor_core::events::ElicitAction,
    /// The fields of an accepted form.
    #[serde(default)]
    content: Option<serde_json::Value>,
}

/// Answer a question a tool put to the user (an `elicitation` event).
async fn answer(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath((id, request_id)): UrlPath<(String, String)>,
    Json(body): Json<AnswerBody>,
) -> Response {
    use thor_core::events::ElicitAction;
    let s = match held(&app, &id, &headers) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if body.content.as_ref().is_some_and(|c| !c.is_object()) {
        return err(StatusCode::BAD_REQUEST, "`content` must be an object of field values".to_owned());
    }
    // Fields go along only with an accepted answer.
    let content = if body.action == ElicitAction::Accept { body.content } else { None };
    if s.answer(&request_id, thor_core::agent::Elicited { action: body.action, content }) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        err(StatusCode::NOT_FOUND, format!("no open question `{request_id}`"))
    }
}

/// The ports courier listens on for the session, and what waits there.
async fn courier_status(AxState(app): AxState<Shared>, UrlPath(id): UrlPath<String>) -> Response {
    if let Err(r) = find(&app, &id) {
        return r;
    }
    Json(json!({ "reading": app.listeners.reading(&id), "listeners": app.listeners.status(&id) })).into_response()
}

/// The session's secrets: names, lengths and uses, never values.
async fn list_secrets(AxState(app): AxState<Shared>, UrlPath(id): UrlPath<String>) -> Response {
    if let Err(r) = find(&app, &id) {
        return r;
    }
    let kept = match app.secrets.kept() {
        Kept::Keychain => "keychain",
        Kept::Memory => "memory",
    };
    Json(json!({ "kept": kept, "secrets": app.secrets.list(&id) })).into_response()
}

/// A secret's value, for the screen of the session's holder only.
async fn show_secret(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath((id, name)): UrlPath<(String, String)>,
) -> Response {
    if let Err(r) = held(&app, &id, &headers) {
        return r;
    }
    match app.secrets.reveal(&id, &name) {
        Some(value) => {
            let mut r = Json(json!({ "name": name, "value": value })).into_response();
            r.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
            r
        }
        None => err(StatusCode::NOT_FOUND, format!("no secret `{name}` in this session")),
    }
}

#[derive(Deserialize)]
struct SecretBody {
    value: String,
}

/// Set a secret the user typed (the way to hand the agent a real key).
async fn put_secret(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath((id, name)): UrlPath<(String, String)>,
    Json(body): Json<SecretBody>,
) -> Response {
    if let Err(r) = held(&app, &id, &headers) {
        return r;
    }
    match app.secrets.set(&id, &name, &body.value, thor_core::tool::secret::Origin::User, true) {
        Ok(info) => Json(info).into_response(),
        Err(e @ (SecretError::BadName(_) | SecretError::Empty | SecretError::TooLong)) => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_secret(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath((id, name)): UrlPath<(String, String)>,
) -> Response {
    if let Err(r) = held(&app, &id, &headers) {
        return r;
    }
    match app.secrets.delete(&id, &name) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("no secret `{name}` in this session")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Compact the session's history now. Runs like a turn: `202`, then a
/// `compacted` event and the session back to `idle` (or `error`).
async fn compact(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let s = match held(&app, &id, &headers) {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(m) = s.try_start() {
        return err(StatusCode::CONFLICT, m);
    }
    app.store.reload(&s);
    let too_short = {
        let agent = s.agent.lock().await;
        thor_core::compact::split_point(&agent.history, thor_core::compact::KEEP_EXCHANGES)
            .is_none()
    };
    if too_short {
        s.set_state(State::Idle);
        s.done();
        return err(
            StatusCode::BAD_REQUEST,
            "the conversation is too short to compact",
        );
    }
    let s2 = s.clone();
    let task = tokio::spawn(async move {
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

async fn stop(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match held(&app, &id, &headers) {
        Ok(s) => {
            s.stop().await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct After {
    #[serde(default)]
    after: u64,
    /// The tab's client id (EventSource cannot send headers).
    client: Option<String>,
}

/// What an event stream sends: the session's events, and `holder_changed`
/// (no `seq`, no SSE id) whenever another client takes the session.
enum Out {
    Event(thor_core::events::Event),
    Holder(Option<Holder>),
}

async fn events(
    AxState(app): AxState<Shared>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<After>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, Response> {
    let s = find(&app, &id)?;
    let client = q
        .client
        .clone()
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| client_id(&headers));
    // Subscribe before replaying so nothing falls between the two.
    let rx = s.subscribe();
    let backlog = s.events_after(q.after);
    let last = backlog.last().map(|e| e.seq).unwrap_or(q.after);
    let stop = app.shutdown.subscribe();
    // A turn running in another interface (thor in a terminal, an editor)
    // writes only to the store: poll its event log so it shows up live, and
    // its lock file so a claim shows up as `holder_changed`.
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The stream starts by saying who holds the session.
    let holder = s.holder();
    let seen = holder.as_ref().map(|h| h.client.clone());
    let tail = (app.clone(), s.clone(), tick, seen, client.clone());
    let live = stream::unfold(
        (rx, last, stop, tail),
        |(mut rx, last, mut stop, mut tail)| async move {
            loop {
                let got = tokio::select! {
                    r = rx.recv() => Some(r),
                    _ = stop.wait_for(|v| *v) => return None,
                    _ = tail.2.tick() => None,
                };
                let Some(got) = got else {
                    let (app, s) = (&tail.0, &tail.1);
                    // An open stream keeps the tab's hold alive.
                    s.touch(&tail.4);
                    app.store.refresh(s);
                    let now = s.holder();
                    let client = now.as_ref().map(|h| h.client.clone());
                    if client != tail.3 {
                        tail.3 = client;
                        return Some((Out::Holder(now), (rx, last, stop, tail)));
                    }
                    continue;
                };
                match got {
                    Ok(ev) if ev.seq <= last => continue,
                    Ok(ev) => {
                        let seq = ev.seq;
                        return Some((Out::Event(ev), (rx, seq, stop, tail)));
                    }
                    // A slow client fell behind the buffer: end the stream so it
                    // reconnects with ?after= and replays from disk-backed memory.
                    Err(_) => return None,
                }
            }
        },
    );
    let first = stream::iter([Out::Holder(holder)]);
    let all = first.chain(stream::iter(backlog.into_iter().map(Out::Event))).chain(live).map(move |out| {
        Ok(match out {
            Out::Event(ev) => {
                let data = serde_json::to_string(&ev).unwrap_or_default();
                SseEvent::default().id(ev.seq.to_string()).data(data)
            }
            Out::Holder(h) => {
                let data = json!({ "type": "holder_changed", "holder": holder_json(h.as_ref(), &client) });
                SseEvent::default().data(data.to_string())
            }
        })
    });
    Ok(Sse::new(all).keep_alive(KeepAlive::default()))
}

async fn update(version: Option<&str>, check: bool) -> anyhow::Result<()> {
    use thor_core::update;
    let http = thor_core::http_client();
    let now = update::current_tag();
    if check {
        let rel = update::check(&http, version).await?;
        eprintln!(
            "thord: {} is {} · running {now}",
            version.unwrap_or("the latest release"),
            rel.tag_name
        );
        return Ok(());
    }
    let o = update::update(&http, version).await?;
    if o.up_to_date {
        eprintln!("thord: already up to date ({now})");
    } else {
        for path in &o.installed {
            eprintln!(
                "thord: installed {} at {} (old one kept as .previous)",
                o.tag,
                path.display()
            );
        }
        eprintln!(
            "thord: restart thord to run {} · a running daemon stays on {now}",
            o.tag
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use thor_core::reqwest;

    struct Server {
        base: String,
        app: Shared,
        dir: PathBuf,
        http: reqwest::Client,
    }

    impl Server {
        /// thord on a loopback port, with a temp store and config. The one
        /// endpoint points at `model_url`.
        async fn start(tag: &str, model_url: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "thord-api-{tag}-{}-{:?}",
                std::process::id(),
                std::time::Instant::now()
            ));
            std::fs::create_dir_all(dir.join("sessions")).unwrap();
            let cfg_path = dir.join("thor.toml");
            std::fs::write(
                &cfg_path,
                format!("[[endpoint]]\nname = \"ep\"\nbase_url = \"{model_url}\"\nprotocol = \"openai\"\nmodel = \"m\"\nkey_required = false\n"),
            )
            .unwrap();
            let (cfg, _) = Config::load(Some(&cfg_path)).unwrap();
            let http = thor_core::http_client();
            let rules = Rules::new(thor_core::permissions::default_rules(), None).unwrap();
            let files = thor_core::store::Store::open(dir.join("sessions")).unwrap();
            let cfg = Arc::new(RwLock::new(cfg));
            let secrets = Vault::with_key(dir.join("sessions"), [7; 32]);
            let listeners = Listeners::new();
            let factory: Factory = {
                let (cfg, http, rules, secrets, listeners2) = (cfg.clone(), http.clone(), rules.clone(), secrets.clone(), listeners.clone());
                Box::new(move |name: &str, cwd: &Path| {
                    let ep = cfg.read().unwrap().endpoint(name).ok()?.clone();
                    let mut agent = Agent::new(http.clone(), ep, cwd.to_path_buf(), rules.clone());
                    agent.secrets = secrets.clone();
                    agent.listeners = Some(listeners2.clone());
                    Some(agent)
                })
            };
            let (store, _) = Store::open(files, factory);
            let app = Arc::new(App {
                cfg,
                cfg_path,
                http: http.clone(),
                rules,
                mcp: Arc::new(McpClients::default()),
                store,
                secrets,
                listeners,
                ready: AtomicBool::new(true),
                selftest: RwLock::new((Vec::new(), None)),
                unix: String::new(),
                web: String::new(),
                shutdown: tokio::sync::watch::Sender::new(false),
            });
            let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", tcp.local_addr().unwrap());
            let r = router(app.clone(), Some(dir.join("no-web").display().to_string()));
            tokio::spawn(async move { axum::serve(tcp, r).await });
            Self {
                base,
                app,
                dir,
                http,
            }
        }

        async fn call(
            &self,
            client: &str,
            method: &str,
            path: &str,
            body: Option<serde_json::Value>,
        ) -> (u16, serde_json::Value) {
            let url = format!("{}{path}", self.base);
            let mut req = self
                .http
                .request(method.parse().unwrap(), url)
                .header("X-Thor-Client", client);
            if let Some(b) = body {
                req = req.json(&b);
            }
            let res = req.send().await.unwrap();
            let status = res.status().as_u16();
            let text = res.text().await.unwrap();
            (
                status,
                serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
            )
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.app.store.release_all();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Reads `data:` lines from an SSE response.
    struct Sse(reqwest::Response, String);

    impl Sse {
        async fn next_matching(
            &mut self,
            pred: impl Fn(&serde_json::Value) -> bool,
        ) -> serde_json::Value {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                while let Some(i) = self.1.find('\n') {
                    let line: String = self.1.drain(..=i).collect();
                    if let Some(data) = line.trim_end().strip_prefix("data: ")
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(data)
                        && pred(&v)
                    {
                        return v;
                    }
                }
                let chunk = tokio::time::timeout_at(deadline, self.0.chunk())
                    .await
                    .expect("timed out waiting for the stream");
                self.1.push_str(&String::from_utf8_lossy(
                    &chunk.unwrap().expect("stream ended"),
                ));
            }
        }
    }

    fn holder_changed(client: &'static str) -> impl Fn(&serde_json::Value) -> bool {
        move |v| v["type"] == "holder_changed" && v["holder"]["client"] == client
    }

    #[tokio::test]
    async fn a_question_is_answered_once_by_its_holder() {
        use thor_core::agent::{Elicit, ElicitMode, Host};
        use thor_core::events::ElicitAction;
        let srv = Server::start("questions", "http://127.0.0.1:9/v1").await;
        let cwd = srv.dir.display().to_string();
        let (_, s) = srv
            .call("tab-a", "POST", "/api/sessions", Some(json!({"cwd": cwd})))
            .await;
        let id = s["id"].as_str().unwrap().to_owned();
        let path = format!("/api/sessions/{id}/questions/e1");

        // A tool asks; the turn waits on the answer.
        let mut host = SessionHost(srv.app.store.get(&id).unwrap());
        let asked = tokio::spawn(async move {
            host.elicit(Elicit {
                request_id: "e1".into(),
                call_id: "c1".into(),
                source: "mcp github".into(),
                message: "Which repo?".into(),
                mode: ElicitMode::Form { schema: json!({"type": "object"}) },
            })
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let accept = json!({"action": "accept", "content": {"repo": "thor"}});
        let (code, _) = srv.call("tab-b", "POST", &path, Some(accept.clone())).await;
        assert_eq!(code, 409, "only the holder answers");
        let (code, _) = srv
            .call("tab-a", "POST", &path, Some(json!({"action": "accept", "content": [1]})))
            .await;
        assert_eq!(code, 400);
        let (code, _) = srv.call("tab-a", "POST", &path, Some(accept.clone())).await;
        assert_eq!(code, 204);
        let got = asked.await.unwrap();
        assert_eq!(got.action, ElicitAction::Accept);
        assert_eq!(got.content, Some(json!({"repo": "thor"})));

        // Answered: the question is gone.
        let (code, e) = srv.call("tab-a", "POST", &path, Some(accept)).await;
        assert_eq!(code, 404, "{e}");
    }

    #[tokio::test]
    async fn secrets_are_listed_for_all_and_shown_to_the_holder_only() {
        let srv = Server::start("secrets", "http://127.0.0.1:9/v1").await;
        let cwd = srv.dir.display().to_string();
        let (_, s) = srv.call("tab-a", "POST", "/api/sessions", Some(json!({"cwd": cwd}))).await;
        let id = s["id"].as_str().unwrap().to_owned();
        let at = |name: &str| format!("/api/sessions/{id}/secrets/{name}");

        let (code, info) = srv.call("tab-a", "PUT", &at("db"), Some(json!({"value": "s3cr3t-value-123"}))).await;
        assert_eq!(code, 200, "{info}");
        assert_eq!((info["name"].as_str(), info["length"].as_u64(), info["by"].as_str()), (Some("db"), Some(16), Some("user")), "{info}");
        let (code, e) = srv.call("tab-a", "PUT", &at("not a name"), Some(json!({"value": "x"}))).await;
        assert_eq!(code, 400, "{e}");

        // Anyone viewing sees names and metadata, never a value.
        let (code, list) = srv.call("tab-b", "GET", &format!("/api/sessions/{id}/secrets"), None).await;
        assert_eq!(code, 200);
        assert_eq!(list["secrets"].as_array().unwrap().len(), 1);
        assert!(!list.to_string().contains("s3cr3t-value-123"), "{list}");

        // The value goes to the holder's screen only.
        let (code, v) = srv.call("tab-a", "GET", &at("db"), None).await;
        assert_eq!((code, v["value"].as_str()), (200, Some("s3cr3t-value-123")));
        for (method, body) in [("GET", None), ("PUT", Some(json!({"value": "other"}))), ("DELETE", None)] {
            let (code, _) = srv.call("tab-b", method, &at("db"), body).await;
            assert_eq!(code, 409, "{method} from a client that does not hold the session");
        }
        assert_eq!(srv.call("tab-a", "GET", &at("nope"), None).await.0, 404);

        assert_eq!(srv.call("tab-a", "DELETE", &at("db"), None).await.0, 204);
        assert_eq!(srv.call("tab-a", "DELETE", &at("db"), None).await.0, 404);
        let (_, list) = srv.call("tab-a", "GET", &format!("/api/sessions/{id}/secrets"), None).await;
        assert_eq!(list["secrets"], json!([]));
    }

    #[tokio::test]
    async fn courier_ports_outlive_whoever_holds_the_session() {
        use thor_core::tool::courier::{manifest::Listen, Keys};
        let srv = Server::start("courier", "http://127.0.0.1:9/v1").await;
        let cwd = srv.dir.display().to_string();
        let (_, s) = srv.call("tab-a", "POST", "/api/sessions", Some(json!({"cwd": cwd}))).await;
        let id = s["id"].as_str().unwrap().to_owned();
        let at = format!("/api/sessions/{id}/courier");
        assert_eq!(srv.call("tab-a", "GET", &at, None).await.1["reading"], "OFF");

        let port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let spec = Listen { port, bind: "127.0.0.1".into(), paths: vec![], verify: None, max_body: "1MB".into() };
        srv.app.listeners.open(&id, spec, &Keys::default()).await.unwrap();
        // Another device takes the session; the port stays open and still queues for it.
        assert_eq!(srv.call("tab-b", "POST", &format!("/api/sessions/{id}/claim"), None).await.0, 200);
        let http = srv.http.clone();
        tokio::spawn(async move { http.post(format!("http://127.0.0.1:{port}/hook")).body("ping").send().await });
        for _ in 0..100 {
            if srv.app.listeners.status(&id)[0].waiting == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (code, st) = srv.call("tab-b", "GET", &at, None).await;
        assert_eq!(code, 200);
        assert_eq!(st["reading"], format!("LISTENING :{port} (loopback) · 1 waiting"));
        assert_eq!((st["listeners"][0]["received"].as_u64(), st["listeners"][0]["loopback"].as_bool()), (Some(1), Some(true)));
        assert_eq!(srv.app.listeners.inbox(&id, std::time::Duration::ZERO).await[0].body, "ping");
    }

    #[tokio::test]
    async fn claim_cuts_off_and_others_get_409() {
        let srv = Server::start("claim", "http://127.0.0.1:9/v1").await;
        let cwd = srv.dir.display().to_string();
        let (code, s) = srv
            .call("tab-a", "POST", "/api/sessions", Some(json!({"cwd": cwd})))
            .await;
        assert_eq!(code, 201, "{s}");
        assert_eq!(s["holder"]["client"], "tab-a");
        assert_eq!(s["holder"]["you"], true);
        assert_eq!(s["holder"]["interface"], "web");
        let id = s["id"].as_str().unwrap().to_owned();

        // Viewing is allowed; acting is not.
        let (code, d) = srv
            .call("tab-b", "GET", &format!("/api/sessions/{id}"), None)
            .await;
        assert_eq!(code, 200);
        assert_eq!(d["holder"]["you"], false);
        let (code, e) = srv
            .call("tab-b", "POST", &format!("/api/sessions/{id}/stop"), None)
            .await;
        assert_eq!(code, 409, "{e}");
        assert_eq!(e["holder"]["client"], "tab-a");
        assert_eq!(e["holder"]["you"], false);
        assert!(
            e["holder"]["description"].as_str().unwrap().contains("web"),
            "{e}"
        );
        let (code, _) = srv
            .call(
                "tab-b",
                "POST",
                &format!("/api/sessions/{id}/endpoint"),
                Some(json!({"endpoint": "ep"})),
            )
            .await;
        assert_eq!(code, 409);
        let (code, list) = srv.call("tab-b", "GET", "/api/sessions", None).await;
        assert_eq!(code, 200);
        assert_eq!(list[0]["holder"]["client"], "tab-a");

        // tab-a follows the session; its stream starts by naming the holder.
        let res = srv
            .http
            .get(format!(
                "{}/api/sessions/{id}/events?after=0&client=tab-a",
                srv.base
            ))
            .send()
            .await
            .unwrap();
        let mut sse = Sse(res, String::new());
        let first = sse.next_matching(holder_changed("tab-a")).await;
        assert_eq!(first["holder"]["you"], true);

        // tab-b claims it: tab-a hears about it and is refused from then on.
        let (code, c) = srv
            .call("tab-b", "POST", &format!("/api/sessions/{id}/claim"), None)
            .await;
        assert_eq!(code, 200, "{c}");
        assert_eq!(c["holder"]["client"], "tab-b");
        assert_eq!(c["holder"]["you"], true);
        assert_eq!(c["before"]["client"], "tab-a");
        let changed = sse.next_matching(holder_changed("tab-b")).await;
        assert_eq!(changed["holder"]["you"], false);
        let (code, _) = srv
            .call("tab-a", "POST", &format!("/api/sessions/{id}/stop"), None)
            .await;
        assert_eq!(code, 409);
        let (code, _) = srv
            .call("tab-b", "POST", &format!("/api/sessions/{id}/stop"), None)
            .await;
        assert_eq!(code, 204);

        // A terminal claims it: the stream says so, and tab-b is refused.
        let files = &srv.app.store.files;
        let (cli, _) = files
            .claim(&id, Holder::new("cli-1", Interface::Cli, "thor in ~/x"))
            .unwrap();
        let changed = sse.next_matching(holder_changed("cli-1")).await;
        assert_eq!(changed["holder"]["interface"], "cli");
        assert!(
            changed["holder"]["description"]
                .as_str()
                .unwrap()
                .starts_with("thor in ~/x (terminal"),
            "{changed}"
        );
        let (code, e) = srv
            .call("tab-b", "POST", &format!("/api/sessions/{id}/stop"), None)
            .await;
        assert_eq!(code, 409);
        assert_eq!(e["holder"]["client"], "cli-1");
        drop(cli);
    }

    #[tokio::test]
    async fn a_claim_stops_the_turn_running_here() {
        // A model server that accepts connections and never answers.
        let hang = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", hang.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((c, _)) = hang.accept().await {
                held.push(c);
            }
        });
        let srv = Server::start("turn", &url).await;
        let cwd = srv.dir.display().to_string();
        let (_, s) = srv
            .call("tab-a", "POST", "/api/sessions", Some(json!({"cwd": cwd})))
            .await;
        let id = s["id"].as_str().unwrap().to_owned();
        let (code, _) = srv
            .call(
                "tab-a",
                "POST",
                &format!("/api/sessions/{id}/messages"),
                Some(json!({"text": "hi"})),
            )
            .await;
        assert_eq!(code, 202);
        let session = srv.app.store.get(&id).unwrap();
        assert!(session.running_here());
        let files = &srv.app.store.files;
        // The turn is under way: its message is in the log.
        let t = std::time::Instant::now();
        while files.read_events(&id).is_empty() && t.elapsed() < std::time::Duration::from_secs(3) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(files.read_events(&id).len(), 1);

        let (cli, _) = files
            .claim(&id, Holder::new("cli-1", Interface::Cli, "thor in ~/x"))
            .unwrap();
        thor_core::lease::settle_after_claim(&cli).unwrap();
        let t = std::time::Instant::now();
        while session.running_here() && t.elapsed() < std::time::Duration::from_secs(3) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            !session.running_here(),
            "the turn kept running after the claim"
        );
        let evs = files.read_events(&id);
        assert!(matches!(
            evs.last().unwrap().kind,
            EventKind::TurnDone {
                stop_reason: thor_core::events::StopReason::Stopped
            }
        ));
        // thord wrote nothing after that, and holds nothing.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(files.read_events(&id).len(), evs.len());
        assert_eq!(files.holder(&id).unwrap().client, "cli-1");
        drop(cli);
    }
}
