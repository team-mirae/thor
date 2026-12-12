//! `thor acp`: an Agent Client Protocol server, as used by editors such as
//! Zed to drive a coding agent. See <https://agentclientprotocol.com>.
//!
//! Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout. Stdout carries
//! protocol messages only; logs go to stderr.
//!
//! Supported: `initialize`, `authenticate` (no-op, no methods advertised),
//! `session/new`, `session/load`, `session/prompt`, and the `session/cancel`
//! notification.
//!
//! Sessions live in the store shared with `thor` and `thord`
//! (`thor_core::store`): `session/new` saves one there, every event of a
//! prompt turn is appended to its log, and `session/load` opens any session
//! in the store (started in the terminal, the web UI or an editor) and
//! replays it as `session/update` notifications.
//!
//! Each open session is held (`thor_core::lease`): `session/new` takes the
//! new session and `session/load` claims the stored one even if another
//! device holds it (loading is the user's explicit intent; a note says whom
//! it was claimed from). If another device claims it back, a running prompt
//! is cancelled (`stopReason: cancelled`) and later prompts get a JSON-RPC
//! error naming the new holder and saying to load the session again.
//! The agent sends `session/update` notifications and asks the client
//! `session/request_permission`. Sessions run concurrently: each prompt runs
//! in its own task, and client responses are routed back by id.
//!
//! MCP: each session starts its own servers: those in `session/new`
//! `mcpServers` (stdio, and `http` as advertised) plus the configured ones
//! (`thor.toml`, `~/.config/thor/mcp.json`, and a trusted `<cwd>/.mcp.json`;
//! an untrusted project file is skipped, as there is no terminal to ask on).
//! The `session/new` reply waits until they have started or failed.

use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use thor_core::agent::{Agent, Ask, Host};
use thor_core::compact::Compaction;
use thor_core::config::{Config, Endpoint};
use thor_core::events::{Decision, EventKind, StopReason};
use thor_core::lease::{Holder, Lease, LeaseState, Watch};
use thor_core::mcp::{self, McpClients, ServerConfig, ServerEntry};
use thor_core::permissions::Rules;
use thor_core::reqwest;
use thor_core::store::{Interface, Meta, Recorder, Saved, State, Store, StoreError};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

/// ACP major version spoken here.
pub const PROTOCOL_VERSION: u64 = 1;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

/// The configured MCP servers for a session in a working directory.
pub type McpConfig = Arc<dyn Fn(&Path) -> mcp::Loaded + Send + Sync>;

/// Speak ACP on stdin/stdout until the client closes stdin.
pub async fn serve(cfg: Config, endpoint: Option<String>) -> anyhow::Result<()> {
    let ep = cfg.pick(endpoint.as_deref())?.clone();
    let rules = Rules::load_user()?;
    let store = Store::open_default()?;
    eprintln!(
        "thor acp: endpoint {} (model {}) · sessions {}",
        ep.name,
        ep.model(),
        store.dir().display()
    );
    let configured = cfg.mcp_servers.clone();
    let mcp_config: McpConfig =
        Arc::new(move |cwd| mcp::load(&configured, Some(cwd), &mcp::Trust::load_user()));
    let setup = Setup {
        http: thor_core::http_client(),
        endpoint: ep,
        endpoints: cfg.endpoints.clone(),
        rules,
        mcp_config,
        compaction: cfg.compaction,
        store,
    };
    serve_io(tokio::io::stdin(), tokio::io::stdout(), setup).await
}

/// Everything a server needs besides its transport.
pub struct Setup {
    pub http: reqwest::Client,
    /// Endpoint for new sessions.
    pub endpoint: Endpoint,
    /// Every configured endpoint, so a loaded session keeps its own.
    pub endpoints: Vec<Endpoint>,
    pub rules: Rules,
    pub mcp_config: McpConfig,
    pub compaction: Compaction,
    pub store: Store,
}

/// Speak ACP over any reader/writer pair. Returns when `reader` reaches EOF;
/// prompts still running then are stopped.
pub async fn serve_io<R, W>(reader: R, writer: W, setup: Setup) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(write_loop(writer, rx));
    let Setup {
        http,
        endpoint,
        endpoints,
        rules,
        mcp_config,
        compaction,
        store,
    } = setup;
    let server = Arc::new(Server {
        out: tx,
        http,
        endpoint,
        endpoints,
        rules,
        mcp_config,
        compaction,
        secrets: thor_core::tool::secret::Vault::open(store.dir()),
        store,
        pending: Mutex::default(),
        next_id: AtomicU64::new(0),
        sessions: Mutex::default(),
        editor: Mutex::default(),
    });
    let mut turns = JoinSet::new();
    let mut lines = BufReader::new(reader).lines();
    let read_result = loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if !line.trim().is_empty() {
                    server.handle_line(&line, &mut turns);
                }
                while let Some(done) = turns.try_join_next() {
                    if let Err(e) = done {
                        eprintln!("thor acp: prompt task failed: {e}");
                    }
                }
            }
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    turns.shutdown().await;
    // Free the sessions this editor held at once, for other devices.
    for session in lock(&server.sessions).values() {
        session.lease.release();
    }
    // Dropping the last sender ends the writer once it has flushed everything.
    drop(server);
    let write_result = writer_task.await?;
    read_result?;
    write_result?;
    Ok(())
}

/// Write each message as one line. Compact `serde_json` output never
/// contains a raw newline (newlines inside strings are escaped).
async fn write_loop<W: AsyncWrite + Unpin>(
    mut w: W,
    mut rx: mpsc::UnboundedReceiver<Value>,
) -> std::io::Result<()> {
    while let Some(msg) = rx.recv().await {
        let mut line = msg.to_string();
        line.push('\n');
        w.write_all(line.as_bytes()).await?;
        w.flush().await?;
    }
    w.shutdown().await
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }
}

fn response(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err(e) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}})
        }
    }
}

/// One incoming line, sorted by JSON-RPC message type.
#[derive(Debug, PartialEq)]
enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// A reply to one of our requests; `Err` carries the `error` object.
    Response {
        id: Value,
        result: Result<Value, Value>,
    },
    Invalid,
}

fn classify(msg: &Value) -> Incoming {
    if !msg.is_object() {
        return Incoming::Invalid;
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match (
        msg.get("method").and_then(Value::as_str),
        msg.get("id").cloned(),
    ) {
        (Some(m), Some(id)) => Incoming::Request {
            id,
            method: m.to_owned(),
            params,
        },
        (Some(m), None) => Incoming::Notification {
            method: m.to_owned(),
            params,
        },
        (None, Some(id)) => match (msg.get("result"), msg.get("error")) {
            (Some(r), _) => Incoming::Response {
                id,
                result: Ok(r.clone()),
            },
            (None, Some(e)) => Incoming::Response {
                id,
                result: Err(e.clone()),
            },
            (None, None) => Incoming::Invalid,
        },
        (None, None) => Incoming::Invalid,
    }
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
            "mcpCapabilities": {"http": true, "sse": false},
        },
        "agentInfo": {"name": "thor", "title": "thor", "version": env!("CARGO_PKG_VERSION")},
        "authMethods": [],
    })
}

