//! Model Context Protocol (MCP) client: start the servers the user
//! configured and offer their tools to the model as `mcp__<server>__<tool>`.
//!
//! Configuration uses the Claude Code `.mcp.json` format:
//!
//! ```json
//! { "mcpServers": {
//!     "fs":  { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
//!     "web": { "type": "http", "url": "https://example.com/mcp",
//!              "headers": { "Authorization": "Bearer ${WEB_TOKEN}" } }
//! } }
//! ```
//!
//! Sources, later ones winning on a name clash: `thor.toml`'s
//! `[mcp_servers.<name>]` tables (same keys), `~/.config/thor/mcp.json`, and
//! `<cwd>/.mcp.json`. A project file arrives with the repository, so its
//! servers start only after the user has trusted that exact file content
//! ([`Trust`]). `${VAR}` and `${VAR:-default}` are expanded from the
//! environment in `command`, `args`, `env`, `url` and `headers`.
//!
//! Transports: stdio (newline-delimited JSON-RPC on the child's stdin and
//! stdout) and streamable HTTP (JSON or SSE responses). The legacy HTTP+SSE
//! transport (`"type": "sse"`) is not supported.
//!
//! Sandbox: stdio servers are ordinary child processes and run outside the
//! `bash` sandbox, with the user's full privileges. They are programs the
//! user chose to run, like `thor` itself, so thor adds no
//! confinement of its own. Their tools are still subject to permission
//! rules: the subject is the full tool name and, with no matching rule, the
//! user is asked (see [`crate::permissions`]).

use crate::provider::ToolSpec;
use crate::sse::SseParser;
use crate::tools::Outcome;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

/// Prefix of every MCP tool name the model sees.
pub const PREFIX: &str = "mcp__";
/// Protocol version offered in `initialize`.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Offered when a server rejects [`PROTOCOL_VERSION`] outright.
const OLDEST_VERSION: &str = "2024-11-05";
/// Time for a server to start, initialize and list its tools.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Time for one `tools/call`.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// Tool names are cut to this length (the OpenAI limit; Anthropic allows 128).
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 2048;
/// Lines of a stdio server's stderr kept for error messages.
const STDERR_LINES: usize = 20;
/// Most `tools/list` pages read from one server.
const MAX_PAGES: usize = 100;

// ---------------------------------------------------------------------------
// Configuration

/// One server as written in `.mcp.json` or `[mcp_servers.<name>]`. Unknown
/// keys are ignored so files written for other clients still load.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ServerConfig {
    /// `stdio` (default when `command` is set) or `http` (default when only `url` is set).
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment for a stdio server; it also inherits thor's.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// A config with `${VAR}` expanded, ready to connect.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Spec {
    Stdio { command: String, args: Vec<String>, env: Vec<(String, String)> },
    Http { url: String, headers: Vec<(String, String)> },
}

impl ServerConfig {
    fn transport(&self) -> Result<&'static str, String> {
        let default = if self.command.is_none() && self.url.is_some() { "http" } else { "stdio" };
        match self.kind.as_deref().unwrap_or(default) {
            "stdio" => Ok("stdio"),
            "http" | "streamable-http" | "streamableHttp" => Ok("http"),
            "sse" => Err("the legacy SSE transport is not supported; use \"type\": \"http\"".into()),
            other => Err(format!("unknown server type `{other}`")),
        }
    }

    /// What the server runs or connects to, without env or header values.
    pub fn target(&self) -> String {
        let cmdline = || {
            std::iter::once(self.command.clone().unwrap_or_default())
                .chain(self.args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        match self.transport() {
            Ok("stdio") => cmdline(),
            _ => self.url.clone().unwrap_or_else(cmdline),
        }
    }

    fn resolve(&self, var: &dyn Fn(&str) -> Option<String>) -> Result<Spec, String> {
        let x = |s: &str| expand(s, var);
        let pairs = |m: &BTreeMap<String, String>| -> Result<Vec<(String, String)>, String> {
            m.iter().map(|(k, v)| Ok((k.clone(), x(v)?))).collect()
        };
        match self.transport()? {
            "http" => {
                let url = x(self.url.as_deref().ok_or("http server needs a `url`")?)?;
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(format!("url must start with http:// or https://: {url}"));
                }
                Ok(Spec::Http { url, headers: pairs(&self.headers)? })
            }
            _ => {
                let command = self.command.as_deref().filter(|c| !c.trim().is_empty());
                let command = x(command.ok_or("stdio server needs a `command`")?)?;
                let args = self.args.iter().map(|a| x(a)).collect::<Result<_, _>>()?;
                Ok(Spec::Stdio { command, args, env: pairs(&self.env)? })
            }
        }
    }
}

/// Expand `${VAR}` and `${VAR:-default}`. An unset variable without a
/// default is an error; text without `${` is returned as is.
fn expand(s: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        let Some(j) = rest[i..].find('}') else { break };
        out.push_str(&rest[..i]);
        let inner = &rest[i + 2..i + j];
        let (name, default) = match inner.split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (inner, None),
        };
        match (var(name).filter(|v| !v.is_empty()), default) {
            (Some(v), _) => out.push_str(&v),
            (None, Some(d)) => out.push_str(d),
            (None, None) => return Err(format!("environment variable `{name}` is not set")),
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Where a server's config came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// `[mcp_servers]` in `thor.toml` (shown as `operator`, for compatibility).
    Operator,
    /// `~/.config/thor/mcp.json`.
    User,
    /// `<cwd>/.mcp.json`.
    Project,
    /// An editor's ACP `session/new`.
    Client,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Operator => "operator",
            Source::User => "user",
            Source::Project => "project",
            Source::Client => "client",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEntry {
    pub name: String,
    pub source: Source,
    pub config: ServerConfig,
}

/// Servers in a `{"mcpServers": {...}}` file.
pub fn parse_file(text: &str) -> Result<BTreeMap<String, ServerConfig>, String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(rename = "mcpServers", default)]
        servers: BTreeMap<String, ServerConfig>,
    }
    serde_json::from_str::<File>(text).map(|f| f.servers).map_err(|e| e.to_string())
}

