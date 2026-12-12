//! `thor acp`: an Agent Client Protocol server, as used by editors such as
//! Zed to drive a coding agent. See <https://agentclientprotocol.com>.
//!
//! Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout. Stdout carries
//! protocol messages only; logs go to stderr.
//!
//! Supported: `initialize`, `authenticate` (no-op, no methods advertised),
//! `session/new`, `session/prompt`, and the `session/cancel` notification.
//! The agent sends `session/update` notifications and asks the client
//! `session/request_permission`. Sessions run concurrently: each prompt runs
//! in its own task, and client responses are routed back by id.
//!
//! MCP: each session starts its own servers: those in `session/new`
//! `mcpServers` (stdio, and `http` as advertised) plus the configured ones
//! (operator, `~/.config/thor/mcp.json`, and a trusted `<cwd>/.mcp.json`;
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
use thor_core::mcp::{self, McpClients, ServerConfig, ServerEntry};
use thor_core::permissions::Rules;
use thor_core::reqwest;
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
    eprintln!("thor acp: endpoint {} (model {})", ep.name, ep.model());
    let operator = cfg.mcp_servers.clone();
    let mcp_config: McpConfig = Arc::new(move |cwd| mcp::load(&operator, Some(cwd), &mcp::Trust::load_user()));
    serve_io(tokio::io::stdin(), tokio::io::stdout(), thor_core::http_client(), ep, rules, mcp_config, cfg.compaction).await
}

/// Speak ACP over any reader/writer pair. Returns when `reader` reaches EOF;
/// prompts still running then are stopped.
pub async fn serve_io<R, W>(
    reader: R,
    writer: W,
    http: reqwest::Client,
    endpoint: Endpoint,
    rules: Rules,
    mcp_config: McpConfig,
    compaction: Compaction,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(write_loop(writer, rx));
    let server = Arc::new(Server {
        out: tx,
        http,
        endpoint,
        rules,
        mcp_config,
        compaction,
        pending: Mutex::default(),
        next_id: AtomicU64::new(0),
        sessions: Mutex::default(),
        next_session: AtomicU64::new(1),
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
    // Dropping the last sender ends the writer once it has flushed everything.
    drop(server);
    let write_result = writer_task.await?;
    read_result?;
    write_result?;
    Ok(())
}

/// Write each message as one line. Compact `serde_json` output never
/// contains a raw newline (newlines inside strings are escaped).
async fn write_loop<W: AsyncWrite + Unpin>(mut w: W, mut rx: mpsc::UnboundedReceiver<Value>) -> std::io::Result<()> {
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
        Self { code, message: message.into() }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }
}

fn response(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}}),
    }
}

/// One incoming line, sorted by JSON-RPC message type.
#[derive(Debug, PartialEq)]
enum Incoming {
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
    /// A reply to one of our requests; `Err` carries the `error` object.
    Response { id: Value, result: Result<Value, Value> },
    Invalid,
}