/// The user's text from an ACP prompt: text blocks concatenated in order.
/// Resource links (which every agent must accept) are given as their URI.
fn prompt_text(prompt: &Value) -> Result<String, RpcError> {
    let blocks = prompt
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("prompt must be an array"))?;
    let mut text = String::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => text.push_str(b["text"].as_str().unwrap_or_default()),
            Some("resource_link") => text.push_str(b["uri"].as_str().unwrap_or_default()),
            other => eprintln!(
                "thor acp: ignoring prompt block of type {}",
                other.unwrap_or("?")
            ),
        }
    }
    if text.trim().is_empty() {
        return Err(RpcError::invalid_params("prompt has no text"));
    }
    Ok(text)
}

/// ACP `mcpServers` entries: stdio `{name, command, args, env: [{name, value}]}`
/// and `{type: "http", name, url, headers: [{name, value}]}`. Others are skipped.
fn acp_mcp_servers(v: &Value) -> Vec<ServerEntry> {
    let pairs = |v: &Value| -> BTreeMap<String, String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some((
                    p["name"].as_str()?.to_owned(),
                    p["value"].as_str()?.to_owned(),
                ))
            })
            .collect()
    };
    let mut out = Vec::new();
    for s in v.as_array().into_iter().flatten() {
        let Some(name) = s["name"].as_str().filter(|n| !n.is_empty()) else {
            eprintln!("thor acp: mcp: skipping a server without a name");
            continue;
        };
        let config = match s["type"].as_str() {
            None | Some("stdio") => ServerConfig {
                command: s["command"].as_str().map(str::to_owned),
                args: s["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(str::to_owned))
                    .collect(),
                env: pairs(&s["env"]),
                ..Default::default()
            },
            Some("http") => ServerConfig {
                kind: Some("http".into()),
                url: s["url"].as_str().map(str::to_owned),
                headers: pairs(&s["headers"]),
                ..Default::default()
            },
            Some(other) => {
                eprintln!("thor acp: mcp {name}: transport `{other}` is not supported; skipped");
                continue;
            }
        };
        out.push(ServerEntry {
            name: name.to_owned(),
            source: mcp::Source::Client,
            config,
        });
    }
    out
}

fn stop_reason(s: StopReason) -> &'static str {
    match s {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTurns => "max_turn_requests",
        StopReason::Stopped => "cancelled",
    }
}

/// ACP tool kind (used for icons) for a thor tool id. Names from before
/// tools had ids (`bash`) are read as the ids they became.
fn tool_kind(tool: &str) -> &'static str {
    match thor_core::tool::legacy_id(tool).unwrap_or(tool) {
        "fs.read" => "read",
        "fs.write" | "fs.edit" => "edit",
        "fs.glob" | "fs.grep" => "search",
        "shell.sandboxed" | "shell.user" => "execute",
        t if t.starts_with("courier.") => "fetch",
        t if t.starts_with("skill.") => "read",
        "agent.task" => "think",
        _ => "other",
    }
}

/// Files a call touches, as absolute paths, for clients that follow along.
fn tool_locations(tool: &str, input: &Value, cwd: &Path) -> Vec<Value> {
    match (thor_core::tool::legacy_id(tool).unwrap_or(tool), input["path"].as_str()) {
        ("fs.read" | "fs.write" | "fs.edit", Some(p)) => vec![json!({"path": cwd.join(p)})],
        _ => Vec::new(),
    }
}

fn text_chunk(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

fn tool_call_started(call_id: &str, tool: &str, summary: &str, input: &Value, cwd: &Path) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call_id,
        "title": summary,
        "kind": tool_kind(tool),
        "status": "in_progress",
        "locations": tool_locations(tool, input, cwd),
        "rawInput": input,
    })
}

/// The note shown in the agent's message stream when the history was compacted.
fn compacted_note(before_tokens: u64, after_messages: usize, strategy: &str) -> String {
    format!(
        "\n\n[context compacted ({strategy}): {before_tokens} tokens → {after_messages} messages]\n\n"
    )
}

fn tool_call_finished(call_id: &str, ok: bool, output: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "status": if ok { "completed" } else { "failed" },
        "content": [{"type": "content", "content": {"type": "text", "text": output}}],
    })
}

const ALLOW_ONCE: &str = "allow_once";
const ALLOW_ALWAYS: &str = "allow_always";
const REJECT_ONCE: &str = "reject_once";

fn permission_params(session_id: &str, call_id: &str, ask: &Ask) -> Value {
    json!({
        "sessionId": session_id,
        "toolCall": {"toolCallId": call_id, "title": ask.summary, "kind": tool_kind(&ask.tool)},
        "options": [
            {"optionId": ALLOW_ONCE, "name": "Allow once", "kind": ALLOW_ONCE},
            {"optionId": ALLOW_ALWAYS, "name": format!("Always allow {} this session", ask.always_pattern), "kind": ALLOW_ALWAYS},
            {"optionId": REJECT_ONCE, "name": "Deny", "kind": REJECT_ONCE},
        ],
    })
}

/// thor's decision from a `session/request_permission` result. Anything but
/// a selected allow option (including `cancelled`) is a denial.
fn decision_from_outcome(result: &Value) -> Decision {
    let outcome = &result["outcome"];
    if outcome["outcome"] != "selected" {
        return Decision::Deny;
    }
    match outcome["optionId"].as_str() {
        Some(ALLOW_ONCE) => Decision::AllowOnce,
        Some(ALLOW_ALWAYS) => Decision::AllowAlways,
        _ => Decision::Deny,
    }
}

struct Server {
    out: mpsc::UnboundedSender<Value>,
    http: reqwest::Client,
    endpoint: Endpoint,
    endpoints: Vec<Endpoint>,
    rules: Rules,
    mcp_config: McpConfig,
    compaction: Compaction,
    store: Store,
    /// Session secrets, kept beside the sessions. An editor has no screen
    /// that only the user sees, so values are never shown here.
    secrets: thor_core::tool::secret::Vault,
    /// Our requests to the client awaiting a reply, by JSON-RPC id.
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, Value>>>>,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// The editor's name from `initialize` (`clientInfo.name`), for labels.
    editor: Mutex<Option<String>>,
}

struct Session {
    /// This editor session's hold on the stored session; writes check it.
    lease: Arc<Lease>,
    /// Keeps the lease alive and notices a claim from another device.
    watch: Watch,
    agent: Arc<tokio::sync::Mutex<Agent>>,
    /// Set while a prompt runs; firing it stops the turn.
    cancel: Mutex<Option<oneshot::Sender<()>>>,
    /// The session's metadata as saved in the store.
    meta: Mutex<Meta>,
    /// Appends the session's events to its log in the store.
    rec: Mutex<Recorder>,
}

impl Session {
    /// Append an event to the log; nothing is written once another device
    /// claimed the session.
    fn record(&self, ev: EventKind) {
        match lock(&self.rec).record(ev) {
            Ok(_) | Err(StoreError::CutOff { .. }) => {}
            Err(e) => eprintln!("thor acp: could not save an event: {e}"),
        }
    }