/// `~/.config/thor/mcp.json`.
pub fn user_path() -> Option<PathBuf> {
    crate::home_dir().map(|h| h.join(".config/thor/mcp.json"))
}

/// A project `.mcp.json` the user has not trusted yet; its servers were not loaded.
#[derive(Debug, Clone)]
pub struct Untrusted {
    pub path: PathBuf,
    pub content: String,
    pub servers: Vec<(String, String)>,
}

/// Every configured server for a session, merged by name.
#[derive(Debug, Default)]
pub struct Loaded {
    pub entries: Vec<ServerEntry>,
    /// Files that could not be read or parsed.
    pub problems: Vec<String>,
    pub untrusted: Option<Untrusted>,
}

impl Loaded {
    /// Add (or replace) servers by name, e.g. those an ACP client sent.
    pub fn add(&mut self, entries: impl IntoIterator<Item = ServerEntry>) {
        for e in entries {
            self.entries.retain(|x| x.name != e.name);
            self.entries.push(e);
        }
    }

    /// Load the servers of an untrusted project file after the user approved it.
    pub fn accept_untrusted(&mut self) {
        if let Some(u) = self.untrusted.take()
            && let Ok(servers) = parse_file(&u.content)
        {
            self.add(servers.into_iter().map(|(name, config)| ServerEntry { name, source: Source::Project, config }));
        }
    }
}

/// Gather servers from `thor.toml`, the user file and (when `cwd`
/// is given and the file is trusted) the project file.
pub fn load(operator: &BTreeMap<String, ServerConfig>, cwd: Option<&Path>, trust: &Trust) -> Loaded {
    let mut out = Loaded::default();
    out.add(operator.iter().map(|(n, c)| ServerEntry { name: n.clone(), source: Source::Operator, config: c.clone() }));
    let read = |path: &Path, out: &mut Loaded| -> Option<(String, BTreeMap<String, ServerConfig>)> {
        let text = std::fs::read_to_string(path).ok()?;
        match parse_file(&text) {
            Ok(s) => Some((text, s)),
            Err(e) => {
                out.problems.push(format!("{}: {e}", path.display()));
                None
            }
        }
    };
    if let Some(p) = user_path()
        && let Some((_, servers)) = read(&p, &mut out)
    {
        out.add(servers.into_iter().map(|(name, config)| ServerEntry { name, source: Source::User, config }));
    }
    if let Some(cwd) = cwd {
        let path = cwd.join(".mcp.json");
        if let Some((text, servers)) = read(&path, &mut out)
            && !servers.is_empty()
        {
            if trust.is_trusted(&path, &text) {
                out.add(servers.into_iter().map(|(name, config)| ServerEntry { name, source: Source::Project, config }));
            } else {
                let servers = servers.iter().map(|(n, c)| (n.clone(), c.target())).collect();
                out.untrusted = Some(Untrusted { path, content: text, servers });
            }
        }
    }
    out
}

/// Project `.mcp.json` files the user approved, by path, with the exact
/// content approved. Any change to a file asks again. Kept in
/// `~/.config/thor/mcp-trusted.json`.
#[derive(Debug, Default)]
pub struct Trust {
    path: Option<PathBuf>,
    files: BTreeMap<String, String>,
}

impl Trust {
    pub fn load_user() -> Self {
        Self::at(crate::home_dir().map(|h| h.join(".config/thor/mcp-trusted.json")))
    }

    /// Trust store at `path`; `None` keeps approvals in memory only.
    pub fn at(path: Option<PathBuf>) -> Self {
        let files = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { path, files }
    }

    fn key(file: &Path) -> String {
        std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf()).display().to_string()
    }

    pub fn is_trusted(&self, file: &Path, content: &str) -> bool {
        self.files.get(&Self::key(file)).is_some_and(|c| c == content)
    }

    /// Record approval of `file` with this content and save the store.
    pub fn trust(&mut self, file: &Path, content: &str) -> std::io::Result<()> {
        self.files.insert(Self::key(file), content.to_owned());
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(&self.files).map_err(std::io::Error::other)?;
        std::fs::write(path, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC transports

#[derive(Debug, Clone, PartialEq)]
enum Error {
    /// The server answered with a JSON-RPC error.
    Rpc { code: i64, message: String },
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Rpc { code, message } => write!(f, "{message} (JSON-RPC error {code})"),
            Error::Other(m) => f.write_str(m),
        }
    }
}

type Reply = Result<Value, Error>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A JSON-RPC response object as a [`Reply`].
fn reply_of(v: &Value) -> Reply {
    match v.get("error") {
        Some(e) => Err(Error::Rpc {
            code: e["code"].as_i64().unwrap_or(0),
            message: e["message"].as_str().unwrap_or("unknown error").to_owned(),
        }),
        None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
    }
}

/// The response to request `id` in a message or batch, if there is one.
fn find_response(v: &Value, id: u64) -> Option<Reply> {
    match v {
        Value::Array(items) => items.iter().find_map(|m| find_response(m, id)),
        Value::Object(m) if m.get("id").and_then(Value::as_u64) == Some(id) && !m.contains_key("method") => {
            Some(reply_of(v))
        }
        _ => None,
    }
}

#[derive(Default)]
struct Pending {
    waiting: HashMap<u64, oneshot::Sender<Reply>>,
    closed: bool,
}

type Writer = Arc<tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;