fn classify(msg: &Value) -> Incoming {
    if !msg.is_object() {
        return Incoming::Invalid;
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match (msg.get("method").and_then(Value::as_str), msg.get("id").cloned()) {
        (Some(m), Some(id)) => Incoming::Request { id, method: m.to_owned(), params },
        (Some(m), None) => Incoming::Notification { method: m.to_owned(), params },
        (None, Some(id)) => match (msg.get("result"), msg.get("error")) {
            (Some(r), _) => Incoming::Response { id, result: Ok(r.clone()) },
            (None, Some(e)) => Incoming::Response { id, result: Err(e.clone()) },
            (None, None) => Incoming::Invalid,
        },
        (None, None) => Incoming::Invalid,
    }
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": false,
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
    let blocks = prompt.as_array().ok_or_else(|| RpcError::invalid_params("prompt must be an array"))?;
    let mut text = String::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => text.push_str(b["text"].as_str().unwrap_or_default()),
            Some("resource_link") => text.push_str(b["uri"].as_str().unwrap_or_default()),
            other => eprintln!("thor acp: ignoring prompt block of type {}", other.unwrap_or("?")),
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
            .filter_map(|p| Some((p["name"].as_str()?.to_owned(), p["value"].as_str()?.to_owned())))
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
                args: s["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect(),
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
        out.push(ServerEntry { name: name.to_owned(), source: mcp::Source::Client, config });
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

/// ACP tool kind (used for icons) for a thor tool name.
fn tool_kind(tool: &str) -> &'static str {
    match tool {
        "read" => "read",
        "write" | "edit" => "edit",
        "glob" | "grep" => "search",
        "bash" => "execute",
        _ => "other",
    }
}

/// Files a call touches, as absolute paths, for clients that follow along.
fn tool_locations(tool: &str, input: &Value, cwd: &Path) -> Vec<Value> {
    match (tool, input["path"].as_str()) {
        ("read" | "write" | "edit", Some(p)) => vec![json!({"path": cwd.join(p)})],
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
    format!("\n\n[context compacted ({strategy}): {before_tokens} tokens → {after_messages} messages]\n\n")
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
    rules: Rules,
    mcp_config: McpConfig,
    compaction: Compaction,
    /// Our requests to the client awaiting a reply, by JSON-RPC id.
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, Value>>>>,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    next_session: AtomicU64,
}

struct Session {
    agent: Arc<tokio::sync::Mutex<Agent>>,
    /// Set while a prompt runs; firing it stops the turn.
    cancel: Mutex<Option<oneshot::Sender<()>>>,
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
                self.send(response(Value::Null, Err(RpcError::new(PARSE_ERROR, format!("parse error: {e}")))));
                return;
            }
        };
        match classify(&msg) {
            Incoming::Request { id, method, params } => self.request(id, &method, &params, turns),
            Incoming::Notification { method, params } => self.notification(&method, &params),
            Incoming::Response { id, result } => self.client_reply(&id, result),
            Incoming::Invalid => {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                self.send(response(id, Err(RpcError::new(INVALID_REQUEST, "invalid request"))));
            }
        }
    }

    fn request(self: &Arc<Self>, id: Value, method: &str, params: &Value, turns: &mut JoinSet<()>) {
        let result = match method {
            "initialize" => {
                let theirs = params["protocolVersion"].as_u64();
                if theirs != Some(PROTOCOL_VERSION) {
                    eprintln!("thor acp: client asked for protocol {theirs:?}; offering {PROTOCOL_VERSION}");
                }
                Ok(initialize_result())
            }
            "authenticate" => Ok(json!({})),
            "session/new" => match self.prepare_session(params) {
                Ok((cwd, servers)) if servers.is_empty() => Ok(self.add_session(cwd, None)),
                Ok((cwd, servers)) => {
                    // Starting servers can take a while; reply from a task.
                    let server = self.clone();
                    turns.spawn(async move {
                        let opts = mcp::StartOptions::new(server.http.clone(), Some(cwd.clone()));
                        let clients = McpClients::start(servers, &opts).await;
                        for s in clients.status() {
                            match &s.error {
                                None => eprintln!("thor acp: mcp {} · {} tools", s.name, s.tools.len()),
                                Some(e) => eprintln!("thor acp: mcp {} · error: {e}", s.name),
                            }
                        }
                        for w in &clients.warnings {
                            eprintln!("thor acp: mcp: {w}");
                        }
                        let result = server.add_session(cwd, Some(Arc::new(clients)));
                        server.send(response(id, Ok(result)));
                    });
                    return;
                }
                Err(e) => Err(e),
            },
            "session/prompt" => match self.start_prompt(id.clone(), params, turns) {
                Ok(()) => return, // the turn task replies
                Err(e) => Err(e),
            },
            _ => Err(RpcError::new(METHOD_NOT_FOUND, format!("method not found: {method}"))),
        };
        self.send(response(id, result));
    }

    /// Check `session/new` and gather the MCP servers it should start.
    fn prepare_session(&self, params: &Value) -> Result<(PathBuf, Vec<ServerEntry>), RpcError> {
        let cwd = params["cwd"].as_str().ok_or_else(|| RpcError::invalid_params("cwd is required"))?;
        let cwd = PathBuf::from(cwd);
        if !cwd.is_absolute() {
            return Err(RpcError::invalid_params("cwd must be an absolute path"));
        }
        if !cwd.is_dir() {
            return Err(RpcError::invalid_params(format!("cwd is not a directory: {}", cwd.display())));
        }
        let mut loaded = (self.mcp_config)(&cwd);
        for p in &loaded.problems {
            eprintln!("thor acp: mcp: {p}");
        }
        if let Some(u) = &loaded.untrusted {
            eprintln!("thor acp: mcp: {} is not trusted; skipped (run `thor mcp trust` there)", u.path.display());
        }
        loaded.add(acp_mcp_servers(&params["mcpServers"]));
        Ok((cwd, loaded.entries))
    }

    fn add_session(&self, cwd: PathBuf, mcp: Option<Arc<McpClients>>) -> Value {
        let id = format!("sess_{}", self.next_session.fetch_add(1, Ordering::Relaxed));
        let mut agent = Agent::new(self.http.clone(), self.endpoint.clone(), cwd, self.rules.clone());
        agent.session_id = id.clone();
        agent.mcp = mcp;
        agent.compaction = self.compaction;
        let session = Session { agent: Arc::new(tokio::sync::Mutex::new(agent)), cancel: Mutex::new(None) };
        lock(&self.sessions).insert(id.clone(), Arc::new(session));
        json!({"sessionId": id})
    }

    fn session(&self, params: &Value) -> Result<(String, Arc<Session>), RpcError> {
        let sid = params["sessionId"].as_str().ok_or_else(|| RpcError::invalid_params("sessionId is required"))?;
        let session = lock(&self.sessions)
            .get(sid)
            .cloned()
            .ok_or_else(|| RpcError::invalid_params(format!("unknown session: {sid}")))?;
        Ok((sid.to_owned(), session))
    }

    /// Check the prompt and start its turn in a task, which sends the reply.
    fn start_prompt(self: &Arc<Self>, id: Value, params: &Value, turns: &mut JoinSet<()>) -> Result<(), RpcError> {
        let (sid, session) = self.session(params)?;
        let text = prompt_text(&params["prompt"])?;
        let mut agent = session
            .agent
            .clone()
            .try_lock_owned()
            .map_err(|_| RpcError::new(INVALID_REQUEST, "a prompt is already running in this session"))?;
        // Installed before the task starts, so a cancel that follows at once is not lost.
        let (cancel_tx, cancel_rx) = oneshot::channel();
        *lock(&session.cancel) = Some(cancel_tx);
        let server = self.clone();
        turns.spawn(async move {
            let cwd = agent.cwd.clone();
            let mut host = AcpHost::new(server.clone(), sid, cwd);
            let result = run_turn(&mut agent, &text, &mut host, cancel_rx).await;
            // Clear while the agent is still locked, so a newer prompt's sender is never taken.
            lock(&session.cancel).take();
            drop(agent);
            server.send(response(id, result));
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
        rx.await.unwrap_or_else(|_| Err(json!({"code": INTERNAL_ERROR, "message": "no reply"})))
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
) -> Result<Value, RpcError> {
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
    Ok(json!({"stopReason": stop_reason(stop)}))
}

/// Turns agent events into `session/update` notifications and permission
/// asks into `session/request_permission` requests.
struct AcpHost {
    server: Arc<Server>,
    session_id: String,
    cwd: PathBuf,
    /// Tool calls started and not yet finished.
    open: Vec<String>,
    /// Tool call id for each permission request id.
    asks: HashMap<String, String>,
    /// Description of each `task` call, by call id.
    tasks: HashMap<String, String>,
}

impl AcpHost {
    fn new(server: Arc<Server>, session_id: String, cwd: PathBuf) -> Self {
        Self { server, session_id, cwd, open: Vec::new(), asks: HashMap::new(), tasks: HashMap::new() }
    }

    fn fail_open_calls(&mut self, why: &str) {
        for call_id in std::mem::take(&mut self.open) {
            self.server.notify_update(&self.session_id, tool_call_finished(&call_id, false, why));
        }
    }
}

impl Host for AcpHost {
    fn emit(&mut self, ev: EventKind) {
        let update = match ev {
            EventKind::TextDelta { text } => text_chunk(&text),
            EventKind::ToolCall { call_id, tool, summary, input } => {
                if tool == thor_core::subagent::TOOL {
                    self.tasks.insert(call_id.clone(), summary.clone());
                }
                self.open.push(call_id.clone());
                tool_call_started(&call_id, &tool, &summary, &input, &self.cwd)
            }
            EventKind::ToolResult { call_id, ok, output, .. } => {
                self.open.retain(|c| *c != call_id);
                tool_call_finished(&call_id, ok, &output)
            }
            EventKind::PermissionRequest { request_id, call_id, .. } => {
                self.asks.insert(request_id, call_id);
                return;
            }
            EventKind::Error { message } => {
                eprintln!("thor acp: {}: {message}", self.session_id);
                return;
            }
            EventKind::Compacted { before_tokens, after_messages, strategy } => {
                text_chunk(&compacted_note(before_tokens, after_messages, &strategy))
            }
            // A subagent's tool calls appear as tool calls of their own, with
            // ids `<task call>/<child call>` (the id its permission asks use).
            EventKind::Subagent { call_id: task, event } => match *event {
                EventKind::ToolCall { call_id, tool, summary, input } => {
                    let id = format!("{task}/{call_id}");
                    let label = self.tasks.get(&task).map(String::as_str).unwrap_or(thor_core::subagent::TOOL);
                    self.open.push(id.clone());
                    tool_call_started(&id, &tool, &format!("[{label}] {summary}"), &input, &self.cwd)
                }
                EventKind::ToolResult { call_id, ok, output, .. } => {
                    let id = format!("{task}/{call_id}");
                    self.open.retain(|c| *c != id);
                    tool_call_finished(&id, ok, &output)
                }
                EventKind::Error { message } => {
                    eprintln!("thor acp: {}: subagent {task}: {message}", self.session_id);
                    return;
                }
                _ => return,
            },
            _ => return,
        };
        self.server.notify_update(&self.session_id, update);
    }

    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision> {
        let call_id = self.asks.remove(&ask.request_id).unwrap_or_else(|| ask.request_id.clone());
        let params = permission_params(&self.session_id, &call_id, &ask);
        Box::pin(async move {
            match self.server.call_client("session/request_permission", params).await {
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
            classify(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}})),
            Incoming::Request { id: json!(1), method: "initialize".into(), params: json!({"protocolVersion":1}) }
        );
        assert_eq!(
            classify(&json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})),
            Incoming::Notification { method: "session/cancel".into(), params: json!({"sessionId":"s"}) }
        );
        assert_eq!(
            classify(&json!({"jsonrpc":"2.0","id":"a","result":{}})),
            Incoming::Response { id: json!("a"), result: Ok(json!({})) }
        );
        assert_eq!(
            classify(&json!({"jsonrpc":"2.0","id":4,"error":{"code":-1}})),
            Incoming::Response { id: json!(4), result: Err(json!({"code":-1})) }
        );
        assert_eq!(classify(&json!([1])), Incoming::Invalid);
        assert_eq!(classify(&json!({"id":1})), Incoming::Invalid);
    }

    #[test]
    fn builds_responses() {
        assert_eq!(response(json!(1), Ok(json!({}))), json!({"jsonrpc":"2.0","id":1,"result":{}}));
        assert_eq!(
            response(json!("x"), Err(RpcError::new(METHOD_NOT_FOUND, "nope"))),
            json!({"jsonrpc":"2.0","id":"x","error":{"code":-32601,"message":"nope"}})
        );
    }

    #[test]
    fn initialize_advertises_no_load_or_auth() {
        let r = initialize_result();
        assert_eq!(r["protocolVersion"], 1);
        assert_eq!(r["agentCapabilities"]["loadSession"], false);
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
        assert_eq!(tool_kind("mystery"), "other");
        assert_eq!(stop_reason(StopReason::EndTurn), "end_turn");
        assert_eq!(stop_reason(StopReason::MaxTurns), "max_turn_requests");
        assert_eq!(stop_reason(StopReason::Stopped), "cancelled");
    }

    #[test]
    fn builds_tool_updates() {
        let u = tool_call_started("c1", "edit", "edit src/a.rs", &json!({"path":"src/a.rs"}), Path::new("/w"));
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
        assert_eq!(text_chunk("hi"), json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}));
        assert_eq!(compacted_note(1200, 4, "summary"), "\n\n[context compacted (summary): 1200 tokens → 4 messages]\n\n");
    }

    #[test]
    fn maps_permission_outcomes() {
        let ask = Ask { request_id: "p1".into(), tool: "bash".into(), summary: "ls".into(), always_pattern: "bash(ls *)".into() };
        let p = permission_params("s1", "c1", &ask);
        assert_eq!(p["toolCall"]["toolCallId"], "c1");
        let kinds: Vec<_> = p["options"].as_array().unwrap().iter().map(|o| o["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["allow_once", "allow_always", "reject_once"]);

        let sel = |id: &str| json!({"outcome":{"outcome":"selected","optionId":id}});
        assert_eq!(decision_from_outcome(&sel("allow_once")), Decision::AllowOnce);
        assert_eq!(decision_from_outcome(&sel("allow_always")), Decision::AllowAlways);
        assert_eq!(decision_from_outcome(&sel("reject_once")), Decision::Deny);
        assert_eq!(decision_from_outcome(&sel("something_else")), Decision::Deny);
        assert_eq!(decision_from_outcome(&json!({"outcome":{"outcome":"cancelled"}})), Decision::Deny);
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
        assert_eq!(String::from_utf8(buf).unwrap(), "{\"a\":\"line1\\nline2\"}\n{\"b\":2}\n");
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
                let Ok((mut sock, _)) = listener.accept().await else { return };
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
                    let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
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
            let server = tokio::spawn(serve_io(sr, sw, thor_core::http_client(), ep, rules, none, Compaction::default()));
            let (cr, cw) = tokio::io::split(ours);
            Self { lines: BufReader::new(cr).lines(), w: cw, server }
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
            r["result"]["sessionId"].as_str().expect("sessionId").to_owned()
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
        }
    }

    fn is_permission_request(m: &Value) -> bool {
        m["method"] == "session/request_permission"
    }

    fn updates<'a>(msgs: &'a [Value], kind: &str) -> Vec<&'a Value> {
        msgs.iter()
            .filter(|m| m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == kind)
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

        c.send(json!({"jsonrpc":"2.0","id":2,"method":"session/fork","params":{}})).await;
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
        assert!(finished[0]["content"][0]["content"]["text"].as_str().unwrap().contains("hi"));
        let text: String = updates(&before, "agent_message_chunk")
            .iter()
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(text, "done");

        c.finish().await;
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
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"sh","version":"0"}}}'
read line
read line
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"hello","description":"Say hello","inputSchema":{"type":"object"}}]}}'
read line
printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"hello %s"}]}}\n' "$GREETING"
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
        let sid = r["result"]["sessionId"].as_str().expect("sessionId").to_owned();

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

        c.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}})).await;
        // As the spec requires, the client answers the pending ask with `cancelled`.
        c.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"outcome":{"outcome":"cancelled"}}})).await;
        let (before, done) = c.recv_until(|m| m["id"] == 2).await;
        assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
        let finished = updates(&before, "tool_call_update");
        assert!(finished.iter().any(|u| u["toolCallId"] == "c1" && u["status"] == "failed"), "{before:?}");

        // The session is usable afterwards: the repaired history goes out and the turn ends.
        c.prompt(4, &sid, "and now?").await;
        let (_, done) = c.recv_until(|m| m["id"] == 4).await;
        assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");

        c.finish().await;
    }
}