    /// Save the metadata (updated from the agent) and history, if still held.
    fn save(&self, agent: &Agent) {
        let mut meta = lock(&self.meta);
        meta.update_from(agent);
        match self.lease.save(&Saved {
            session: meta.clone(),
            history: agent.history.clone(),
        }) {
            Ok(()) | Err(StoreError::CutOff { .. }) => {}
            Err(e) => eprintln!("thor acp: could not save session {}: {e}", meta.id),
        }
    }

    /// Stop the running prompt, if any.
    fn cancel(&self) {
        if let Some(tx) = lock(&self.cancel).take() {
            let _ = tx.send(());
        }
    }
}

impl Server {
    fn send(&self, msg: Value) {
        // Fails only once the writer is gone, when there is no one to tell.
        let _ = self.out.send(msg);
    }

    fn notify_update(&self, session_id: &str, update: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": update},
        }));
    }

    /// Handle one line from the client. Never waits on a prompt turn.
    fn handle_line(self: &Arc<Self>, line: &str, turns: &mut JoinSet<()>) {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                self.send(response(
                    Value::Null,
                    Err(RpcError::new(PARSE_ERROR, format!("parse error: {e}"))),
                ));
                return;
            }
        };
        match classify(&msg) {
            Incoming::Request { id, method, params } => self.request(id, &method, &params, turns),
            Incoming::Notification { method, params } => self.notification(&method, &params),
            Incoming::Response { id, result } => self.client_reply(&id, result),
            Incoming::Invalid => {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                self.send(response(
                    id,
                    Err(RpcError::new(INVALID_REQUEST, "invalid request")),
                ));
            }
        }
    }

    fn request(self: &Arc<Self>, id: Value, method: &str, params: &Value, turns: &mut JoinSet<()>) {
        let result = match method {
            "initialize" => {
                let theirs = params["protocolVersion"].as_u64();
                if theirs != Some(PROTOCOL_VERSION) {
                    eprintln!(
                        "thor acp: client asked for protocol {theirs:?}; offering {PROTOCOL_VERSION}"
                    );
                }
                if let Some(name) = params["clientInfo"]["title"]
                    .as_str()
                    .or(params["clientInfo"]["name"].as_str())
                {
                    *lock(&self.editor) = Some(name.to_owned());
                }
                Ok(initialize_result())
            }
            "authenticate" => Ok(json!({})),
            "session/new" => match self.prepare_session(params) {
                Ok((cwd, servers)) if servers.is_empty() => self.add_session(cwd, None),
                Ok((cwd, servers)) => {
                    // Starting servers can take a while; reply from a task.
                    let server = self.clone();
                    turns.spawn(async move {
                        let mcp = server.start_servers(cwd.clone(), servers).await;
                        let result = server.add_session(cwd, mcp);
                        server.send(response(id, result));
                    });
                    return;
                }
                Err(e) => Err(e),
            },
            "session/load" => match self
                .prepare_session(params)
                .and_then(|(cwd, servers)| Ok((self.saved(params)?, cwd, servers)))
            {
                Ok((saved, cwd, servers)) => {
                    // Starting servers can take a while; reply from a task.
                    let server = self.clone();
                    turns.spawn(async move {
                        let mcp = server.start_servers(cwd.clone(), servers).await;
                        let result = server.load_session(&saved.session.id, cwd, mcp);
                        server.send(response(id, result));
                    });
                    return;
                }
                Err(e) => Err(e),
            },
            "session/prompt" => match self.start_prompt(id.clone(), params, turns) {
                Ok(()) => return, // the turn task replies
                Err(e) => Err(e),
            },
            _ => Err(RpcError::new(
                METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            )),
        };
        self.send(response(id, result));
    }

    /// Check `session/new` and gather the MCP servers it should start.
    fn prepare_session(&self, params: &Value) -> Result<(PathBuf, Vec<ServerEntry>), RpcError> {
        let cwd = params["cwd"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("cwd is required"))?;
        let cwd = PathBuf::from(cwd);
        if !cwd.is_absolute() {
            return Err(RpcError::invalid_params("cwd must be an absolute path"));
        }
        if !cwd.is_dir() {
            return Err(RpcError::invalid_params(format!(
                "cwd is not a directory: {}",
                cwd.display()
            )));
        }
        let mut loaded = (self.mcp_config)(&cwd);
        for p in &loaded.problems {
            eprintln!("thor acp: mcp: {p}");
        }
        if let Some(u) = &loaded.untrusted {
            eprintln!(
                "thor acp: mcp: {} is not trusted; skipped (run `thor mcp trust` there)",
                u.path.display()
            );
        }
        loaded.add(acp_mcp_servers(&params["mcpServers"]));
        Ok((cwd, loaded.entries))
    }

    /// Start MCP servers for a session; None if there are none.
    async fn start_servers(
        &self,
        cwd: PathBuf,
        servers: Vec<ServerEntry>,
    ) -> Option<Arc<McpClients>> {
        if servers.is_empty() {
            return None;
        }
        let opts = mcp::StartOptions::new(self.http.clone(), Some(cwd));
        let clients = McpClients::start(servers, &opts).await;
        for s in clients.status() {
            match &s.error {
                None => eprintln!("thor acp: mcp {} · {} tools", s.name, s.tools.len()),
                Some(e) => eprintln!("thor acp: mcp {} · error: {e}", s.name),
            }
        }
        for w in &clients.warnings() {
            eprintln!("thor acp: mcp: {w}");
        }
        Some(Arc::new(clients))
    }

    fn new_agent(&self, endpoint: Endpoint, cwd: PathBuf, mcp: Option<Arc<McpClients>>) -> Agent {
        let mut agent = Agent::new(self.http.clone(), endpoint, cwd, self.rules.clone());
        agent.mcp = mcp;
        agent.compaction = self.compaction;
        agent.secrets = self.secrets.clone();
        agent
    }

    /// A holder record for an editor session in `cwd`: a client of its own,
    /// so loading the same session again in this process cuts the old one off.
    fn holder(&self, cwd: &Path) -> Holder {
        let editor = lock(&self.editor)
            .clone()
            .unwrap_or_else(|| "editor".to_owned());
        Holder::new(
            thor_core::lease::new_client_id(),
            Interface::Acp,
            format!("{editor} in {}", super::tilde(cwd)),
        )
    }

    /// Hold a session from now on: its watcher cancels a running prompt as
    /// soon as another device claims it.
    fn open(&self, lease: Lease, meta: Meta, agent: Agent) -> Arc<Session> {
        let lease = Arc::new(lease);
        let session = Arc::new(Session {
            watch: Watch::start(lease.clone()),
            rec: Mutex::new(Recorder::guarded(&self.store, lease.clone())),
            lease,
            cancel: Mutex::new(None),
            meta: Mutex::new(meta),
            agent: Arc::new(tokio::sync::Mutex::new(agent)),
        });
        let mut seen = session.watch.subscribe();
        let weak = Arc::downgrade(&session);
        tokio::spawn(async move {
            // Ends when the session is dropped (its watcher stops).
            while seen.changed().await.is_ok() {
                if matches!(*seen.borrow(), LeaseState::Lost(_)) {
                    if let Some(s) = weak.upgrade() {
                        s.cancel();
                    }
                    break;
                }
            }
        });
        session
    }

    /// A new session, saved to the shared store and held by this editor.
    fn add_session(&self, cwd: PathBuf, mcp: Option<Arc<McpClients>>) -> Result<Value, RpcError> {
        let id = self.store.new_id();
        let lease = self
            .store
            .acquire(&id, self.holder(&cwd))
            .map_err(|e| RpcError::new(INTERNAL_ERROR, e.to_string()))?;
        let mut agent = self.new_agent(self.endpoint.clone(), cwd, mcp);
        agent.session_id = id.clone();
        let meta = Meta::new(
            &id,
            &agent.endpoint.name,
            agent.endpoint.model(),
            &agent.cwd,
            Interface::Acp,
        );
        let session = self.open(lease, meta, agent);
        if let Ok(agent) = session.agent.try_lock() {
            session.save(&agent);
        }
        lock(&self.sessions).insert(id.clone(), session);
        Ok(json!({"sessionId": id}))
    }

    /// The stored session `session/load` asks for.
    fn saved(&self, params: &Value) -> Result<Saved, RpcError> {
        let sid = params["sessionId"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?;
        self.store
            .load(sid)
            .map_err(|e| RpcError::invalid_params(format!("cannot load session {sid}: {e}")))
    }

    /// Open a stored session and replay it to the client. Loading claims it,
    /// even from another device that holds it (that one is cut off). A
    /// session started elsewhere keeps its endpoint if it is configured here.
    fn load_session(
        &self,
        sid: &str,
        cwd: PathBuf,
        mcp: Option<Arc<McpClients>>,
    ) -> Result<Value, RpcError> {
        let internal = |e: StoreError| RpcError::new(INTERNAL_ERROR, e.to_string());
        let (lease, before) = self.store.claim(sid, self.holder(&cwd)).map_err(internal)?;
        thor_core::lease::settle_after_claim(&lease).map_err(internal)?;
        let saved = self.store.load(sid).map_err(internal)?;
        let sid = saved.session.id.clone();
        let endpoint = self
            .endpoints
            .iter()
            .find(|e| e.name == saved.session.endpoint)
            .cloned()
            .unwrap_or_else(|| self.endpoint.clone());
        let mut agent = self.new_agent(endpoint, cwd.clone(), mcp);
        saved.restore_into(&mut agent);
        let session = self.open(lease, saved.session.clone(), agent);
        let replaced = lock(&self.sessions).insert(sid.clone(), session);
        if let Some(old) = replaced {
            // Loaded again while a prompt ran: stop it.
            old.cancel();
        }
        let events: Vec<EventKind> = match self.store.read_events(&sid) {
            evs if evs.is_empty() => thor_core::store::events_from_history(&saved.history),
            evs => evs.into_iter().map(|e| e.kind).collect(),
        };
        for update in replay_updates(events, &cwd) {
            self.notify_update(&sid, update);
        }
        if let Some(h) = before {
            let note = format!(
                "\n\n[thor: claimed from {}; it was cut off and its running turn stopped]\n",
                h.describe()
            );
            self.notify_update(&sid, text_chunk(&note));
        }
        Ok(json!({}))
    }

    fn session(&self, params: &Value) -> Result<(String, Arc<Session>), RpcError> {
        let sid = params["sessionId"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("sessionId is required"))?;
        let session = lock(&self.sessions)
            .get(sid)
            .cloned()
            .ok_or_else(|| RpcError::invalid_params(format!("unknown session: {sid}")))?;
        Ok((sid.to_owned(), session))
    }

    /// Check the prompt and start its turn in a task, which sends the reply.
    fn start_prompt(
        self: &Arc<Self>,
        id: Value,
        params: &Value,
        turns: &mut JoinSet<()>,
    ) -> Result<(), RpcError> {
        let (sid, session) = self.session(params)?;
        let text = prompt_text(&params["prompt"])?;
        // Another device (thor in a terminal, the web UI) may have claimed it.
        session.lease.check().map_err(|e| {
            RpcError::new(
                INVALID_REQUEST,
                format!("{e}; load the session again (session/load) to take it back"),
            )
        })?;
        let mut agent = session.agent.clone().try_lock_owned().map_err(|_| {
            RpcError::new(
                INVALID_REQUEST,
                "a prompt is already running in this session",
            )
        })?;
        // Installed before the task starts, so a cancel that follows at once is not lost.
        let (cancel_tx, cancel_rx) = oneshot::channel();
        *lock(&session.cancel) = Some(cancel_tx);
        let server = self.clone();
        turns.spawn(async move {
            {
                // Continue from whatever another interface saved since.
                let mut rec = lock(&session.rec);
                let mut meta = lock(&session.meta);
                thor_core::store::sync_before_turn(&server.store, &mut agent, &mut rec, &mut meta);
                meta.state = State::Running;
                meta.interface = Interface::Acp;
            }
            session.save(&agent);
            let cwd = agent.cwd.clone();
            let mut host = AcpHost::new(server.clone(), session.clone(), sid, cwd);
            let result = run_turn(&mut agent, &text, &mut host, cancel_rx).await;
            let state = match &result {
                Ok(stop) => {
                    session.record(EventKind::TurnDone { stop_reason: *stop });
                    if *stop == StopReason::Stopped {
                        State::Stopped
                    } else {
                        State::Idle
                    }
                }
                Err(_) => State::Error,
            };
            lock(&session.meta).state = state;
            session.save(&agent);
            // Clear while the agent is still locked, so a newer prompt's sender is never taken.
            lock(&session.cancel).take();
            drop(agent);
            server.send(response(
                id,
                result.map(|stop| json!({"stopReason": stop_reason(stop)})),
            ));
        });
        Ok(())
    }

    fn notification(&self, method: &str, params: &Value) {
        match method {
            "session/cancel" => {
                let Ok((sid, session)) = self.session(params) else {
                    eprintln!("thor acp: cancel for unknown session");
                    return;
                };
                let tx = lock(&session.cancel).take();
                match tx {
                    Some(tx) => {
                        let _ = tx.send(());
                    }
                    None => eprintln!("thor acp: cancel for {sid}, but no prompt is running"),
                }
            }
            _ => eprintln!("thor acp: ignoring notification {method}"),
        }
    }

    fn client_reply(&self, id: &Value, result: Result<Value, Value>) {
        let tx = id.as_u64().and_then(|n| lock(&self.pending).remove(&n));
        match tx {
            Some(tx) => {
                let _ = tx.send(result);
            }
            // E.g. a permission answer arriving after its turn was cancelled.
            None => eprintln!("thor acp: reply to unknown request id {id}"),
        }
    }

    /// Send a request to the client and wait for its reply.
    async fn call_client(&self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        // Forget the id if this future is dropped (the turn was cancelled).
        let _guard = PendingGuard { server: self, id };
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx.await
            .unwrap_or_else(|_| Err(json!({"code": INTERNAL_ERROR, "message": "no reply"})))
    }
}