/// Newline-delimited JSON-RPC over a reader/writer pair (a child's stdout
/// and stdin, or an in-process pipe in tests).
struct Stdio {
    writer: Writer,
    pending: Arc<Mutex<Pending>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Killed when dropped.
    _child: Option<tokio::process::Child>,
}

impl Drop for Stdio {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

async fn write_line(w: &Writer, msg: &Value) -> std::io::Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    let mut w = w.lock().await;
    w.write_all(line.as_bytes()).await?;
    w.flush().await
}

impl Stdio {
    fn spawn(command: &str, args: &[String], env: &[(String, String)], cwd: Option<&Path>) -> Result<Self, String> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        // Own process group, so Ctrl-C in the terminal (which stops a turn)
        // does not also kill the servers.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| format!("could not start `{command}`: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("child pipes missing".into());
        };
        Ok(Self::from_io(stdout, stdin, Some(stderr), Some(child)))
    }

    fn from_io<R, W, E>(reader: R, writer: W, stderr: Option<E>, child: Option<tokio::process::Child>) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
        E: AsyncRead + Send + Unpin + 'static,
    {
        let writer: Writer = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let pending = Arc::new(Mutex::new(Pending::default()));
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let mut tasks = Vec::new();

        let (err_done_tx, err_done_rx) = oneshot::channel::<()>();
        if let Some(e) = stderr {
            let tail = tail.clone();
            tasks.push(tokio::spawn(async move {
                let mut lines = BufReader::new(e).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let mut t = lock(&tail);
                    if t.len() == STDERR_LINES {
                        t.pop_front();
                    }
                    t.push_back(l);
                }
                drop(err_done_tx);
            }));
        } else {
            drop(err_done_tx);
        }

        let (w, p) = (writer.clone(), pending.clone());
        tasks.push(tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                    match msg {
                        Value::Array(items) => {
                            for m in items {
                                Self::incoming(&w, &p, m).await;
                            }
                        }
                        m => Self::incoming(&w, &p, m).await,
                    }
                }
            }
            // Give the stderr reader a moment so error messages carry the server's last words.
            let _ = tokio::time::timeout(Duration::from_millis(500), err_done_rx).await;
            let mut p = lock(&p);
            p.closed = true;
            p.waiting.clear();
        }));

        Self { writer, pending, stderr: tail, tasks, _child: child }
    }

    /// Route a message from the server: responses to their waiters; requests
    /// get an answer (`ping`) or method-not-found; notifications are dropped.
    async fn incoming(w: &Writer, p: &Mutex<Pending>, msg: Value) {
        let id = msg.get("id").cloned();
        match (msg.get("method").and_then(Value::as_str), id) {
            (Some(method), Some(id)) => {
                let reply = if method == "ping" {
                    json!({"jsonrpc": "2.0", "id": id, "result": {}})
                } else {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}})
                };
                let _ = write_line(w, &reply).await;
            }
            (None, Some(Value::Number(n))) => {
                if let Some(tx) = n.as_u64().and_then(|n| lock(p).waiting.remove(&n)) {
                    let _ = tx.send(reply_of(&msg));
                }
            }
            _ => {}
        }
    }

    fn closed_error(&self) -> Error {
        let tail = lock(&self.stderr);
        if tail.is_empty() {
            Error::Other("server closed the connection".into())
        } else {
            let lines: Vec<&str> = tail.iter().map(String::as_str).collect();
            Error::Other(format!("server closed the connection; stderr: {}", lines.join("\n")))
        }
    }

    async fn request(&self, id: u64, msg: &Value) -> Reply {
        let (tx, rx) = oneshot::channel();
        {
            let mut p = lock(&self.pending);
            if p.closed {
                return Err(self.closed_error());
            }
            p.waiting.insert(id, tx);
        }
        // Forget the waiter if this future is dropped (a stopped turn or a timeout).
        struct Forget<'a>(&'a Mutex<Pending>, u64);
        impl Drop for Forget<'_> {
            fn drop(&mut self) {
                lock(self.0).waiting.remove(&self.1);
            }
        }
        let _forget = Forget(&self.pending, id);
        if write_line(&self.writer, msg).await.is_err() {
            // The reader sees the end of output soon; wait so the error carries stderr.
            let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
            return Err(self.closed_error());
        }
        rx.await.unwrap_or_else(|_| Err(self.closed_error()))
    }

    async fn notify(&self, msg: &Value) -> Result<(), Error> {
        write_line(&self.writer, msg).await.map_err(|_| self.closed_error())
    }
}

/// Streamable HTTP: one POST per message; the response is JSON or an SSE stream.
struct Http {
    client: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    session: Mutex<Option<String>>,
    version: Mutex<Option<String>>,
}

impl Http {
    async fn post(&self, msg: &Value, id: Option<u64>) -> Reply {
        let mut req = self
            .client
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(msg.to_string());
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(s) = lock(&self.session).clone() {
            req = req.header("mcp-session-id", s);
        }
        if let Some(v) = lock(&self.version).clone() {
            req = req.header("mcp-protocol-version", v);
        }
        let resp = req.send().await.map_err(|e| Error::Other(format!("{}: {e}", self.url)))?;
        if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *lock(&self.session) = Some(s.to_owned());
        }
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Other(format!("HTTP {status}: {}", crate::truncate(body.trim(), 300))));
        }
        let Some(id) = id else { return Ok(Value::Null) };
        let sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.to_ascii_lowercase().starts_with("text/event-stream"));
        if sse {
            let mut stream = resp.bytes_stream();
            let mut parser = SseParser::default();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| Error::Other(format!("{}: {e}", self.url)))?;
                for ev in parser.push(&chunk) {
                    if let Ok(v) = serde_json::from_str::<Value>(&ev.data)
                        && let Some(r) = find_response(&v, id)
                    {
                        return r;
                    }
                }
            }
            Err(Error::Other("event stream ended without a response".into()))
        } else {
            let v: Value = resp.json().await.map_err(|e| Error::Other(format!("bad JSON response: {e}")))?;
            find_response(&v, id).unwrap_or_else(|| Err(Error::Other("response did not answer the request".into())))
        }
    }
}