struct PendingGuard<'a> {
    server: &'a Server,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock(&self.server.pending).remove(&self.id);
    }
}

/// Run one turn until it ends or `cancel` fires. On cancel the run future is
/// dropped (stopping model requests and tools) and the history repaired.
async fn run_turn(
    agent: &mut Agent,
    text: &str,
    host: &mut AcpHost,
    cancel: oneshot::Receiver<()>,
) -> Result<StopReason, RpcError> {
    let outcome = tokio::select! {
        biased;
        Ok(()) = cancel => None,
        r = agent.run(text, host) => Some(r),
    };
    let stop = match outcome {
        Some(Ok(stop)) => stop,
        Some(Err(message)) => {
            agent.repair();
            return Err(RpcError::new(INTERNAL_ERROR, message));
        }
        None => {
            agent.repair();
            host.fail_open_calls("Cancelled.");
            StopReason::Stopped
        }
    };
    Ok(stop)
}

/// Turns thor events into ACP `session/update` payloads, live or replayed.
#[derive(Default)]
struct Updates {
    cwd: PathBuf,
    /// Tool calls started and not yet finished.
    open: Vec<String>,
    /// Tool call id for each permission request id.
    asks: HashMap<String, String>,
    /// Description of each `task` call, by call id.
    tasks: HashMap<String, String>,
}

impl Updates {
    fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            ..Default::default()
        }
    }

    /// The update for one event, if it has one. `session_id` labels log lines.
    fn update(&mut self, session_id: &str, ev: EventKind) -> Option<Value> {
        Some(match ev {
            EventKind::TextDelta { text } => text_chunk(&text),
            EventKind::ToolCall {
                call_id,
                tool,
                summary,
                input,
            } => {
                if tool == thor_core::subagent::TOOL {
                    self.tasks.insert(call_id.clone(), summary.clone());
                }
                self.open.push(call_id.clone());
                tool_call_started(&call_id, &tool, &summary, &input, &self.cwd)
            }
            EventKind::ToolResult {
                call_id,
                ok,
                output,
                ..
            } => {
                self.open.retain(|c| *c != call_id);
                tool_call_finished(&call_id, ok, &output)
            }
            EventKind::PermissionRequest {
                request_id,
                call_id,
                ..
            } => {
                self.asks.insert(request_id, call_id);
                return None;
            }
            EventKind::Error { message } => {
                eprintln!("thor acp: {session_id}: {message}");
                return None;
            }
            EventKind::Compacted {
                before_tokens,
                after_messages,
                strategy,
            } => text_chunk(&compacted_note(before_tokens, after_messages, &strategy)),
            // A subagent's tool calls appear as tool calls of their own, with
            // ids `<task call>/<child call>` (the id its permission asks use).
            EventKind::Subagent {
                call_id: task,
                event,
            } => match *event {
                EventKind::ToolCall {
                    call_id,
                    tool,
                    summary,
                    input,
                } => {
                    let id = format!("{task}/{call_id}");
                    let label = self
                        .tasks
                        .get(&task)
                        .map(String::as_str)
                        .unwrap_or(thor_core::subagent::TOOL);
                    self.open.push(id.clone());
                    tool_call_started(
                        &id,
                        &tool,
                        &format!("[{label}] {summary}"),
                        &input,
                        &self.cwd,
                    )
                }
                EventKind::ToolResult {
                    call_id,
                    ok,
                    output,
                    ..
                } => {
                    let id = format!("{task}/{call_id}");
                    self.open.retain(|c| *c != id);
                    tool_call_finished(&id, ok, &output)
                }
                EventKind::Error { message } => {
                    eprintln!("thor acp: {session_id}: subagent {task}: {message}");
                    return None;
                }
                _ => return None,
            },
            _ => return None,
        })
    }

    /// Finish every open tool call as failed.
    fn fail_open_calls(&mut self, why: &str) -> Vec<Value> {
        std::mem::take(&mut self.open)
            .iter()
            .map(|c| tool_call_finished(c, false, why))
            .collect()
    }
}