enum Transport {
    Stdio(Stdio),
    Http(Http),
}

struct Conn {
    transport: Transport,
    next_id: AtomicU64,
}

impl Conn {
    fn new(transport: Transport) -> Self {
        Self { transport, next_id: AtomicU64::new(1) }
    }

    async fn request(&self, method: &str, params: Value) -> Reply {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        match &self.transport {
            Transport::Stdio(s) => s.request(id, &msg).await,
            Transport::Http(h) => h.post(&msg, Some(id)).await,
        }
    }

    async fn notify(&self, method: &str) -> Result<(), Error> {
        let msg = json!({"jsonrpc": "2.0", "method": method});
        match &self.transport {
            Transport::Stdio(s) => s.notify(&msg).await,
            Transport::Http(h) => h.post(&msg, None).await.map(|_| ()),
        }
    }
}

// ---------------------------------------------------------------------------
// Servers and tools

/// A tool as the model sees it.
#[derive(Debug, Clone)]
struct Tool {
    /// The server's name for it.
    name: String,
    /// `mcp__<server>__<tool>`.
    exposed: String,
    description: String,
    schema: Value,
}

struct Connected {
    conn: Conn,
    version: String,
    info: Value,
    tools: Vec<Tool>,
}

struct Server {
    name: String,
    source: Source,
    transport: &'static str,
    target: String,
    state: Result<Connected, String>,
}

/// Status of one server, for `thor mcp list` and `GET /api/mcp`.
#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub name: String,
    pub source: Source,
    /// `stdio` or `http`; empty when the config is invalid.
    pub transport: &'static str,
    /// Command line or URL.
    pub target: String,
    pub ok: bool,
    pub error: Option<String>,
    pub protocol_version: Option<String>,
    /// The server's `serverInfo` (name, version).
    pub server_info: Option<Value>,
    pub tools: Vec<ToolStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolStatus {
    /// Name the model calls, `mcp__<server>__<tool>`.
    pub name: String,
    /// The server's own name for the tool.
    pub tool: String,
    pub description: String,
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

/// `mcp__<server>__<tool>`, with characters providers reject replaced by
/// `_` and cut to 64 characters.
pub fn tool_name(server: &str, tool: &str) -> String {
    format!("{PREFIX}{}__{}", sanitize(server), sanitize(tool)).chars().take(MAX_NAME).collect()
}

/// [`ToolSpec`] wants `&'static str`; intern names and descriptions so a
/// long-running process holds each distinct string once.
fn intern(s: &str) -> &'static str {
    static SET: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut set = lock(SET.get_or_init(Default::default));
    if let Some(&x) = set.get(s) {
        return x;
    }
    let x: &'static str = Box::leak(s.to_owned().into_boxed_str());
    set.insert(x);
    x
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_owned() } else { format!("{}…", s.chars().take(max - 1).collect::<String>()) }
}

fn first_line(s: &str) -> String {
    cut(s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim(), 120)
}

/// Initialize, falling back to the oldest version if the server rejects
/// ours. A server answering with a version we do not know is accepted:
/// `tools/list` and `tools/call` are the same in every released version.
async fn handshake(conn: &Conn) -> Result<(String, Value, bool), Error> {
    let params = |v: &str| {
        json!({
            "protocolVersion": v,
            "capabilities": {},
            "clientInfo": {"name": "thor", "version": env!("CARGO_PKG_VERSION")},
        })
    };
    let r = match conn.request("initialize", params(PROTOCOL_VERSION)).await {
        Err(Error::Rpc { .. }) => conn.request("initialize", params(OLDEST_VERSION)).await?,
        r => r?,
    };
    let version = r["protocolVersion"].as_str().unwrap_or(OLDEST_VERSION).to_owned();
    if let Transport::Http(h) = &conn.transport {
        *lock(&h.version) = Some(version.clone());
    }
    conn.notify("notifications/initialized").await?;
    let has_tools = r["capabilities"].get("tools").is_some();
    Ok((version, r.get("serverInfo").cloned().unwrap_or(Value::Null), has_tools))
}

async fn list_tools(conn: &Conn, server: &str) -> Result<Vec<Tool>, Error> {
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let params = match &cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let r = conn.request("tools/list", params).await?;
        for t in r["tools"].as_array().into_iter().flatten() {
            let Some(name) = t["name"].as_str() else { continue };
            let schema = match t.get("inputSchema") {
                Some(s) if s.is_object() => s.clone(),
                _ => json!({"type": "object"}),
            };
            let description = match t["description"].as_str().map(str::trim) {
                Some(d) if !d.is_empty() => cut(d, MAX_DESCRIPTION),
                _ => format!("Tool `{name}` from MCP server `{server}`."),
            };
            tools.push(Tool { name: name.to_owned(), exposed: tool_name(server, name), description, schema });
        }
        cursor = r["nextCursor"].as_str().filter(|c| !c.is_empty()).map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    Ok(tools)
}

async fn establish(name: &str, conn: Conn) -> Result<Connected, String> {
    let (version, info, has_tools) = handshake(&conn).await.map_err(|e| format!("initialize: {e}"))?;
    let tools = if has_tools { list_tools(&conn, name).await.map_err(|e| format!("tools/list: {e}"))? } else { Vec::new() };
    Ok(Connected { conn, version, info, tools })
}

/// How [`McpClients::start`] connects.
#[derive(Clone)]
pub struct StartOptions {
    pub http: reqwest::Client,
    /// Working directory for stdio servers. Default: thor's own.
    pub cwd: Option<PathBuf>,
    pub timeout: Duration,
}

impl StartOptions {
    pub fn new(http: reqwest::Client, cwd: Option<PathBuf>) -> Self {
        Self { http, cwd, timeout: START_TIMEOUT }
    }
}

async fn start_one(entry: ServerEntry, opts: &StartOptions) -> Server {
    let transport = entry.config.transport().unwrap_or("");
    let target = entry.config.target();
    let connect = async {
        let spec = entry.config.resolve(&|k| std::env::var(k).ok())?;
        let conn = match spec {
            Spec::Stdio { command, args, env } => {
                Conn::new(Transport::Stdio(Stdio::spawn(&command, &args, &env, opts.cwd.as_deref())?))
            }
            Spec::Http { url, headers } => Conn::new(Transport::Http(Http {
                client: opts.http.clone(),
                url,
                headers,
                session: Mutex::new(None),
                version: Mutex::new(None),
            })),
        };
        establish(&entry.name, conn).await
    };
    let state = match tokio::time::timeout(opts.timeout, connect).await {
        Ok(r) => r,
        Err(_) => Err(format!("did not start within {}s", opts.timeout.as_secs())),
    };
    Server { name: entry.name, source: entry.source, transport, target, state }
}

/// The running MCP servers of a session (or of the whole daemon), and the
/// tools they offer. Servers that failed to start are kept with their error.
#[derive(Default)]
pub struct McpClients {
    servers: Vec<Server>,
    /// Exposed tool name -> (server index, tool index).
    tools: HashMap<String, (usize, usize)>,
    /// Tools left out because their exposed name was already taken.
    pub warnings: Vec<String>,
}

impl McpClients {
    /// Start every server concurrently. Never fails: a server that cannot
    /// start is reported by [`status`](Self::status) and offers no tools.
    pub async fn start(entries: Vec<ServerEntry>, opts: &StartOptions) -> Self {
        let servers = futures::future::join_all(entries.into_iter().map(|e| start_one(e, opts))).await;
        Self::from_servers(servers)
    }

    fn from_servers(servers: Vec<Server>) -> Self {
        let mut tools = HashMap::new();
        let mut warnings = Vec::new();
        for (si, s) in servers.iter().enumerate() {
            let Ok(c) = &s.state else { continue };
            for (ti, t) in c.tools.iter().enumerate() {
                if tools.contains_key(&t.exposed) {
                    warnings.push(format!("MCP server `{}`: tool `{}` skipped; `{}` is taken", s.name, t.name, t.exposed));
                } else {
                    tools.insert(t.exposed.clone(), (si, ti));
                }
            }
        }
        Self { servers, tools, warnings }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Tool specs for the model, in server order.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut out = Vec::new();
        for (si, s) in self.servers.iter().enumerate() {
            let Ok(c) = &s.state else { continue };
            for (ti, t) in c.tools.iter().enumerate() {
                if self.tools.get(&t.exposed) == Some(&(si, ti)) {
                    out.push(ToolSpec {
                        name: intern(&t.exposed),
                        description: intern(&t.description),
                        schema: t.schema.clone(),
                    });
                }
            }
        }
        out
    }

    pub fn status(&self) -> Vec<ServerStatus> {
        self.servers
            .iter()
            .map(|s| {
                let (error, version, info, tools) = match &s.state {
                    Ok(c) => (
                        None,
                        Some(c.version.clone()),
                        Some(c.info.clone()),
                        c.tools
                            .iter()
                            .map(|t| ToolStatus {
                                name: t.exposed.clone(),
                                tool: t.name.clone(),
                                description: t.description.clone(),
                            })
                            .collect(),
                    ),
                    Err(e) => (Some(e.clone()), None, None, Vec::new()),
                };
                ServerStatus {
                    name: s.name.clone(),
                    source: s.source,
                    transport: s.transport,
                    target: s.target.clone(),
                    ok: error.is_none(),
                    error,
                    protocol_version: version,
                    server_info: info,
                    tools,
                }
            })
            .collect()
    }

    /// Call `mcp__<server>__<tool>` with the model's input.
    pub async fn call(&self, tool: &str, input: &Value) -> Outcome {
        let Some(&(si, ti)) = self.tools.get(tool) else {
            return failed(format!("unknown tool `{tool}`"));
        };
        let server = &self.servers[si];
        let Ok(c) = &server.state else { return failed(format!("MCP server `{}` is not running", server.name)) };
        let args = if input.is_object() { input.clone() } else { json!({}) };
        let call = c.conn.request("tools/call", json!({"name": c.tools[ti].name, "arguments": args}));
        match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Err(_) => failed(format!("MCP server `{}`: no reply within {}s", server.name, CALL_TIMEOUT.as_secs())),
            Ok(Err(e)) => failed(format!("MCP server `{}`: {e}", server.name)),
            Ok(Ok(r)) => outcome_of(&r),
        }
    }
}

fn failed(msg: String) -> Outcome {
    Outcome { ok: false, summary: first_line(&msg), output: msg }
}