/// A stored session's events as the updates that replay it for
/// `session/load`: the user's messages as `user_message_chunk`, the agent's
/// text (consecutive deltas joined) as `agent_message_chunk`, and tool calls
/// with their results. Tool calls a stopped turn left open are failed.
fn replay_updates(events: Vec<EventKind>, cwd: &Path) -> Vec<Value> {
    let mut u = Updates::new(cwd.to_path_buf());
    let mut out = Vec::new();
    let mut text = String::new();
    let flush = |text: &mut String, out: &mut Vec<Value>| {
        if !text.is_empty() {
            out.push(text_chunk(&std::mem::take(text)));
        }
    };
    for ev in events {
        match ev {
            EventKind::TextDelta { text: t } => text.push_str(&t),
            EventKind::UserMessage { text: t } => {
                flush(&mut text, &mut out);
                out.extend(u.fail_open_calls("Stopped."));
                out.push(json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": t}}));
            }
            EventKind::Error { .. } => {}
            ev => {
                flush(&mut text, &mut out);
                out.extend(u.update("replay", ev));
            }
        }
    }
    flush(&mut text, &mut out);
    out.extend(u.fail_open_calls("Stopped."));
    out
}

/// Turns agent events into `session/update` notifications and permission
/// asks into `session/request_permission` requests, and appends every event
/// to the session's log in the store.
struct AcpHost {
    server: Arc<Server>,
    session: Arc<Session>,
    session_id: String,
    updates: Updates,
}

impl AcpHost {
    fn new(server: Arc<Server>, session: Arc<Session>, session_id: String, cwd: PathBuf) -> Self {
        Self {
            server,
            session,
            session_id,
            updates: Updates::new(cwd),
        }
    }

    fn fail_open_calls(&mut self, why: &str) {
        for u in self.updates.fail_open_calls(why) {
            self.server.notify_update(&self.session_id, u);
        }
    }
}

impl Host for AcpHost {
    fn emit(&mut self, ev: EventKind) {
        self.session.record(ev.clone());
        if let Some(update) = self.updates.update(&self.session_id, ev) {
            self.server.notify_update(&self.session_id, update);
        }
    }

    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision> {
        let call_id = self
            .updates
            .asks
            .remove(&ask.request_id)
            .unwrap_or_else(|| ask.request_id.clone());
        let params = permission_params(&self.session_id, &call_id, &ask);
        Box::pin(async move {
            match self
                .server
                .call_client("session/request_permission", params)
                .await
            {
                Ok(result) => decision_from_outcome(&result),
                Err(e) => {
                    eprintln!("thor acp: permission request failed: {e}");
                    Decision::Deny
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use thor_core::config::Protocol;
    use tokio::io::{DuplexStream, Lines, ReadHalf, WriteHalf};

    #[test]
    fn classifies_messages() {
        assert_eq!(
            classify(
                &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}})
            ),
            Incoming::Request {
                id: json!(1),
                method: "initialize".into(),
                params: json!({"protocolVersion":1})
            }
        );
        assert_eq!(
            classify(
                &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
            ),
            Incoming::Notification {
                method: "session/cancel".into(),
                params: json!({"sessionId":"s"})
            }
        );
        assert_eq!(
            classify(&json!({"jsonrpc":"2.0","id":"a","result":{}})),
            Incoming::Response {
                id: json!("a"),
                result: Ok(json!({}))
            }
        );
        assert_eq!(
            classify(&json!({"jsonrpc":"2.0","id":4,"error":{"code":-1}})),
            Incoming::Response {
                id: json!(4),
                result: Err(json!({"code":-1}))
            }
        );
        assert_eq!(classify(&json!([1])), Incoming::Invalid);
        assert_eq!(classify(&json!({"id":1})), Incoming::Invalid);
    }

    #[test]
    fn builds_responses() {
        assert_eq!(
            response(json!(1), Ok(json!({}))),
            json!({"jsonrpc":"2.0","id":1,"result":{}})
        );
        assert_eq!(
            response(json!("x"), Err(RpcError::new(METHOD_NOT_FOUND, "nope"))),
            json!({"jsonrpc":"2.0","id":"x","error":{"code":-32601,"message":"nope"}})
        );
    }

    #[test]
    fn initialize_advertises_load_and_no_auth() {
        let r = initialize_result();
        assert_eq!(r["protocolVersion"], 1);
        assert_eq!(r["agentCapabilities"]["loadSession"], true);
        assert_eq!(r["authMethods"], json!([]));
        assert_eq!(r["agentInfo"]["name"], "thor");
    }

    #[test]
    fn concatenates_prompt_text() {
        let p = json!([
            {"type":"text","text":"look at "},
            {"type":"resource_link","uri":"file:///a/b.rs","name":"b.rs"},
            {"type":"image","data":"..","mimeType":"image/png"},
            {"type":"text","text":" please"},
        ]);
        assert_eq!(prompt_text(&p).unwrap(), "look at file:///a/b.rs please");
        assert_eq!(prompt_text(&json!([])).unwrap_err().code, INVALID_PARAMS);
        assert_eq!(prompt_text(&json!("hi")).unwrap_err().code, INVALID_PARAMS);
    }

    #[test]
    fn maps_tools_and_stop_reasons() {
        assert_eq!(tool_kind("read"), "read");
        assert_eq!(tool_kind("write"), "edit");
        assert_eq!(tool_kind("edit"), "edit");
        assert_eq!(tool_kind("glob"), "search");
        assert_eq!(tool_kind("grep"), "search");
        assert_eq!(tool_kind("bash"), "execute");
        assert_eq!(tool_kind("shell.user"), "execute");
        assert_eq!(tool_kind("fs.grep"), "search");
        assert_eq!(tool_kind("courier.github.issues.create"), "fetch");
        assert_eq!(tool_kind("mcp.github.get_issue"), "other");
        assert_eq!(tool_kind("mystery"), "other");
        assert_eq!(stop_reason(StopReason::EndTurn), "end_turn");
        assert_eq!(stop_reason(StopReason::MaxTurns), "max_turn_requests");
        assert_eq!(stop_reason(StopReason::Stopped), "cancelled");
    }

    #[test]
    fn builds_tool_updates() {
        let u = tool_call_started(
            "c1",
            "edit",
            "edit src/a.rs",
            &json!({"path":"src/a.rs"}),
            Path::new("/w"),
        );
        assert_eq!(u["sessionUpdate"], "tool_call");
        assert_eq!(u["kind"], "edit");
        assert_eq!(u["status"], "in_progress");
        assert_eq!(u["locations"], json!([{"path":"/w/src/a.rs"}]));
        let u = tool_call_finished("c1", false, "boom");
        assert_eq!(
            u,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"failed",
                   "content":[{"type":"content","content":{"type":"text","text":"boom"}}]})
        );
        assert_eq!(
            text_chunk("hi"),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}})
        );
        assert_eq!(
            compacted_note(1200, 4, "summary"),
            "\n\n[context compacted (summary): 1200 tokens → 4 messages]\n\n"
        );
    }

    #[test]
    fn maps_permission_outcomes() {
        let ask = Ask {
            request_id: "p1".into(),
            tool: "bash".into(),
            summary: "ls".into(),
            always_pattern: "bash(ls *)".into(),
        };
        let p = permission_params("s1", "c1", &ask);
        assert_eq!(p["toolCall"]["toolCallId"], "c1");
        let kinds: Vec<_> = p["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["allow_once", "allow_always", "reject_once"]);

        let sel = |id: &str| json!({"outcome":{"outcome":"selected","optionId":id}});
        assert_eq!(
            decision_from_outcome(&sel("allow_once")),
            Decision::AllowOnce
        );
        assert_eq!(
            decision_from_outcome(&sel("allow_always")),
            Decision::AllowAlways
        );
        assert_eq!(decision_from_outcome(&sel("reject_once")), Decision::Deny);
        assert_eq!(
            decision_from_outcome(&sel("something_else")),
            Decision::Deny
        );
        assert_eq!(
            decision_from_outcome(&json!({"outcome":{"outcome":"cancelled"}})),
            Decision::Deny
        );
        assert_eq!(decision_from_outcome(&json!({})), Decision::Deny);
    }

    #[tokio::test]
    async fn writes_one_line_per_message() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut buf = Vec::new();
        tx.send(json!({"a":"line1\nline2"})).unwrap();
        tx.send(json!({"b":2})).unwrap();
        drop(tx);
        write_loop(&mut buf, rx).await.unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"a\":\"line1\\nline2\"}\n{\"b\":2}\n"
        );
    }

    // --- end to end over in-memory pipes against a fake endpoint ---

    const KEY_ENV: &str = "THOR_ACP_TEST_KEY";

    /// A fake OpenAI-compatible endpoint. The first request gets a call to
    /// `tool` with `args`; later ones get the text "done".
    async fn fake_openai_calling(tool: &'static str, args: Value) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let n = seen.fetch_add(1, Ordering::SeqCst);
                let args = args.to_string();
                tokio::spawn(async move {
                    read_http_request(&mut sock).await;
                    let chunks = if n == 0 {
                        vec![
                            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":tool,"arguments":args}}]}}]}),
                            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                        ]
                    } else {
                        vec![
                            json!({"choices":[{"delta":{"content":"done"}}]}),
                            json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                        ]
                    };
                    let mut body: String =
                        chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
                    body.push_str("data: [DONE]\n\n");
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (base, count)
    }

    async fn read_http_request(sock: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if buf.len() >= end + 4 + len {
                    return;
                }
            }
        }
    }

    struct Client {
        lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
        w: WriteHalf<DuplexStream>,
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
        /// The session store, in a temp directory of its own.
        store: Store,
    }

    impl Client {
        async fn start() -> Self {
            Self::start_calling("bash", json!({"command": "echo hi"})).await
        }

        async fn start_calling(tool: &'static str, args: Value) -> Self {
            static KEY: std::sync::Once = std::sync::Once::new();
            // SAFETY: set once, before any test thread reads this variable,
            // and no other code touches it.
            KEY.call_once(|| unsafe { std::env::set_var(KEY_ENV, "test-key") });
            let (base, _) = fake_openai_calling(tool, args).await;
            let ep = Endpoint {
                model: Some("fake-model".into()),
                api_key_env: Some(KEY_ENV.into()),
                ..Endpoint::new("fake", base, Protocol::Openai)
            };
            let rules = Rules::new(thor_core::permissions::default_rules(), None).unwrap();
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            let (sr, sw) = tokio::io::split(theirs);
            // No configured MCP servers: tests must not start the developer's own.
            let none: McpConfig = Arc::new(|_: &Path| mcp::Loaded::default());
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "thor-acp-store-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let store = Store::open(&dir).unwrap();
            let setup = Setup {
                http: thor_core::http_client(),
                endpoints: vec![ep.clone()],
                endpoint: ep,
                rules,
                mcp_config: none,
                compaction: Compaction::default(),
                store: store.clone(),
            };
            let server = tokio::spawn(serve_io(sr, sw, setup));
            let (cr, cw) = tokio::io::split(ours);
            Self {
                lines: BufReader::new(cr).lines(),
                w: cw,
                server,
                store,
            }
        }

        async fn send(&mut self, v: Value) {
            let mut line = v.to_string();
            line.push('\n');
            self.w.write_all(line.as_bytes()).await.unwrap();
        }

        async fn recv(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line())
                .await
                .expect("timed out waiting for the server")
                .unwrap()
                .expect("server closed the stream");
            serde_json::from_str(&line).unwrap()
        }

        /// Read messages until one matches; return those before it and the match.
        async fn recv_until(&mut self, pred: impl Fn(&Value) -> bool) -> (Vec<Value>, Value) {
            let mut before = Vec::new();
            loop {
                let m = self.recv().await;
                if pred(&m) {
                    return (before, m);
                }
                before.push(m);
            }
        }

        async fn new_session(&mut self, id: u64) -> String {
            let cwd = std::env::temp_dir().canonicalize().unwrap();
            self.send(json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}))
                .await;
            let (_, r) = self.recv_until(|m| m["id"] == id).await;
            r["result"]["sessionId"]
                .as_str()
                .expect("sessionId")
                .to_owned()
        }

        async fn prompt(&mut self, id: u64, sid: &str, text: &str) {
            self.send(json!({"jsonrpc":"2.0","id":id,"method":"session/prompt",
                "params":{"sessionId":sid,"prompt":[{"type":"text","text":text}]}}))
                .await;
        }

        async fn finish(mut self) {
            self.w.shutdown().await.unwrap();
            drop(self.w);
            // The server closes its side once stdin ends.
            while let Ok(Some(_)) = self.lines.next_line().await {}
            self.server.await.unwrap().unwrap();
            let _ = std::fs::remove_dir_all(self.store.dir());
        }
    }

    fn is_permission_request(m: &Value) -> bool {
        m["method"] == "session/request_permission"
    }

    fn updates<'a>(msgs: &'a [Value], kind: &str) -> Vec<&'a Value> {
        msgs.iter()
            .filter(|m| {
                m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == kind
            })
            .map(|m| &m["params"]["update"])
            .collect()
    }

    #[tokio::test]
    async fn prompt_turn_with_permission() {
        let mut c = Client::start().await;

        c.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}))
            .await;
        let r = c.recv().await;
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocolVersion"], 1);

        c.send(json!({"jsonrpc":"2.0","id":2,"method":"session/fork","params":{}}))
            .await;
        assert_eq!(c.recv().await["error"]["code"], METHOD_NOT_FOUND);

        c.send(json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"relative","mcpServers":[]}})).await;
        assert_eq!(c.recv().await["error"]["code"], INVALID_PARAMS);

        let sid = c.new_session(4).await;
        c.prompt(5, &sid, "say hi").await;

        let (before, ask) = c.recv_until(is_permission_request).await;
        let started = updates(&before, "tool_call");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["toolCallId"], "c1");
        assert_eq!(started[0]["kind"], "execute");
        assert_eq!(started[0]["status"], "in_progress");
        assert_eq!(ask["params"]["sessionId"], sid.as_str());
        assert_eq!(ask["params"]["toolCall"]["toolCallId"], "c1");

        // While that prompt waits on the client, other requests are still served.
        let other = c.new_session(6).await;
        assert_ne!(other, sid);

        c.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}))
            .await;
        let (before, done) = c.recv_until(|m| m["id"] == 5).await;
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
        let finished = updates(&before, "tool_call_update");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0]["status"], "completed");
        assert!(
            finished[0]["content"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("hi")
        );
        let text: String = updates(&before, "agent_message_chunk")
            .iter()
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(text, "done");

        // The session is in the shared store, with the turn's events.
        let saved = c.store.load(&sid).unwrap();
        assert_eq!(saved.session.interface, Interface::Acp);
        assert_eq!(saved.session.state, State::Idle);
        assert_eq!(saved.session.title, "say hi");
        let kinds: Vec<EventKind> = c
            .store
            .read_events(&sid)
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert!(
            matches!(&kinds[0], EventKind::UserMessage { text } if text == "say hi"),
            "{kinds:?}"
        );
        for want in [
            "tool_call",
            "permission_request",
            "permission_decision",
            "tool_result",
            "text_delta",
            "usage",
        ] {
            assert!(
                kinds
                    .iter()
                    .any(|k| serde_json::to_value(k).unwrap()["type"] == want),
                "no {want} in {kinds:?}"
            );
        }
        assert!(matches!(
            kinds.last(),
            Some(EventKind::TurnDone {
                stop_reason: StopReason::EndTurn
            })
        ));

        c.finish().await;
    }

    #[tokio::test]
    async fn loads_a_session_from_the_store() {
        let mut c = Client::start().await;
        // A session the terminal ran, written straight to the store.
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        let id = c.store.new_id();
        let mut meta = Meta::new(&id, "fake", "fake-model", &cwd, Interface::Cli);
        meta.title = "earlier".into();
        let history = vec![
            thor_core::provider::Message::user_text("earlier question"),
            thor_core::provider::Message {
                role: thor_core::provider::Role::Assistant,
                content: vec![thor_core::provider::Block::Text {
                    text: "earlier answer".into(),
                }],
            },
        ];
        let mut r = Recorder::open(&c.store, &id);
        for k in thor_core::store::events_from_history(&history) {
            r.record(k).unwrap();
        }
        c.store
            .save(&Saved {
                session: meta,
                history,
            })
            .unwrap();

        c.send(json!({"jsonrpc":"2.0","id":1,"method":"session/load","params":{"sessionId":"nope","cwd":cwd,"mcpServers":[]}}))
            .await;
        assert_eq!(c.recv().await["error"]["code"], INVALID_PARAMS);

        c.send(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":id,"cwd":cwd,"mcpServers":[]}}))
            .await;
        let (before, done) = c.recv_until(|m| m["id"] == 2).await;
        assert_eq!(done["result"], json!({}), "{done}");
        let user = updates(&before, "user_message_chunk");
        assert_eq!(user.len(), 1);
        assert_eq!(user[0]["content"]["text"], "earlier question");
        let agent = updates(&before, "agent_message_chunk");
        assert_eq!(agent.len(), 1);
        assert_eq!(agent[0]["content"]["text"], "earlier answer");
        assert!(
            before
                .iter()
                .all(|m| m["params"]["sessionId"] == id.as_str())
        );

        // Prompts continue it, appending to the same log.
        c.prompt(3, &id, "and more").await;
        let (_, ask) = c.recv_until(is_permission_request).await;
        c.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}))
            .await;
        let (_, done) = c.recv_until(|m| m["id"] == 3).await;
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
        let saved = c.store.load(&id).unwrap();
        assert_eq!(saved.session.interface, Interface::Acp);
        assert_eq!(
            saved.history[0],
            thor_core::provider::Message::user_text("earlier question")
        );
        let evs = c.store.read_events(&id);
        assert!(evs.windows(2).all(|w| w[1].seq == w[0].seq + 1));
        assert!(
            evs.iter()
                .any(|e| matches!(&e.kind, EventKind::UserMessage { text } if text == "and more"))
        );

        // Another device claims the session: this editor is cut off, and
        // its prompts are refused naming the new holder.
        let web = thor_core::lease::Holder::new("web-tab", Interface::Web, "web (Safari)");
        let (_web_lease, before) = c.store.claim(&id, web).unwrap();
        assert_eq!(before.unwrap().interface, Interface::Acp);
        tokio::time::sleep(thor_core::lease::POLL_EVERY * 3).await;
        c.prompt(4, &id, "blocked").await;
        let (_, busy) = c.recv_until(|m| m["id"] == 4).await;
        assert_eq!(busy["error"]["code"], INVALID_REQUEST);
        let msg = busy["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("web (Safari)") && msg.contains("session/load"),
            "{msg}"
        );
        // Nothing more was written by the cut-off editor.
        assert!(
            !c.store
                .read_events(&id)
                .iter()
                .any(|e| matches!(&e.kind, EventKind::UserMessage { text } if text == "blocked"))
        );

        // Loading again claims it back, with a note saying from whom.
        c.send(json!({"jsonrpc":"2.0","id":5,"method":"session/load","params":{"sessionId":id,"cwd":cwd,"mcpServers":[]}}))
            .await;
        let (before, done) = c.recv_until(|m| m["id"] == 5).await;
        assert_eq!(done["result"], json!({}), "{done}");
        let notes = updates(&before, "agent_message_chunk");
        assert!(
            notes.iter().any(|u| u["content"]["text"]
                .as_str()
                .unwrap()
                .contains("claimed from web (Safari)")),
            "{notes:?}"
        );
        assert_eq!(c.store.holder(&id).unwrap().interface, Interface::Acp);

        c.finish().await;
    }

    #[test]
    fn replays_tool_calls_and_joins_text() {
        let events = vec![
            EventKind::UserMessage { text: "q".into() },
            EventKind::TextDelta { text: "a".into() },
            EventKind::TextDelta { text: "b".into() },
            EventKind::ToolCall {
                call_id: "c1".into(),
                tool: "read".into(),
                summary: "x.rs".into(),
                input: json!({"path":"x.rs"}),
            },
            EventKind::ToolResult {
                call_id: "c1".into(),
                ok: true,
                summary: "ok".into(),
                output: "fn x".into(),
            },
            EventKind::ToolCall {
                call_id: "c2".into(),
                tool: "bash".into(),
                summary: "ls".into(),
                input: json!({}),
            },
            EventKind::TurnDone {
                stop_reason: StopReason::Stopped,
            },
        ];
        let u = replay_updates(events, Path::new("/w"));
        let kinds: Vec<&str> = u
            .iter()
            .map(|v| v["sessionUpdate"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user_message_chunk",
                "agent_message_chunk",
                "tool_call",
                "tool_call_update",
                "tool_call",
                "tool_call_update"
            ]
        );
        assert_eq!(u[1]["content"]["text"], "ab");
        assert_eq!(u[2]["locations"][0]["path"], "/w/x.rs");
        assert_eq!(u[5]["toolCallId"], "c2");
        assert_eq!(u[5]["status"], "failed");
    }

    #[test]
    fn parses_acp_mcp_servers() {
        let s = acp_mcp_servers(&json!([
            {"name": "fs", "command": "srv", "args": ["-v"], "env": [{"name": "K", "value": "v"}]},
            {"type": "http", "name": "web", "url": "https://x.test/mcp", "headers": [{"name": "A", "value": "b"}]},
            {"type": "sse", "name": "old", "url": "https://x.test/sse", "headers": []},
            {"command": "nameless"}
        ]));
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].config.command.as_deref(), Some("srv"));
        assert_eq!(s[0].config.args, ["-v"]);
        assert_eq!(s[0].config.env["K"], "v");
        assert_eq!(s[1].config.kind.as_deref(), Some("http"));
        assert_eq!(s[1].config.headers["A"], "b");
        assert!(s.iter().all(|e| e.source == mcp::Source::Client));
    }

    /// A stdio MCP server in sh with one tool, `hello`; it answers requests 1-3 in order.
    const SH_SERVER: &str = r#"