/// A `tools/call` result as an [`Outcome`]. Text is passed through; other
/// content becomes a one-line placeholder (text resources keep their text).
fn outcome_of(r: &Value) -> Outcome {
    let mut parts: Vec<String> = Vec::new();
    for c in r["content"].as_array().into_iter().flatten() {
        let s = |k: &str| c[k].as_str().unwrap_or_default();
        match s("type") {
            "text" => parts.push(s("text").to_owned()),
            kind @ ("image" | "audio") => {
                parts.push(format!("[{kind}: {}, {} bytes not shown]", c["mimeType"].as_str().unwrap_or("?"), s("data").len() / 4 * 3))
            }
            "resource" => {
                let res = &c["resource"];
                let uri = res["uri"].as_str().unwrap_or("?");
                match res["text"].as_str() {
                    Some(t) => parts.push(format!("[resource: {uri}]\n{t}")),
                    None => parts.push(format!("[resource: {uri}, {} not shown]", res["mimeType"].as_str().unwrap_or("binary"))),
                }
            }
            "resource_link" => parts.push(format!("[resource link: {}]", s("uri"))),
            other => parts.push(format!("[{} content not shown]", if other.is_empty() { "unknown" } else { other })),
        }
    }
    if parts.is_empty()
        && let Some(sc) = r.get("structuredContent")
    {
        parts.push(sc.to_string());
    }
    let output = parts.join("\n");
    let ok = r["isError"].as_bool() != Some(true);
    let summary = match (ok, first_line(&output)) {
        (true, l) if l.is_empty() => "(no output)".to_owned(),
        (false, l) if l.is_empty() => "error".to_owned(),
        (_, l) => l,
    };
    Outcome { ok, summary, output }
}

/// Run an `mcp__` tool for the agent; output is cut like other tools'.
pub async fn run(mcp: Option<&McpClients>, tool: &str, input: &Value) -> Outcome {
    let mut o = match mcp {
        Some(m) => m.call(tool, input).await,
        None => failed(format!("unknown tool `{tool}`")),
    };
    o.output = crate::truncate(&o.output, crate::tools::MODEL_OUTPUT_MAX);
    o
}

/// Compact JSON of a call's arguments for tool rows; empty for `{}`.
pub fn args_summary(input: &Value) -> String {
    match input {
        Value::Object(m) if m.is_empty() => String::new(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    // --- configuration ------------------------------------------------------

    #[test]
    fn parses_claude_code_format() {
        let s = parse_file(
            r#"{"mcpServers": {
                "fs": {"command": "npx", "args": ["-y", "server-fs"], "env": {"A": "1"}, "alwaysAllow": []},
                "web": {"type": "http", "url": "https://x.test/mcp", "headers": {"Authorization": "Bearer t"}},
                "bare": {"url": "http://127.0.0.1:1/mcp"},
                "old": {"type": "sse", "url": "https://x.test/sse"}
            }}"#,
        )
        .unwrap();
        assert_eq!(s["fs"].transport(), Ok("stdio"));
        assert_eq!(s["fs"].target(), "npx -y server-fs");
        assert_eq!(s["web"].transport(), Ok("http"));
        assert_eq!(s["bare"].transport(), Ok("http"));
        assert!(s["old"].transport().unwrap_err().contains("not supported"));
        assert_eq!(s["old"].target(), "https://x.test/sse");
        assert_eq!(s["web"].target(), "https://x.test/mcp");
        assert!(parse_file("{").is_err());
        assert!(parse_file("{}").unwrap().is_empty());
    }

    #[test]
    fn expands_variables() {
        let var = |k: &str| (k == "HOME_X").then(|| "/h".to_owned());
        assert_eq!(expand("${HOME_X}/a:${NOPE:-d}", &var).unwrap(), "/h/a:d");
        assert_eq!(expand("plain $x ${unclosed", &var).unwrap(), "plain $x ${unclosed");
        assert!(expand("${NOPE}", &var).unwrap_err().contains("NOPE"));
        let c = ServerConfig {
            command: Some("${HOME_X}/bin/srv".into()),
            env: [("K".to_owned(), "${NOPE:-v}".to_owned())].into(),
            ..Default::default()
        };
        assert_eq!(
            c.resolve(&var).unwrap(),
            Spec::Stdio { command: "/h/bin/srv".into(), args: vec![], env: vec![("K".into(), "v".into())] }
        );
        assert!(ServerConfig::default().resolve(&var).unwrap_err().contains("command"));
        let bad = ServerConfig { kind: Some("http".into()), url: Some("ftp://x".into()), ..Default::default() };
        assert!(bad.resolve(&var).is_err());
    }

    #[test]
    fn names_are_sanitized_and_cut() {
        assert_eq!(tool_name("fs", "read_file"), "mcp__fs__read_file");
        assert_eq!(tool_name("my server.v2", "a/b"), "mcp__my_server_v2__a_b");
        assert_eq!(tool_name("s", &"x".repeat(100)).len(), 64);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "thor-mcp-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn project_file_needs_trust() {
        let d = temp_dir("trust");
        let file = d.join(".mcp.json");
        let text = r#"{"mcpServers":{"p":{"command":"echo"},"o":{"command":"proj"}}}"#;
        std::fs::write(&file, text).unwrap();
        let operator: BTreeMap<String, ServerConfig> =
            [("o".to_owned(), ServerConfig { command: Some("op".into()), ..Default::default() })].into();

        let mut trust = Trust::at(Some(d.join("trusted.json")));
        let l = load(&operator, Some(&d), &trust);
        assert!(l.entries.iter().all(|e| e.source != Source::Project));
        let u = l.untrusted.as_ref().unwrap();
        assert_eq!(u.servers, vec![("o".to_owned(), "proj".to_owned()), ("p".to_owned(), "echo".to_owned())]);

        trust.trust(&file, text).unwrap();
        let reread = Trust::at(Some(d.join("trusted.json")));
        let l = load(&operator, Some(&d), &reread);
        assert!(l.untrusted.is_none());
        let o = l.entries.iter().find(|e| e.name == "o").unwrap();
        assert_eq!((o.source, o.config.command.as_deref()), (Source::Project, Some("proj")));

        // Any change asks again.
        std::fs::write(&file, text.replace("echo", "rm")).unwrap();
        assert!(load(&operator, Some(&d), &reread).untrusted.is_some());

        let mut l = load(&operator, Some(&d), &Trust::default());
        l.accept_untrusted();
        assert!(l.entries.iter().any(|e| e.name == "p" && e.source == Source::Project));
        std::fs::remove_dir_all(&d).unwrap();
    }

    // --- an in-process fake server ------------------------------------------

    /// Behaviour of [`fake_server`].
    #[derive(Clone, Copy, Default)]
    struct Fake {
        /// Reject the current protocol version, accept the oldest.
        old_only: bool,
        /// Ping the client before answering `tools/list`.
        ping_first: bool,
    }

    /// A fake MCP server speaking over an in-process pipe. Tools: `echo`
    /// (page 1), `fail` and `picture` (page 2, behind a cursor).
    fn fake_server(fake: Fake) -> Conn {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client);
        tokio::spawn(serve_fake(server, fake));
        Conn::new(Transport::Stdio(Stdio::from_io(cr, cw, None::<DuplexStream>, None)))
    }

    async fn serve_fake(io: DuplexStream, fake: Fake) {
        let (r, mut w) = tokio::io::split(io);
        let mut lines = BufReader::new(r).lines();
        let mut initialized = false;
        while let Ok(Some(line)) = lines.next_line().await {
            let m: Value = serde_json::from_str(&line).unwrap();
            let id = m["id"].clone();
            let result = match m["method"].as_str() {
                Some("initialize") => {
                    let v = m["params"]["protocolVersion"].as_str().unwrap();
                    if fake.old_only && v != OLDEST_VERSION {
                        Err((-32602, "Unsupported protocol version"))
                    } else {
                        Ok(json!({"protocolVersion": v, "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}))
                    }
                }
                Some("notifications/initialized") => {
                    initialized = true;
                    continue;
                }
                Some("tools/list") if !initialized => Err((-32600, "not initialized")),
                Some("tools/list") => {
                    if fake.ping_first {
                        let ping = json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"});
                        w.write_all(format!("{ping}\n").as_bytes()).await.unwrap();
                        let pong: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                        assert_eq!(pong, json!({"jsonrpc": "2.0", "id": "srv-1", "result": {}}));
                    }
                    match m["params"]["cursor"].as_str() {
                        None => Ok(json!({"tools": [{"name": "echo", "description": "Echo text",
                            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}],
                            "nextCursor": "p2"})),
                        Some("p2") => Ok(json!({"tools": [{"name": "fail"}, {"name": "picture", "description": "Draw"}]})),
                        Some(_) => Err((-32602, "bad cursor")),
                    }
                }
                Some("tools/call") => match m["params"]["name"].as_str() {
                    Some("echo") => Ok(json!({"content": [{"type": "text", "text": m["params"]["arguments"]["text"]}]})),
                    Some("fail") => Ok(json!({"content": [{"type": "text", "text": "boom"}], "isError": true})),
                    Some("picture") => Ok(json!({"content": [
                        {"type": "text", "text": "here"},
                        {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                        {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "inside"}},
                        {"type": "resource", "resource": {"uri": "file:///b.bin", "blob": "AA==", "mimeType": "application/zip"}}
                    ]})),
                    _ => Err((-32602, "unknown tool")),
                },
                _ => Err((-32601, "method not found")),
            };
            let reply = match result {
                Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                Err((code, msg)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}}),
            };
            w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        }
    }

    async fn connect(fake: Fake) -> McpClients {
        let state = establish("fake", fake_server(fake)).await;
        McpClients::from_servers(vec![Server {
            name: "fake".into(),
            source: Source::User,
            transport: "stdio",
            target: "fake".into(),
            state,
        }])
    }

    #[tokio::test]
    async fn initializes_and_lists_all_pages() {
        let m = connect(Fake { ping_first: true, ..Default::default() }).await;
        let st = &m.status()[0];
        assert!(st.ok, "{:?}", st.error);
        assert_eq!(st.protocol_version.as_deref(), Some(PROTOCOL_VERSION));
        assert_eq!(st.server_info.as_ref().unwrap()["name"], "fake");
        let names: Vec<&str> = m.specs().iter().map(|s| s.name).collect();
        assert_eq!(names, ["mcp__fake__echo", "mcp__fake__fail", "mcp__fake__picture"]);
        let specs = m.specs();
        assert_eq!(specs[0].schema["properties"]["text"]["type"], "string");
        assert_eq!(specs[1].schema, json!({"type": "object"}));
        assert!(specs[1].description.contains("fail"));
    }

    #[tokio::test]
    async fn falls_back_to_the_oldest_version() {
        let m = connect(Fake { old_only: true, ..Default::default() }).await;
        assert_eq!(m.status()[0].protocol_version.as_deref(), Some(OLDEST_VERSION));
        assert_eq!(m.specs().len(), 3);
    }

    #[tokio::test]
    async fn calls_tools() {
        let m = connect(Fake::default()).await;
        let o = run(Some(&m), "mcp__fake__echo", &json!({"text": "hi there"})).await;
        assert_eq!(o, Outcome { ok: true, summary: "hi there".into(), output: "hi there".into() });

        let o = m.call("mcp__fake__fail", &json!({})).await;
        assert!(!o.ok);
        assert_eq!(o.output, "boom");

        let o = m.call("mcp__fake__picture", &Value::Null).await;
        assert!(o.ok);
        assert_eq!(
            o.output,
            "here\n[image: image/png, 3 bytes not shown]\n[resource: file:///a.txt]\ninside\n[resource: file:///b.bin, application/zip not shown]"
        );

        let o = m.call("mcp__fake__nope", &json!({})).await;
        assert!(!o.ok && o.output.contains("unknown tool"));
        let o = run(None, "mcp__fake__echo", &json!({})).await;
        assert!(!o.ok);
    }

    #[tokio::test]
    async fn rpc_errors_fail_the_call() {
        let m = connect(Fake::default()).await;
        // A tool the server does not know (listed under another name here).
        let (si, _) = m.tools["mcp__fake__echo"];
        let Ok(c) = &m.servers[si].state else { panic!() };
        let r = c.conn.request("tools/call", json!({"name": "missing", "arguments": {}})).await;
        assert_eq!(r, Err(Error::Rpc { code: -32602, message: "unknown tool".into() }));
    }

    #[tokio::test]
    async fn a_closed_server_fails_calls() {
        let (client, server) = tokio::io::duplex(1024);
        let (cr, cw) = tokio::io::split(client);
        let conn = Conn::new(Transport::Stdio(Stdio::from_io(cr, cw, None::<DuplexStream>, None)));
        drop(server);
        let r = conn.request("initialize", json!({})).await;
        assert!(matches!(r, Err(Error::Other(m)) if m.contains("closed")));
    }

    // --- real processes -----------------------------------------------------

    fn opts() -> StartOptions {
        StartOptions { http: crate::http_client(), cwd: None, timeout: Duration::from_secs(10) }
    }

    fn stdio(name: &str, command: &str, args: &[&str], env: &[(&str, &str)]) -> ServerEntry {
        ServerEntry {
            name: name.into(),
            source: Source::Operator,
            config: ServerConfig {
                command: Some(command.into()),
                args: args.iter().map(|a| a.to_string()).collect(),
                env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                ..Default::default()
            },
        }
    }

    /// A stdio server written in sh: it answers requests 1-3 in order.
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
    async fn starts_stdio_processes_and_reports_failures() {
        let d = temp_dir("sh");
        let script = d.join("server.sh");
        std::fs::write(&script, SH_SERVER).unwrap();
        let script = script.to_str().unwrap();
        let m = McpClients::start(
            vec![
                stdio("sh", "sh", &[script], &[("GREETING", "${THOR_TEST_MCP_UNSET:-world}")]),
                stdio("missing", "/nonexistent/thor-mcp-server", &[], &[]),
                stdio("dies", "sh", &["-c", "echo 'no config found' >&2; exit 3"], &[]),
                stdio("silent", "sh", &["-c", "sleep 30"], &[]),
            ],
            &StartOptions { timeout: Duration::from_secs(2), ..opts() },
        )
        .await;
        let st = m.status();
        assert!(st[0].ok, "{:?}", st[0].error);
        assert_eq!(st[0].tools[0].name, "mcp__sh__hello");
        assert!(st[1].error.as_deref().unwrap().contains("could not start `/nonexistent/thor-mcp-server`"));
        let dies = st[2].error.as_deref().unwrap();
        assert!(dies.contains("initialize") && dies.contains("no config found"), "{dies}");
        assert!(st[3].error.as_deref().unwrap().contains("did not start within 2s"));
        assert_eq!(m.specs().len(), 1);

        let o = m.call("mcp__sh__hello", &json!({})).await;
        assert_eq!(o.output, "hello world");
        std::fs::remove_dir_all(&d).unwrap();
    }

    // --- streamable HTTP ----------------------------------------------------

    /// A fake streamable-HTTP server: JSON for `initialize` and `tools/call`,
    /// SSE for `tools/list`, 202 for notifications. Requires the session id
    /// it handed out on every later request.
    async fn http_server() -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let (head, body) = read_request(&mut sock).await;
                    let m: Value = serde_json::from_str(&body).unwrap();
                    let has_session = head.contains("mcp-session-id: s-1");
                    let versioned = head.contains("mcp-protocol-version: 2025-06-18");
                    let (status, ctype, extra, payload) = match m["method"].as_str() {
                        Some("initialize") => (200, "application/json", "Mcp-Session-Id: s-1\r\n", json!({"jsonrpc":"2.0","id":m["id"],
                            "result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"web"}}}).to_string()),
                        _ if !(has_session && versioned) => (400, "text/plain", "", "missing session or version".into()),
                        Some("notifications/initialized") => (202, "text/plain", "", String::new()),
                        Some("tools/list") => (200, "text/event-stream", "", format!(
                            ": comment\n\nevent: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                            json!({"jsonrpc":"2.0","method":"notifications/message","params":{}}),
                            json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":[{"name":"search","inputSchema":{"type":"object"}}]}}))),
                        _ => (200, "application/json", "", json!({"jsonrpc":"2.0","id":m["id"],
                            "result":{"content":[{"type":"text","text":format!("found {}", m["params"]["arguments"]["q"])}]}}).to_string()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                });
            }
        });
        format!("http://{addr}/mcp")
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> (String, String) {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = sock.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(i) = text.find("\r\n\r\n") {
                let head = text[..i].to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
                if buf.len() >= i + 4 + len {
                    return (head, text[i + 4..i + 4 + len].to_owned());
                }
            }
            if n == 0 {
                panic!("connection closed mid-request");
            }
        }
    }

    #[tokio::test]
    async fn speaks_streamable_http() {
        let url = http_server().await;
        let entry = ServerEntry {
            name: "web".into(),
            source: Source::Client,
            config: ServerConfig { url: Some(url), headers: [("X-Key".into(), "k".into())].into(), ..Default::default() },
        };
        let m = McpClients::start(vec![entry], &opts()).await;
        let st = &m.status()[0];
        assert!(st.ok, "{:?}", st.error);
        assert_eq!(st.transport, "http");
        assert_eq!(st.tools[0].name, "mcp__web__search");
        let o = m.call("mcp__web__search", &json!({"q": "rust"})).await;
        assert_eq!(o.output, "found \"rust\"");
    }
}