read line
printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}'
read line
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"sh","version":"0"}}}'
read line
read line
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"hello","description":"Say hello","inputSchema":{"type":"object"}}]}}'
read line
printf '{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"hello %s"}]}}\n' "$GREETING"
read line
"#;

    #[tokio::test]
    async fn session_mcp_servers_offer_tools() {
        let dir = std::env::temp_dir().join(format!("thor-acp-mcp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("server.sh");
        std::fs::write(&script, SH_SERVER).unwrap();

        let mut c = Client::start_calling("mcp__sh__hello", json!({})).await;
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        c.send(json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":cwd,"mcpServers":[
            {"name":"sh","command":"sh","args":[script],"env":[{"name":"GREETING","value":"world"}]},
            {"name":"broken","command":"/nonexistent/thor-mcp","args":[],"env":[]}
        ]}}))
        .await;
        let (_, r) = c.recv_until(|m| m["id"] == 1).await;
        let sid = r["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        c.prompt(2, &sid, "greet").await;
        // No rule covers MCP tools, so the client is asked.
        let (before, ask) = c.recv_until(is_permission_request).await;
        let started = updates(&before, "tool_call");
        assert_eq!(started[0]["kind"], "other");
        assert_eq!(ask["params"]["toolCall"]["toolCallId"], "c1");
        c.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}))
            .await;
        let (before, done) = c.recv_until(|m| m["id"] == 2).await;
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
        let finished = updates(&before, "tool_call_update");
        assert_eq!(finished[0]["status"], "completed", "{finished:?}");
        assert_eq!(finished[0]["content"][0]["content"]["text"], "hello world");

        c.finish().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn cancel_stops_the_turn() {
        let mut c = Client::start().await;
        let sid = c.new_session(1).await;
        c.prompt(2, &sid, "say hi").await;
        let (_, ask) = c.recv_until(is_permission_request).await;

        // A second prompt in the same session is refused while one runs.
        c.prompt(3, &sid, "again").await;
        let (_, busy) = c.recv_until(|m| m["id"] == 3).await;
        assert_eq!(busy["error"]["code"], INVALID_REQUEST);

        c.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
            .await;
        // As the spec requires, the client answers the pending ask with `cancelled`.
        c.send(
            json!({"jsonrpc":"2.0","id":ask["id"],"result":{"outcome":{"outcome":"cancelled"}}}),
        )
        .await;
        let (before, done) = c.recv_until(|m| m["id"] == 2).await;
        assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
        let finished = updates(&before, "tool_call_update");
        assert!(
            finished
                .iter()
                .any(|u| u["toolCallId"] == "c1" && u["status"] == "failed"),
            "{before:?}"
        );

        // The session is usable afterwards: the repaired history goes out and the turn ends.
        c.prompt(4, &sid, "and now?").await;
        let (_, done) = c.recv_until(|m| m["id"] == 4).await;
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");

        c.finish().await;
    }
}
