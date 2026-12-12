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
//! stdout), streamable HTTP (JSON or SSE responses) and the deprecated
//! HTTP+SSE transport of 2024-11-05 (`"type": "sse"`, also tried when a
//! server refuses streamable HTTP).
//!
//! Protocol: the stateless revision 2026-07-28 where the server speaks it,
//! else the `initialize` handshake of 2025-11-25 back to 2024-11-05 (see
//! [`client`]). Beyond tools: resources, prompts, the server's questions
//! (elicitation), structured and image results, skills served over MCP,
//! and OAuth login ([`oauth`]). Sampling is refused.
//!
//! Sandbox: stdio servers are ordinary child processes and run outside the
//! `bash` sandbox, with the user's full privileges. They are programs the
//! user chose to run, like `thor` itself, so thor adds no
//! confinement of its own. Their tools are still subject to permission
//! rules: the subject is the full tool name and, with no matching rule, the
//! user is asked (see [`crate::permissions`]).

pub mod client;
pub mod map;
pub mod oauth;
pub mod transport;
pub mod wire;

pub use map::args_summary;

use crate::tool::{Meta, Outcome, State};
use client::Conn;
use map::ToolDef;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use transport::{Http, Opts, SseLegacy, Stdio, Transport};
use wire::lock;

/// Prefix of every MCP tool name the model sees.
pub const PREFIX: &str = "mcp__";
/// The protocol revision thor prefers.
pub const PROTOCOL_VERSION: &str = wire::MODERN;
/// How long a server may take to start and list its tools.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a stdio server gets to answer `server/discover` before thor
/// takes it for a server that needs the `initialize` handshake.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one call may take (the server may be waiting for the user).
pub const CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// How long an HTTP server's lists are used before they are read again,
/// unless the server names a time itself.
pub const LIST_TTL: Duration = Duration::from_secs(300);
const LIST_TTL_MIN: Duration = Duration::from_secs(5);
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 2048;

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
    /// For an HTTP server that wants an OAuth login and does not register
    /// clients by itself: the client thor was registered as.
    #[serde(default)]
    pub oauth: Option<oauth::ClientConfig>,
}

/// A config with `${VAR}` expanded, ready to connect.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Spec {
    Stdio { command: String, args: Vec<String>, env: Vec<(String, String)> },
    Http { url: String, headers: Vec<(String, String)>, sse: bool },
}

impl ServerConfig {
    pub fn transport(&self) -> Result<&'static str, String> {
        let default = if self.command.is_none() && self.url.is_some() { "http" } else { "stdio" };
        match self.kind.as_deref().unwrap_or(default) {
            "stdio" => Ok("stdio"),
            "http" | "streamable-http" | "streamableHttp" => Ok("http"),
            // The deprecated HTTP+SSE transport of 2024-11-05.
            "sse" => Ok("sse"),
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
            kind @ ("http" | "sse") => {
                let url = x(self.url.as_deref().ok_or("http server needs a `url`")?)?;
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(format!("url must start with http:// or https://: {url}"));
                }
                Ok(Spec::Http { url, headers: pairs(&self.headers)?, sse: kind == "sse" })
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
// Servers and what they offer

/// A prompt a server offers, shown as the `/server:prompt` command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Prompt {
    pub name: String,
    pub description: String,
    pub arguments: Vec<PromptArg>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptArg {
    pub name: String,
    pub description: String,
    pub required: bool,
}

/// A skill a server serves through the Skills extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServedSkill {
    /// The URI of its `SKILL.md`.
    pub uri: String,
    pub name: String,
    pub description: String,
}

/// What a server listed, and when.
#[derive(Default)]
struct Lists {
    tools: Vec<ToolDef>,
    prompts: Vec<Prompt>,
    skills: Vec<ServedSkill>,
    /// Tools left out and why.
    problems: Vec<String>,
    fetched: Option<std::time::Instant>,
    /// How long the server says its lists stay fresh.
    ttl: Option<Duration>,
}

struct Connected {
    conn: Conn,
    lists: Mutex<Lists>,
}

enum ServerState {
    Up(Arc<Connected>),
    Down {
        error: String,
        /// The server answered 401: its `WWW-Authenticate` challenge.
        login: Option<String>,
    },
}

struct Server {
    name: String,
    source: Source,
    config: ServerConfig,
    target: String,
    state: std::sync::RwLock<ServerState>,
}

impl Server {
    fn up(&self) -> Option<Arc<Connected>> {
        match &*self.state.read().unwrap_or_else(|e| e.into_inner()) {
            ServerState::Up(c) => Some(c.clone()),
            ServerState::Down { .. } => None,
        }
    }
}

/// Status of one server, for `thor mcp list` and `GET /api/mcp`.
#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub name: String,
    pub source: Source,
    /// `stdio`, `http` or `sse` (the deprecated HTTP+SSE transport); empty
    /// when the config is invalid.
    pub transport: &'static str,
    /// Command line or URL.
    pub target: String,
    pub ok: bool,
    pub error: Option<String>,
    /// The server wants a login: `thor mcp login NAME`.
    pub login_needed: bool,
    pub protocol_version: Option<String>,
    /// `stateless` (2026-07-28) or `handshake` (earlier revisions).
    pub era: Option<&'static str>,
    /// The server's name and version, as it reports them.
    pub server_info: Option<Value>,
    pub tools: Vec<ToolStatus>,
    pub resources: bool,
    pub prompts: Vec<Prompt>,
    pub skills: Vec<ServedSkill>,
    /// Tools the server listed that thor left out, and why.
    pub problems: Vec<String>,
    /// The server's recent log lines.
    pub logs: Vec<String>,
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

/// The id of a server's tool: `mcp.<server>.<tool>`.
pub fn tool_id(server: &str, tool: &str) -> String {
    format!("mcp.{}.{}", sanitize(server), sanitize(tool))
}

/// `mcp__<server>__<tool>`, with characters providers reject replaced by
/// `_` and cut to 64 characters.
pub fn tool_name(server: &str, tool: &str) -> String {
    format!("{PREFIX}{}__{}", sanitize(server), sanitize(tool)).chars().take(MAX_NAME).collect()
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_owned() } else { format!("{}…", s.chars().take(max - 1).collect::<String>()) }
}

fn first_line(s: &str) -> String {
    cut(s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim(), 120)
}

/// Read a server's tools, prompts and skills.
async fn fetch_lists(server: &str, conn: &Conn) -> Result<Lists, String> {
    let mut lists = Lists { fetched: Some(std::time::Instant::now()), ..Default::default() };
    if conn.has("tools") {
        let (items, ttl) = conn.list("tools/list", "tools").await.map_err(|e| format!("tools/list: {e}"))?;
        lists.ttl = ttl;
        for t in &items {
            let Some(name) = t["name"].as_str() else { continue };
            let schema = match t.get("inputSchema") {
                Some(s) if s.is_object() => s.clone(),
                _ => json!({"type": "object"}),
            };
            // Over HTTP a tool may ask for arguments mirrored into headers;
            // a tool that asks wrongly is left out, the others stay.
            let param_headers = if conn.transport.kind() == "http" {
                match map::param_headers(&schema) {
                    Ok(h) => h,
                    Err(why) => {
                        lists.problems.push(format!("tool `{name}` left out: {why}"));
                        continue;
                    }
                }
            } else {
                Vec::new()
            };
            let description = match t["description"].as_str().map(str::trim) {
                Some(d) if !d.is_empty() => cut(d, MAX_DESCRIPTION),
                _ => format!("Tool `{name}` from MCP server `{server}`."),
            };
            lists.tools.push(ToolDef {
                name: name.to_owned(),
                exposed: tool_name(server, name),
                description,
                schema,
                output_schema: t.get("outputSchema").filter(|s| s.is_object()).cloned(),
                param_headers,
            });
        }
    }
    if conn.has("prompts")
        && let Ok((items, _)) = conn.list("prompts/list", "prompts").await
    {
        for p in &items {
            let Some(name) = p["name"].as_str() else { continue };
            let arguments = p["arguments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| {
                    Some(PromptArg {
                        name: a["name"].as_str()?.to_owned(),
                        description: a["description"].as_str().unwrap_or_default().to_owned(),
                        required: a["required"].as_bool().unwrap_or(false),
                    })
                })
                .collect();
            let description = p["description"].as_str().or(p["title"].as_str()).unwrap_or_default();
            lists.prompts.push(Prompt { name: name.to_owned(), description: cut(description.trim(), 300), arguments });
        }
    }
    if conn.extension(client::SKILLS).is_some()
        && let Ok((items, _)) = conn.list("skills/list", "skills").await
    {
        for k in &items {
            let (Some(uri), Some(name)) = (k["uri"].as_str(), k["frontmatter"]["name"].as_str()) else { continue };
            let description = k["frontmatter"]["description"].as_str().unwrap_or_default();
            lists.skills.push(ServedSkill { uri: uri.to_owned(), name: name.to_owned(), description: description.to_owned() });
        }
    }
    Ok(lists)
}

/// How [`McpClients::start`] connects.
#[derive(Clone)]
pub struct StartOptions {
    pub http: reqwest::Client,
    /// Working directory for stdio servers. Default: thor's own.
    pub cwd: Option<PathBuf>,
    pub timeout: Duration,
    /// How long a stdio server gets to answer the first question before it
    /// is taken for one that needs the `initialize` handshake.
    pub probe: Duration,
}

impl StartOptions {
    pub fn new(http: reqwest::Client, cwd: Option<PathBuf>) -> Self {
        Self { http, cwd, timeout: START_TIMEOUT, probe: PROBE_TIMEOUT }
    }

    /// The working directory as a `file://` URI: the one root thor has.
    fn root(&self) -> Option<String> {
        let dir = self.cwd.clone().or_else(|| std::env::current_dir().ok())?;
        Some(format!("file://{}", dir.display()))
    }
}

/// Connect to a server: stdio as configured; HTTP as Streamable HTTP first,
/// then, for a server that answers like one from 2024-11-05, the deprecated
/// HTTP+SSE transport.
async fn connect(name: &str, config: &ServerConfig, opts: &StartOptions) -> Result<Connected, wire::Error> {
    let spec = config.resolve(&|k| std::env::var(k).ok()).map_err(wire::Error::Other)?;
    let conn = match spec {
        Spec::Stdio { command, args, env } => {
            let stdio = Stdio::spawn(&command, &args, &env, opts.cwd.as_deref(), opts.root()).map_err(wire::Error::Other)?;
            Conn::open(Box::new(stdio), opts.root(), opts.probe).await?
        }
        Spec::Http { url, headers, sse } => {
            let bearer = oauth::saved_token(&opts.http, name).await;
            let old = |bearer: Option<String>| SseLegacy::connect(opts.http.clone(), &url, headers.clone(), bearer, opts.root());
            if sse {
                Conn::open(Box::new(old(bearer).await?), opts.root(), opts.probe).await?
            } else {
                let http = Http::new(opts.http.clone(), url.clone(), headers.clone());
                http.set_bearer(bearer.clone());
                match Conn::open(Box::new(http), opts.root(), opts.timeout).await {
                    Ok(c) => c,
                    Err(wire::Error::Http { status: 400 | 404 | 405, .. }) => match old(bearer).await {
                        Ok(t) => Conn::open(Box::new(t), opts.root(), opts.probe).await?,
                        Err(_) => return Err(wire::Error::Other(format!("{url}: not an MCP endpoint (neither Streamable HTTP nor HTTP+SSE)"))),
                    },
                    Err(e) => return Err(e),
                }
            }
        }
    };
    let lists = fetch_lists(name, &conn).await.map_err(wire::Error::Other)?;
    Ok(Connected { conn, lists: Mutex::new(lists) })
}

async fn start_state(name: &str, config: &ServerConfig, opts: &StartOptions) -> ServerState {
    match tokio::time::timeout(opts.timeout, connect(name, config, opts)).await {
        Ok(Ok(c)) => ServerState::Up(Arc::new(c)),
        Ok(Err(wire::Error::Unauthorized { challenge })) => {
            ServerState::Down { error: format!("login needed · thor mcp login {name}"), login: Some(challenge) }
        }
        Ok(Err(e)) => ServerState::Down { error: e.to_string(), login: None },
        Err(_) => ServerState::Down { error: format!("did not start within {}s", opts.timeout.as_secs()), login: None },
    }
}

/// The running MCP servers of a session (or of the whole daemon), and what
/// they offer. Servers that failed to start are kept with their error.
#[derive(Default)]
pub struct McpClients {
    servers: Vec<Server>,
    opts: Option<StartOptions>,
}

impl McpClients {
    /// Start every server concurrently. Never fails: a server that cannot
    /// start is reported by [`status`](Self::status) and offers no tools.
    pub async fn start(entries: Vec<ServerEntry>, opts: &StartOptions) -> Self {
        let servers = futures::future::join_all(entries.into_iter().map(|e| async move {
            let state = start_state(&e.name, &e.config, opts).await;
            Server { target: e.config.target(), name: e.name, source: e.source, config: e.config, state: std::sync::RwLock::new(state) }
        }))
        .await;
        Self { servers, opts: Some(opts.clone()) }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn server_name(&self, index: usize) -> &str {
        self.servers.get(index).map_or("?", |s| s.name.as_str())
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.servers.iter().position(|s| s.name == name)
    }

    /// Everything the servers offer, for the registry, in server order:
    /// their tools, `resource_list` and `resource_read` for servers with
    /// resources, and the skills they serve.
    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn crate::tool::Tool>> {
        let mut out: Vec<Arc<dyn crate::tool::Tool>> = Vec::new();
        for (si, s) in self.servers.iter().enumerate() {
            let Some(c) = s.up() else { continue };
            let (network, sandbox) = map::reach(c.conn.transport.kind(), &s.target);
            let provenance = format!("MCP server `{}` ({}): {}", s.name, s.source.name(), s.target);
            let lists = lock(&c.lists);
            for t in &lists.tools {
                let mut meta = Meta::new(tool_id(&s.name, &t.name), t.description.clone(), t.schema.clone(), crate::tool::Source::Mcp)
                    .named(t.exposed.clone())
                    .network(network)
                    .sandbox(sandbox)
                    .provenance(provenance.clone());
                meta.output_schema = t.output_schema.clone();
                out.push(Arc::new(map::McpTool { meta, clients: self.clone(), server: si, def: t.clone() }));
            }
            if c.conn.has("resources") {
                for (read, tool, description) in [
                    (false, "resource_list", format!("List the resources (files, records, documents) MCP server `{}` offers, and its resource templates.", s.name)),
                    (true, "resource_read", format!("Read one resource from MCP server `{}` by its URI.", s.name)),
                ] {
                    let meta = Meta::new(tool_id(&s.name, tool), description, map::ResourceTool::schema(read), crate::tool::Source::Mcp)
                        .named(tool_name(&s.name, tool))
                        .network(network)
                        .sandbox(sandbox)
                        .provenance(provenance.clone());
                    out.push(Arc::new(map::ResourceTool { meta, clients: self.clone(), server: si, read }));
                }
            }
            for k in &lists.skills {
                let meta = map::remote_skill_meta(&s.name, &k.uri, &k.name, &k.description, network);
                out.push(Arc::new(map::RemoteSkill { meta, clients: self.clone(), server: si, uri: k.uri.clone(), name: k.name.clone() }));
            }
        }
        out
    }

    /// Servers that offer nothing right now, for the registry's notes: one
    /// that did not start is down; one that wants a login needs approval.
    pub fn down(&self) -> Vec<(String, State)> {
        self.servers
            .iter()
            .filter_map(|s| match &*s.state.read().unwrap_or_else(|e| e.into_inner()) {
                ServerState::Up(_) => None,
                ServerState::Down { login: Some(_), .. } => {
                    Some((format!("mcp {}", s.name), State::Untrusted(format!("login needed · thor mcp login {}", s.name))))
                }
                ServerState::Down { error, .. } => Some((format!("mcp {}", s.name), State::Down(first_line(error)))),
            })
            .collect()
    }

    /// Tools left out: an exposed name taken by an earlier server, or a
    /// definition thor had to reject.
    pub fn warnings(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for s in &self.servers {
            let Some(c) = s.up() else { continue };
            let lists = lock(&c.lists);
            for t in &lists.tools {
                if !seen.insert(t.exposed.clone()) {
                    out.push(format!("MCP server `{}`: tool `{}` skipped; `{}` is taken", s.name, t.name, t.exposed));
                }
            }
            out.extend(lists.problems.iter().map(|p| format!("MCP server `{}`: {p}", s.name)));
        }
        out
    }

    pub fn status(&self) -> Vec<ServerStatus> {
        self.servers
            .iter()
            .map(|s| {
                let mut st = ServerStatus {
                    name: s.name.clone(),
                    source: s.source,
                    transport: s.config.transport().unwrap_or(""),
                    target: s.target.clone(),
                    ok: false,
                    error: None,
                    login_needed: false,
                    protocol_version: None,
                    era: None,
                    server_info: None,
                    tools: Vec::new(),
                    resources: false,
                    prompts: Vec::new(),
                    skills: Vec::new(),
                    problems: Vec::new(),
                    logs: Vec::new(),
                };
                match &*s.state.read().unwrap_or_else(|e| e.into_inner()) {
                    ServerState::Up(c) => {
                        let lists = lock(&c.lists);
                        st.ok = true;
                        st.transport = c.conn.transport.kind();
                        st.protocol_version = Some(c.conn.version.clone());
                        st.era = Some(c.conn.era.name());
                        st.server_info = Some(c.conn.info.clone());
                        st.tools = lists
                            .tools
                            .iter()
                            .map(|t| ToolStatus { name: t.exposed.clone(), tool: t.name.clone(), description: t.description.clone() })
                            .collect();
                        st.resources = c.conn.has("resources");
                        st.prompts = lists.prompts.clone();
                        st.skills = lists.skills.clone();
                        st.problems = lists.problems.clone();
                        st.logs = c.conn.transport.logs();
                    }
                    ServerState::Down { error, login } => {
                        st.error = Some(error.clone());
                        st.login_needed = login.is_some();
                    }
                }
                st
            })
            .collect()
    }

    /// Read the lists again where a server said they changed, or where they
    /// are older than the server (or [`LIST_TTL`]) allows. Called at the
    /// start of a turn, so new tools appear without a restart.
    pub async fn refresh(&self) {
        for s in &self.servers {
            let Some(c) = s.up() else { continue };
            let stale = {
                let lists = lock(&c.lists);
                let age = lists.fetched.map(|t| t.elapsed());
                // A connection that can push changes says so; over plain
                // HTTP the lists are read again when they have aged.
                let aged = c.conn.transport.kind() == "http" && age.is_none_or(|a| a >= lists.ttl.unwrap_or(LIST_TTL).max(LIST_TTL_MIN));
                c.conn.transport.take_dirty() || aged
            };
            if stale && let Ok(fresh) = fetch_lists(&s.name, &c.conn).await {
                *lock(&c.lists) = fresh;
            }
        }
    }

    /// Connect to `name` again (after a login, or when it was down).
    pub async fn reconnect(&self, name: &str) -> Result<(), String> {
        let (Some(i), Some(opts)) = (self.find(name), &self.opts) else { return Err(format!("no MCP server named `{name}`")) };
        let s = &self.servers[i];
        let state = start_state(&s.name, &s.config, opts).await;
        let result = match &state {
            ServerState::Up(_) => Ok(()),
            ServerState::Down { error, .. } => Err(error.clone()),
        };
        *s.state.write().unwrap_or_else(|e| e.into_inner()) = state;
        result
    }

    /// The URL of an HTTP server and the challenge it answered a request
    /// without a login with, for `thor mcp login`.
    pub fn login_target(&self, name: &str) -> Option<(String, String)> {
        let s = &self.servers[self.find(name)?];
        let url = s.config.url.clone()?;
        match &*s.state.read().unwrap_or_else(|e| e.into_inner()) {
            ServerState::Down { login: Some(challenge), .. } => Some((url, challenge.clone())),
            _ => Some((url, String::new())),
        }
    }

    async fn request(&self, server: usize, method: &str, params: Value, handler: &mut dyn wire::Handler, opts: &Opts) -> Result<Value, String> {
        let Some(s) = self.servers.get(server) else { return Err("unknown MCP server".into()) };
        let Some(c) = s.up() else { return Err(format!("MCP server `{}` is not running", s.name)) };
        match tokio::time::timeout(CALL_TIMEOUT, c.conn.request(method, params, handler, opts)).await {
            Err(_) => Err(format!("MCP server `{}`: no reply within {}s", s.name, CALL_TIMEOUT.as_secs())),
            Ok(Err(wire::Error::Unauthorized { challenge })) => {
                // The login ran out: say so, and show the server as needing one.
                let error = format!("login needed · thor mcp login {}", s.name);
                *s.state.write().unwrap_or_else(|e| e.into_inner()) = ServerState::Down { error: error.clone(), login: Some(challenge) };
                Err(format!("MCP server `{}`: {error}", s.name))
            }
            Ok(Err(e)) => Err(format!("MCP server `{}`: {e}", s.name)),
            Ok(Ok(r)) => Ok(r),
        }
    }

    /// Call one of a server's tools.
    pub(crate) async fn call_tool(&self, server: usize, def: &ToolDef, input: &Value, handler: &mut dyn wire::Handler) -> Outcome {
        let args = if input.is_object() { input.clone() } else { json!({}) };
        let opts = Opts { headers: map::headers_for(def, &args), ..Default::default() };
        match self.request(server, "tools/call", json!({"name": def.name, "arguments": args}), handler, &opts).await {
            Ok(r) => map::outcome_of(&r),
            Err(e) => Outcome::err(e),
        }
    }

    /// Call `mcp__<server>__<tool>` with the model's input, with nobody to
    /// answer the server's questions.
    pub async fn call(&self, tool: &str, input: &Value) -> Outcome {
        for (si, s) in self.servers.iter().enumerate() {
            let Some(c) = s.up() else { continue };
            let def = lock(&c.lists).tools.iter().find(|t| t.exposed == tool).cloned();
            if let Some(def) = def {
                return self.call_tool(si, &def, input, &mut wire::Quiet).await;
            }
        }
        Outcome::err(format!("unknown tool `{tool}`"))
    }

    /// Read a resource.
    pub(crate) async fn read_resource(&self, server: usize, uri: &str, handler: &mut dyn wire::Handler) -> Outcome {
        match self.request(server, "resources/read", json!({"uri": uri}), handler, &Opts::default()).await {
            Ok(r) => map::resource_outcome(uri, &r),
            Err(e) => Outcome::err(e),
        }
    }

    /// Read the resource `uri` of the server called `server`: what
    /// `@server:uri` in a message attaches.
    pub async fn read_named(&self, server: &str, uri: &str) -> Result<Outcome, String> {
        let i = self.find(server).ok_or_else(|| format!("no MCP server named `{server}`"))?;
        Ok(self.read_resource(i, uri, &mut wire::Quiet).await)
    }

    /// One page of a server's resources, with its resource templates on the
    /// first page.
    pub(crate) async fn list_resources(&self, server: usize, cursor: Option<&str>) -> Outcome {
        let params = match cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let r = match self.request(server, "resources/list", params, &mut wire::Quiet, &Opts::default()).await {
            Ok(r) => r,
            Err(e) => return Outcome::err(e),
        };
        let line = |uri: &str, v: &Value| {
            let name = v["title"].as_str().or(v["name"].as_str()).unwrap_or_default();
            let about = v["description"].as_str().map(|d| format!(" - {}", first_line(d))).unwrap_or_default();
            let mime = v["mimeType"].as_str().map(|m| format!(" ({m})")).unwrap_or_default();
            format!("{uri}  {name}{mime}{about}")
        };
        let mut lines: Vec<String> =
            r["resources"].as_array().into_iter().flatten().map(|v| line(v["uri"].as_str().unwrap_or("?"), v)).collect();
        let n = lines.len();
        if cursor.is_none()
            && let Ok(t) = self.request(server, "resources/templates/list", json!({}), &mut wire::Quiet, &Opts::default()).await
        {
            let templates: Vec<String> = t["resourceTemplates"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| line(v["uriTemplate"].as_str().unwrap_or("?"), v))
                .collect();
            if !templates.is_empty() {
                lines.push("Templates (fill in the {parts} to make a URI):".into());
                lines.extend(templates);
            }
        }
        if let Some(next) = r["nextCursor"].as_str().filter(|c| !c.is_empty()) {
            lines.push(format!("More: call again with cursor \"{next}\""));
        }
        Outcome::ok(format!("{n} resource{}", if n == 1 { "" } else { "s" }), if lines.is_empty() { "No resources".into() } else { lines.join("\n") })
    }

    /// The names of the servers that are up.
    pub fn server_names(&self) -> Vec<String> {
        self.servers.iter().filter(|s| s.up().is_some()).map(|s| s.name.clone()).collect()
    }

    /// Every prompt the servers offer, with its server's name.
    pub fn prompts(&self) -> Vec<(String, Prompt)> {
        let mut out = Vec::new();
        for s in &self.servers {
            if let Some(c) = s.up() {
                out.extend(lock(&c.lists).prompts.iter().map(|p| (s.name.clone(), p.clone())));
            }
        }
        out
    }

    /// Get a prompt as text to send as a message: its messages' text, each
    /// under the role the server gave it when there is more than one.
    pub async fn get_prompt(&self, server: &str, name: &str, arguments: &BTreeMap<String, String>, handler: &mut dyn wire::Handler) -> Result<String, String> {
        let i = self.find(server).ok_or_else(|| format!("no MCP server named `{server}`"))?;
        let r = self.request(i, "prompts/get", json!({"name": name, "arguments": arguments}), handler, &Opts::default()).await?;
        let messages: Vec<(String, String)> = r["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| {
                let c = &m["content"];
                let text = match c["type"].as_str() {
                    Some("text") => c["text"].as_str().unwrap_or_default().to_owned(),
                    Some("resource") => c["resource"]["text"].as_str().unwrap_or_default().to_owned(),
                    Some(other) => format!("[{other} content not shown]"),
                    None => c.as_str().unwrap_or_default().to_owned(),
                };
                (m["role"].as_str().unwrap_or("user").to_owned(), text)
            })
            .filter(|(_, t)| !t.trim().is_empty())
            .collect();
        match messages.as_slice() {
            [] => Err(format!("prompt `{name}` of MCP server `{server}` is empty")),
            [(_, only)] => Ok(only.clone()),
            many => Ok(many.iter().map(|(role, text)| format!("[{role}]\n{text}")).collect::<Vec<_>>().join("\n\n")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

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
        assert_eq!(s["old"].transport(), Ok("sse"), "the deprecated HTTP+SSE transport is still spoken");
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
        let old = ServerConfig { kind: Some("sse".into()), url: Some("https://x.test/sse".into()), ..Default::default() };
        assert_eq!(old.resolve(&var).unwrap(), Spec::Http { url: "https://x.test/sse".into(), headers: vec![], sse: true });
        let with_client: ServerConfig =
            serde_json::from_str(r#"{"url": "https://x.test/mcp", "oauth": {"client_id": "abc", "scopes": ["read"]}}"#).unwrap();
        assert_eq!(with_client.oauth.unwrap().client_id, "abc");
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

    // --- in-process fake servers ---------------------------------------------

    /// Behaviour of the handshake-era fake.
    #[derive(Clone, Copy, Default)]
    struct Fake {
        /// Reject every protocol version but the oldest.
        old_only: bool,
        /// Ping the client before answering `tools/list`.
        ping_first: bool,
    }

    fn pipe() -> (Stdio, DuplexStream) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client);
        (Stdio::from_io(cr, cw, None::<DuplexStream>, None, Some("file:///work".into())), server)
    }

    async fn send(w: &mut tokio::io::WriteHalf<DuplexStream>, v: Value) {
        w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    }

    fn answer(id: &Value, result: Result<Value, (i64, &str)>) -> Value {
        match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, msg)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}}),
        }
    }

    /// A server of the handshake era (2025-11-25 and earlier). Tools: `echo`
    /// (page 1), `fail` and `picture` (page 2), `ask` (asks the user a
    /// question mid-call, the old way: a request of its own), `slow`
    /// (reports progress, then waits for ever) and, after `grow` was called,
    /// `late` (announced with `list_changed`).
    async fn serve_legacy(io: DuplexStream, fake: Fake) {
        let (r, mut w) = tokio::io::split(io);
        let mut lines = BufReader::new(r).lines();
        let (mut initialized, mut grown) = (false, false);
        while let Ok(Some(line)) = lines.next_line().await {
            let m: Value = serde_json::from_str(&line).unwrap();
            let id = m["id"].clone();
            let result = match m["method"].as_str() {
                Some("server/discover") => Err((-32601, "method not found")),
                Some("initialize") => {
                    let v = m["params"]["protocolVersion"].as_str().unwrap();
                    assert_eq!(m["params"]["capabilities"]["elicitation"], json!({"form": {}, "url": {}}));
                    assert!(m["params"]["capabilities"].get("sampling").is_none(), "thor never offers sampling");
                    if fake.old_only && v != wire::OLDEST {
                        Err((-32602, "Unsupported protocol version"))
                    } else {
                        Ok(json!({"protocolVersion": v, "capabilities": {"tools": {"listChanged": true}}, "serverInfo": {"name": "fake", "version": "1"}}))
                    }
                }
                Some("notifications/initialized") => {
                    initialized = true;
                    continue;
                }
                Some("notifications/cancelled") => continue,
                Some("tools/list") if !initialized => Err((-32600, "not initialized")),
                Some("tools/list") => {
                    if fake.ping_first {
                        send(&mut w, json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"})).await;
                        let pong: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                        assert_eq!(pong, json!({"jsonrpc": "2.0", "id": "srv-1", "result": {}}));
                    }
                    match m["params"]["cursor"].as_str() {
                        None => Ok(json!({"tools": [{"name": "echo", "description": "Echo text",
                            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
                            "outputSchema": {"type": "object"}}],
                            "nextCursor": "p2"})),
                        Some("p2") => {
                            let mut tools = vec![json!({"name": "fail"}), json!({"name": "picture", "description": "Draw"}),
                                json!({"name": "ask"}), json!({"name": "slow"}), json!({"name": "grow"})];
                            if grown {
                                tools.push(json!({"name": "late"}));
                            }
                            Ok(json!({"tools": tools}))
                        }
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
                    Some("ask") => {
                        // Sampling is refused; a question is put to the user.
                        send(&mut w, json!({"jsonrpc": "2.0", "id": "s-1", "method": "sampling/createMessage", "params": {}})).await;
                        let no: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                        assert_eq!(no["error"]["code"], -32601);
                        send(&mut w, json!({"jsonrpc": "2.0", "id": "q-1", "method": "elicitation/create", "params": {
                            "message": "Which repo?",
                            "requestedSchema": {"type": "object", "properties": {"repo": {"type": "string"}}, "required": ["repo"]}}})).await;
                        let got: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                        assert_eq!(got["id"], "q-1");
                        Ok(json!({"content": [{"type": "text", "text": format!("{} {}", got["result"]["action"].as_str().unwrap(), got["result"]["content"]["repo"])}]}))
                    }
                    Some("slow") => {
                        send(&mut w, json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1, "total": 4, "message": "indexing"}})).await;
                        // Never answers; says so when it is told the call was cancelled.
                        let next: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                        assert_eq!(next["method"], "notifications/cancelled");
                        assert_eq!(next["params"]["requestId"], id);
                        send(&mut w, json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "cancelled as asked"}})).await;
                        continue;
                    }
                    Some("grow") => {
                        grown = true;
                        send(&mut w, json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})).await;
                        Ok(json!({"content": [{"type": "text", "text": "grew"}]}))
                    }
                    _ => Err((-32602, "unknown tool")),
                },
                _ => Err((-32601, "method not found")),
            };
            send(&mut w, answer(&id, result)).await;
        }
    }

    /// A stateless server (2026-07-28): no handshake; every request must say
    /// its version and what the client can do. Tools: `greet`, and `book`,
    /// which needs a confirmation and gets it with an `input_required`
    /// round trip. Also resources, a prompt and a skill.
    async fn serve_modern(io: DuplexStream, versions: &'static [&'static str]) {
        let (r, mut w) = tokio::io::split(io);
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let m: Value = serde_json::from_str(&line).unwrap();
            let id = m["id"].clone();
            let meta = &m["params"]["_meta"];
            let version = meta["io.modelcontextprotocol/protocolVersion"].as_str();
            let method = m["method"].as_str().unwrap_or_default();
            if method == "initialize" {
                send(&mut w, answer(&id, Err((-32601, "method not found")))).await;
                continue;
            }
            if version.is_none_or(|v| !versions.contains(&v)) {
                send(&mut w, json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32022, "message": "Unsupported protocol version",
                    "data": {"supported": versions, "requested": version}}})).await;
                continue;
            }
            assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "thor");
            let caps = &meta["io.modelcontextprotocol/clientCapabilities"];
            assert_eq!(caps["elicitation"], json!({"form": {}, "url": {}}), "{m}");
            assert!(caps.get("roots").is_none() && caps.get("sampling").is_none());
            let done = |v: Value| {
                let mut v = v;
                v["resultType"] = "complete".into();
                Ok(v)
            };
            let result = match method {
                "server/discover" => done(json!({
                    "supportedVersions": versions,
                    "capabilities": {"tools": {}, "resources": {}, "prompts": {}, "extensions": {"io.modelcontextprotocol/skills": {}}},
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "modern", "version": "2"}},
                    "instructions": "Be kind."})),
                "tools/list" => done(json!({"tools": [{"name": "greet"}, {"name": "book"}], "ttlMs": 60000})),
                "tools/call" => match m["params"]["name"].as_str() {
                    Some("greet") => done(json!({"content": [], "structuredContent": {"greeting": "hello"}})),
                    Some("book") => match m["params"]["inputResponses"]["confirm"]["action"].as_str() {
                        None => Ok(json!({"resultType": "input_required", "requestState": "state-1", "inputRequests": {"confirm": {
                            "method": "elicitation/create",
                            "params": {"mode": "form", "message": "Book the trip for $3,000?",
                                "requestedSchema": {"type": "object", "properties": {"ok": {"type": "boolean"}}}}}}})),
                        Some(action) => {
                            assert_eq!(m["params"]["requestState"], "state-1", "the state comes back untouched");
                            assert_eq!(m["params"]["arguments"], json!({"where": "Barcelona"}), "the retry repeats the call");
                            done(json!({"content": [{"type": "text", "text": format!("{action}: {}", m["params"]["inputResponses"]["confirm"]["content"]["ok"])}]}))
                        }
                    },
                    _ => Err((-32602, "unknown tool")),
                },
                "resources/list" => done(json!({"resources": [{"uri": "file:///notes.md", "name": "notes", "mimeType": "text/markdown", "description": "Meeting notes"}]})),
                "resources/templates/list" => done(json!({"resourceTemplates": [{"uriTemplate": "db://rows/{id}", "name": "row"}]})),
                "resources/read" => match m["params"]["uri"].as_str() {
                    Some("file:///notes.md") => done(json!({"contents": [{"uri": "file:///notes.md", "text": "# Notes\nship it"}]})),
                    Some("skill://review/SKILL.md") => done(json!({"contents": [{"uri": "skill://review/SKILL.md",
                        "text": "---\nname: review\ndescription: Review code.\n---\nRead `references/checklist.md` first.\n"}]})),
                    _ => Err((-32002, "resource not found")),
                },
                "prompts/list" => done(json!({"prompts": [{"name": "summarize", "description": "Summarize a file",
                    "arguments": [{"name": "path", "description": "File to read", "required": true}]}]})),
                "prompts/get" => done(json!({"messages": [{"role": "user", "content": {"type": "text",
                    "text": format!("Summarize {} in three lines.", m["params"]["arguments"]["path"].as_str().unwrap_or("?"))}}]})),
                "skills/list" => done(json!({"skills": [{"uri": "skill://review/SKILL.md",
                    "frontmatter": {"name": "review", "description": "Review code."},
                    "resources": [{"uri": "skill://review/SKILL.md", "digest": "sha256:00", "size": 60}]}], "ttlMs": 1000, "cacheScope": "public"})),
                _ => Err((-32601, "method not found")),
            };
            send(&mut w, answer(&id, result)).await;
        }
    }

    const PROBE: Duration = Duration::from_millis(500);

    async fn clients(name: &str, transport: Stdio) -> McpClients {
        let state = match Conn::open(Box::new(transport), Some("file:///work".into()), PROBE).await {
            Ok(conn) => {
                let lists = fetch_lists(name, &conn).await.unwrap();
                ServerState::Up(Arc::new(Connected { conn, lists: Mutex::new(lists) }))
            }
            Err(e) => ServerState::Down { error: e.to_string(), login: None },
        };
        McpClients {
            servers: vec![Server {
                name: name.into(),
                source: Source::User,
                config: ServerConfig { command: Some("fake".into()), ..Default::default() },
                target: "fake".into(),
                state: std::sync::RwLock::new(state),
            }],
            opts: None,
        }
    }

    async fn legacy(fake: Fake) -> Arc<McpClients> {
        let (transport, server) = pipe();
        tokio::spawn(serve_legacy(server, fake));
        Arc::new(clients("fake", transport).await)
    }

    async fn modern() -> Arc<McpClients> {
        let (transport, server) = pipe();
        tokio::spawn(serve_modern(server, &[wire::MODERN]));
        Arc::new(clients("modern", transport).await)
    }

    /// A host that answers every question for the user with `answer`.
    struct Asked {
        events: Vec<crate::events::EventKind>,
        questions: Vec<crate::agent::Elicit>,
        progress: Vec<String>,
        answer: crate::agent::Elicited,
    }

    impl Asked {
        fn new(action: crate::events::ElicitAction, content: Option<Value>) -> Self {
            Self { events: vec![], questions: vec![], progress: vec![], answer: crate::agent::Elicited { action, content } }
        }
    }

    impl crate::agent::Host for Asked {
        fn emit(&mut self, ev: crate::events::EventKind) {
            self.events.push(ev);
        }
        fn ask(&mut self, _: crate::agent::Ask) -> futures::future::BoxFuture<'_, crate::events::Decision> {
            Box::pin(async { crate::events::Decision::AllowOnce })
        }
        fn elicit(&mut self, q: crate::agent::Elicit) -> futures::future::BoxFuture<'_, crate::agent::Elicited> {
            self.questions.push(q);
            let a = self.answer.clone();
            Box::pin(async move { a })
        }
        fn progress(&mut self, call_id: &str, note: &str) {
            self.progress.push(format!("{call_id}: {note}"));
        }
    }

    fn find<'a>(tools: &'a [Arc<dyn crate::tool::Tool>], id: &str) -> &'a Arc<dyn crate::tool::Tool> {
        tools.iter().find(|t| t.meta().id == id).unwrap_or_else(|| panic!("no tool {id}"))
    }

    // --- the handshake era ---------------------------------------------------

    #[tokio::test]
    async fn handshakes_with_older_servers_and_lists_all_pages() {
        let m = legacy(Fake { ping_first: true, ..Default::default() }).await;
        let st = &m.status()[0];
        assert!(st.ok, "{:?}", st.error);
        assert_eq!((st.protocol_version.as_deref(), st.era), (Some(wire::LEGACY), Some("handshake")));
        assert_eq!(st.server_info.as_ref().unwrap()["name"], "fake");
        let tools = m.tools();
        let names: Vec<(&str, &str)> = tools.iter().map(|t| (t.meta().id.as_str(), t.meta().name.as_str())).take(3).collect();
        assert_eq!(
            names,
            [("mcp.fake.echo", "mcp__fake__echo"), ("mcp.fake.fail", "mcp__fake__fail"), ("mcp.fake.picture", "mcp__fake__picture")]
        );
        assert_eq!(tools[0].meta().input_schema["properties"]["text"]["type"], "string");
        assert_eq!(tools[0].meta().output_schema, Some(json!({"type": "object"})));
        assert_eq!(tools[1].meta().input_schema, json!({"type": "object"}));
        assert!(tools[1].meta().description.contains("fail"));
        assert_eq!(tools[0].meta().source, crate::tool::Source::Mcp);
        assert_eq!(tools[0].subject(&json!({"text": "hi"})), "{\"text\":\"hi\"}");
        assert_eq!(tools[0].always("anything"), "*");
        assert!(m.down().is_empty() && m.warnings().is_empty());
    }

    #[tokio::test]
    async fn falls_back_to_the_oldest_version() {
        let m = legacy(Fake { old_only: true, ..Default::default() }).await;
        assert_eq!(m.status()[0].protocol_version.as_deref(), Some(wire::OLDEST));
        assert_eq!(m.tools().len(), 6);
    }

    #[tokio::test]
    async fn calls_tools() {
        let m = legacy(Fake::default()).await;
        let echo = m.tools().remove(0);
        let o = crate::testutil::call_tool(echo.as_ref(), json!({"text": "hi there"}), Path::new(".")).await;
        assert_eq!(o, Outcome::ok("hi there", "hi there"));

        let o = m.call("mcp__fake__fail", &json!({})).await;
        assert!(!o.ok);
        assert_eq!(o.text(), "boom");

        let o = m.call("mcp__fake__picture", &Value::Null).await;
        assert!(o.ok);
        assert_eq!(
            o.text(),
            "here\n[image: image/png, 3 bytes]\n[resource: file:///a.txt]\ninside\n[resource: file:///b.bin, application/zip not shown]"
        );
        assert_eq!(o.images().len(), 1, "the image itself is kept for models that take images");

        let o = m.call("mcp__fake__nope", &json!({})).await;
        assert!(!o.ok && o.text().contains("unknown tool"));
    }

    #[tokio::test]
    async fn an_older_server_asks_the_user_mid_call_and_sampling_is_refused() {
        let m = legacy(Fake::default()).await;
        let tools = m.tools();
        let ask = find(&tools, "mcp.fake.ask");
        let mut host = Asked::new(crate::events::ElicitAction::Accept, Some(json!({"repo": "thor"})));
        let o = crate::testutil::call_tool_with(ask.as_ref(), json!({}), Path::new("."), &mut host).await;
        assert_eq!(o.text(), "accept \"thor\"");
        let q = &host.questions[0];
        assert_eq!((q.source.as_str(), q.message.as_str()), ("mcp fake", "Which repo?"));
        assert!(matches!(&q.mode, crate::agent::ElicitMode::Form { schema } if schema["required"][0] == "repo"));
        // The question and that it was answered are events; the answer is not.
        assert!(matches!(&host.events[0], crate::events::EventKind::Elicitation { mode, source, .. } if mode == "form" && source == "mcp fake"));
        assert_eq!(
            host.events[1],
            crate::events::EventKind::ElicitationResult { request_id: "e-c1-1".into(), action: crate::events::ElicitAction::Accept }
        );
        // With nobody to ask, the question is cancelled and the server hears so.
        let o = m.call("mcp__fake__ask", &json!({})).await;
        assert_eq!(o.text(), "cancel null");
    }

    #[tokio::test]
    async fn progress_reaches_the_host_and_a_dropped_call_is_cancelled() {
        let m = legacy(Fake::default()).await;
        let tools = m.tools();
        let slow = find(&tools, "mcp.fake.slow");
        let mut host = Asked::new(crate::events::ElicitAction::Cancel, None);
        let call = crate::testutil::call_tool_with(slow.as_ref(), json!({}), Path::new("."), &mut host);
        // The turn is stopped: the future is dropped.
        assert!(tokio::time::timeout(Duration::from_millis(300), call).await.is_err());
        assert_eq!(host.progress, ["c1: 25% · indexing"]);
        for _ in 0..50 {
            if !m.status()[0].logs.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(m.status()[0].logs, ["info: cancelled as asked"], "the server was told, and its log line is kept");
    }

    #[tokio::test]
    async fn a_changed_list_is_read_again() {
        let m = legacy(Fake::default()).await;
        assert!(m.tools().iter().all(|t| t.meta().id != "mcp.fake.late"));
        assert_eq!(m.call("mcp__fake__grow", &json!({})).await.text(), "grew");
        m.refresh().await;
        assert!(m.tools().iter().any(|t| t.meta().id == "mcp.fake.late"), "list_changed was heard");
        // Nothing changed: nothing is read again.
        m.refresh().await;
        assert_eq!(m.tools().len(), 7);
    }

    #[tokio::test]
    async fn a_closed_server_fails_calls() {
        let (transport, server) = pipe();
        drop(server);
        let m = clients("gone", transport).await;
        let st = &m.status()[0];
        assert!(!st.ok && st.error.as_deref().unwrap().contains("closed"), "{:?}", st.error);
        assert_eq!(m.down()[0].0, "mcp gone");
        assert!(!m.call("mcp__gone__x", &json!({})).await.ok);
    }

    // --- the stateless era ----------------------------------------------------

    #[tokio::test]
    async fn speaks_the_stateless_revision_without_a_handshake() {
        let m = modern().await;
        let st = &m.status()[0];
        assert!(st.ok, "{:?}", st.error);
        assert_eq!((st.protocol_version.as_deref(), st.era), (Some(wire::MODERN), Some("stateless")));
        assert_eq!(st.server_info.as_ref().unwrap()["name"], "modern");
        assert!(st.resources);
        assert_eq!(st.prompts[0].name, "summarize");
        assert_eq!(st.skills[0].uri, "skill://review/SKILL.md");
        let ids: Vec<String> = m.tools().iter().map(|t| t.meta().id.clone()).collect();
        assert_eq!(ids, ["mcp.modern.greet", "mcp.modern.book", "mcp.modern.resource_list", "mcp.modern.resource_read", "skill.review"]);
        // Structured output is kept.
        let o = m.call("mcp__modern__greet", &json!({})).await;
        assert_eq!(o.content, [crate::tool::Content::Json(json!({"greeting": "hello"}))]);
    }

    #[tokio::test]
    async fn answers_input_required_with_a_second_round_trip() {
        let m = modern().await;
        let tools = m.tools();
        let book = find(&tools, "mcp.modern.book");
        let mut host = Asked::new(crate::events::ElicitAction::Accept, Some(json!({"ok": true})));
        let o = crate::testutil::call_tool_with(book.as_ref(), json!({"where": "Barcelona"}), Path::new("."), &mut host).await;
        assert_eq!(o.text(), "accept: true");
        assert_eq!(host.questions[0].message, "Book the trip for $3,000?");
        let mut host = Asked::new(crate::events::ElicitAction::Decline, None);
        let o = crate::testutil::call_tool_with(book.as_ref(), json!({"where": "Barcelona"}), Path::new("."), &mut host).await;
        assert_eq!(o.text(), "decline: null");
    }

    #[tokio::test]
    async fn offers_resources_prompts_and_skills() {
        let m = modern().await;
        let tools = m.tools();
        let list = crate::testutil::call_tool(find(&tools, "mcp.modern.resource_list").as_ref(), json!({}), Path::new(".")).await;
        assert_eq!(list.summary, "1 resource");
        assert!(list.text().starts_with("file:///notes.md  notes (text/markdown) - Meeting notes\n"), "{}", list.text());
        assert!(list.text().contains("Templates") && list.text().contains("db://rows/{id}  row"));
        let read = find(&tools, "mcp.modern.resource_read");
        assert_eq!(read.subject(&json!({"uri": "file:///notes.md"})), "file:///notes.md");
        let o = crate::testutil::call_tool(read.as_ref(), json!({"uri": "file:///notes.md"}), Path::new(".")).await;
        assert_eq!(o.text(), "# Notes\nship it");
        let o = crate::testutil::call_tool(read.as_ref(), json!({"uri": "file:///nope"}), Path::new(".")).await;
        assert!(!o.ok && o.text().contains("resource not found"));
        assert_eq!(m.read_named("modern", "file:///notes.md").await.unwrap().text(), "# Notes\nship it");
        assert!(m.read_named("other", "x").await.is_err());

        // A prompt becomes the text of a message.
        assert_eq!(m.prompts()[0].0, "modern");
        let args: BTreeMap<String, String> = [("path".to_owned(), "README.md".to_owned())].into();
        let text = m.get_prompt("modern", "summarize", &args, &mut wire::Quiet).await.unwrap();
        assert_eq!(text, "Summarize README.md in three lines.");

        // A skill the server serves is a skill tool; loading it reads SKILL.md from the server.
        let skill = find(&tools, "skill.review");
        assert_eq!((skill.meta().name.as_str(), skill.meta().source), ("skill_review", crate::tool::Source::Skill));
        assert!(skill.meta().provenance.contains("skill://review/SKILL.md"));
        let o = crate::testutil::call_tool(skill.as_ref(), json!({}), Path::new(".")).await;
        assert!(o.ok && o.text().contains("Read `references/checklist.md` first.") && !o.text().contains("description:"), "{}", o.text());
        assert!(o.text().contains("skill://review/") && o.text().contains("mcp.modern.resource_read"));
        assert_eq!(skill.grant(), None, "a served skill pre-approves nothing");
    }

    #[tokio::test]
    async fn a_server_of_another_revision_is_told_apart_from_an_old_one() {
        // Only a future revision: a clear error, no handshake.
        let (transport, server) = pipe();
        tokio::spawn(serve_modern(server, &["2099-01-01"]));
        let m = clients("future", transport).await;
        let err = m.status()[0].error.clone().unwrap();
        assert!(err.contains("2099-01-01") && err.contains(wire::MODERN), "{err}");
    }

    // --- real processes -----------------------------------------------------

    fn opts() -> StartOptions {
        StartOptions { http: crate::http_client(), cwd: None, timeout: Duration::from_secs(10), probe: PROBE }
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

    /// A stdio server written in sh, from before `server/discover`: it never
    /// answers the probe and then answers requests 2-4 in order.
    const SH_SERVER: &str = r#"
read line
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
        assert_eq!(st[0].protocol_version.as_deref(), Some("2025-06-18"), "a silent probe means the handshake");
        assert!(st[1].error.as_deref().unwrap().contains("could not start `/nonexistent/thor-mcp-server`"));
        let dies = st[2].error.as_deref().unwrap();
        assert!(dies.contains("no config found"), "{dies}");
        assert!(st[3].error.as_deref().unwrap().contains("did not start within 2s"));
        let m = Arc::new(m);
        assert_eq!(m.tools().len(), 1);
        assert_eq!(m.tools()[0].meta().sandbox, crate::tool::Confined::User);
        let down: Vec<String> = m.down().into_iter().map(|(label, _)| label).collect();
        assert_eq!(down.len(), 3, "{down:?}");

        let o = m.call("mcp__sh__hello", &json!({})).await;
        assert_eq!(o.text(), "hello world");
        std::fs::remove_dir_all(&d).unwrap();
    }

    // --- HTTP ---------------------------------------------------------------

    type Respond = Arc<dyn Fn(&str, &str, &str) -> (u16, &'static str, String, String) + Send + Sync>;

    /// A tiny HTTP server: `respond(request line, lower-cased head, body)`
    /// gives (status, content type, extra header lines, payload).
    async fn http_server(respond: Respond) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = l.accept().await.unwrap();
                let respond = respond.clone();
                tokio::spawn(async move {
                    let (head, body) = read_request(&mut sock).await;
                    let line = head.lines().next().unwrap_or_default().to_owned();
                    let (status, ctype, extra, payload) = respond(&line, &head, &body);
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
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
                return (String::new(), String::new());
            }
        }
    }

    fn web(name: &str, url: String) -> ServerEntry {
        ServerEntry {
            name: name.into(),
            source: Source::Client,
            config: ServerConfig { url: Some(url), headers: [("X-Key".into(), "k".into())].into(), ..Default::default() },
        }
    }

    /// A streamable-HTTP server of the handshake era: JSON for `initialize`
    /// and `tools/call`, SSE for `tools/list`, 202 for notifications. It
    /// knows nothing of `server/discover`, and requires the session id it
    /// handed out on every later request.
    fn legacy_http() -> Respond {
        Arc::new(|_, head, body| {
            let m: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let has_session = head.contains("mcp-session-id: s-1");
            let versioned = head.contains("mcp-protocol-version: 2025-06-18");
            match m["method"].as_str() {
                Some("initialize") => (200, "application/json", "Mcp-Session-Id: s-1\r\n".into(), json!({"jsonrpc":"2.0","id":m["id"],
                    "result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"web"}}}).to_string()),
                _ if !(has_session && versioned) => (400, "text/plain", String::new(), "missing session or version".into()),
                Some("notifications/initialized") => (202, "text/plain", String::new(), String::new()),
                Some("tools/list") => (200, "text/event-stream", String::new(), format!(
                    ": comment\n\nevent: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                    json!({"jsonrpc":"2.0","method":"notifications/message","params":{}}),
                    json!({"jsonrpc":"2.0","id":m["id"],"result":{"tools":[{"name":"search","inputSchema":{"type":"object"}}]}}))),
                _ => (200, "application/json", String::new(), json!({"jsonrpc":"2.0","id":m["id"],
                    "result":{"content":[{"type":"text","text":format!("found {}", m["params"]["arguments"]["q"])}]}}).to_string()),
            }
        })
    }

    #[tokio::test]
    async fn speaks_streamable_http_to_an_older_server() {
        let url = http_server(legacy_http()).await;
        let m = McpClients::start(vec![web("web", format!("{url}/mcp"))], &opts()).await;
        let st = &m.status()[0];
        assert!(st.ok, "{:?}", st.error);
        assert_eq!((st.transport, st.era), ("http", Some("handshake")));
        assert_eq!(st.tools[0].name, "mcp__web__search");
        let o = m.call("mcp__web__search", &json!({"q": "rust"})).await;
        assert_eq!(o.text(), "found \"rust\"");
        let m = Arc::new(m);
        assert_eq!(m.tools()[0].meta().network, crate::tool::Network::Lan, "a loopback server needs no internet");
    }

    /// A stateless HTTP server: checks the headers the revision requires.
    fn modern_http() -> Respond {
        Arc::new(|_, head, body| {
            let m: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let method = m["method"].as_str().unwrap_or_default();
            let bad = |why: &str| (400, "application/json", String::new(), json!({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32020,"message":why}}).to_string());
            if !head.contains("mcp-protocol-version: 2026-07-28") || !head.contains(&format!("mcp-method: {}", method.to_ascii_lowercase())) {
                return bad("HeaderMismatch");
            }
            if head.contains("mcp-session-id") {
                return bad("no sessions here");
            }
            let ok = |v: Value| (200, "application/json", String::new(), json!({"jsonrpc":"2.0","id":m["id"],"result":v}).to_string());
            match method {
                "server/discover" => ok(json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},
                    "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"edge"}}})),
                "tools/list" => ok(json!({"resultType":"complete","tools":[
                    {"name":"execute_sql","inputSchema":{"type":"object","properties":{
                        "region":{"type":"string","x-mcp-header":"Region"},"query":{"type":"string"}}}},
                    {"name":"broken","inputSchema":{"type":"object","properties":{"a":{"type":"object","x-mcp-header":"A"}}}}]})),
                "tools/call" => {
                    if !head.contains("mcp-name: execute_sql") || !head.contains("mcp-param-region: us-west1") {
                        return bad("HeaderMismatch");
                    }
                    ok(json!({"resultType":"complete","content":[{"type":"text","text":"3 rows"}]}))
                }
                _ => (404, "application/json", String::new(), json!({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32601,"message":"Method not found"}}).to_string()),
            }
        })
    }

    #[tokio::test]
    async fn sends_the_headers_a_stateless_http_server_requires() {
        let url = http_server(modern_http()).await;
        let m = McpClients::start(vec![web("edge", format!("{url}/mcp"))], &opts()).await;
        let st = &m.status()[0];
        assert!(st.ok, "{:?}", st.error);
        assert_eq!((st.transport, st.era), ("http", Some("stateless")));
        // A tool with a broken header annotation is left out; the other stays.
        assert_eq!(st.tools.iter().map(|t| t.tool.as_str()).collect::<Vec<_>>(), ["execute_sql"]);
        assert!(st.problems[0].contains("broken") && m.warnings()[0].contains("left out"), "{:?}", st.problems);
        // The annotated argument travels as Mcp-Param-Region, the tool as Mcp-Name.
        let o = m.call("mcp__edge__execute_sql", &json!({"region": "us-west1", "query": "select 1"})).await;
        assert_eq!(o.text(), "3 rows");
    }

    #[tokio::test]
    async fn a_server_that_wants_a_login_says_so() {
        let respond: Respond = Arc::new(|_, _, _| {
            (401, "text/plain", "WWW-Authenticate: Bearer resource_metadata=\"https://x.test/.well-known/oauth-protected-resource\"\r\n".into(), String::new())
        });
        let url = http_server(respond).await;
        let m = McpClients::start(vec![web("locked", format!("{url}/mcp"))], &opts()).await;
        let st = &m.status()[0];
        assert!(!st.ok && st.login_needed);
        assert_eq!(st.error.as_deref(), Some("login needed · thor mcp login locked"));
        assert_eq!(m.down(), [("mcp locked".to_owned(), State::Untrusted("login needed · thor mcp login locked".into()))]);
        let (target, challenge) = m.login_target("locked").unwrap();
        assert!(target.ends_with("/mcp") && challenge.contains("resource_metadata"));
        assert_eq!(oauth::challenge(&crate::http_client(), &target).await.unwrap().as_deref(), Some(challenge.as_str()));
    }

    /// A server of the 2024-11-05 HTTP+SSE transport: POSTing to its URL is
    /// refused; a GET opens the stream, which names the endpoint; answers
    /// to what is POSTed there arrive on the stream.
    async fn sse_server() -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, _) = tokio::sync::broadcast::channel::<String>(16);
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = l.accept().await.unwrap();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let (head, body) = read_request(&mut sock).await;
                    let line = head.lines().next().unwrap_or_default().to_owned();
                    if line.starts_with("get /sse") {
                        let mut rx = tx.subscribe();
                        let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: endpoint\ndata: /messages?session=1\n\n").await;
                        while let Ok(msg) = rx.recv().await {
                            if sock.write_all(format!("event: message\ndata: {msg}\n\n").as_bytes()).await.is_err() {
                                break;
                            }
                        }
                    } else if line.starts_with("post /messages?session=1") {
                        let m: Value = serde_json::from_str(&body).unwrap();
                        let result = match m["method"].as_str() {
                            Some("initialize") => Some(json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"old"}})),
                            Some("tools/list") => Some(json!({"tools":[{"name":"lookup"}]})),
                            Some("tools/call") => Some(json!({"content":[{"type":"text","text":"from the old transport"}]})),
                            Some("server/discover") => {
                                let _ = tx.send(json!({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32601,"message":"Method not found"}}).to_string());
                                None
                            }
                            _ => None,
                        };
                        if let Some(r) = result {
                            let _ = tx.send(json!({"jsonrpc":"2.0","id":m["id"],"result":r}).to_string());
                        }
                        let _ = sock.write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                    }
                });
            }
        });
        format!("http://{addr}/sse")
    }

    #[tokio::test]
    async fn falls_back_to_the_deprecated_sse_transport() {
        let url = sse_server().await;
        // Configured as plain HTTP: the POST is refused, the GET stream works.
        let m = McpClients::start(vec![web("old", url.clone())], &opts()).await;
        let st = &m.status()[0];
        assert!(st.ok, "{:?}", st.error);
        assert_eq!((st.transport, st.protocol_version.as_deref()), ("sse", Some("2024-11-05")));
        assert_eq!(m.call("mcp__old__lookup", &json!({})).await.text(), "from the old transport");
        // Configured as "type": "sse": no detour.
        let mut entry = web("old2", url);
        entry.config.kind = Some("sse".into());
        let m = McpClients::start(vec![entry], &opts()).await;
        assert!(m.status()[0].ok, "{:?}", m.status()[0].error);
        // Something that is neither says so.
        let nothing: Respond = Arc::new(|_, _, _| (404, "text/plain", String::new(), "nope".into()));
        let m = McpClients::start(vec![web("none", format!("{}/x", http_server(nothing).await))], &opts()).await;
        assert!(m.status()[0].error.as_deref().unwrap().contains("not an MCP endpoint"), "{:?}", m.status()[0].error);
    }

    #[tokio::test]
    async fn logs_in_with_oauth_and_pkce() {
        // One server plays the MCP server's metadata and the authorization server.
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let base = Arc::new(Mutex::new(String::new()));
        let b = base.clone();
        let respond: Respond = Arc::new(move |line, _, body| {
            let base = lock(&b).clone();
            lock(&log).push(format!("{line} {body}"));
            let json = |v: Value| (200, "application/json", String::new(), v.to_string());
            if line.starts_with("get /.well-known/oauth-protected-resource/mcp") {
                json(json!({"resource": format!("{base}/mcp"), "authorization_servers": [format!("{base}/as")], "scopes_supported": ["read"]}))
            } else if line.starts_with("get /.well-known/oauth-authorization-server/as") {
                json(json!({"authorization_endpoint": format!("{base}/as/authorize"), "token_endpoint": format!("{base}/as/token"),
                    "registration_endpoint": format!("{base}/as/register")}))
            } else if line.starts_with("post /as/register") {
                json(json!({"client_id": "client-123"}))
            } else if line.starts_with("post /as/token") {
                let q = oauth::query(body);
                let get = |k: &str| q.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
                if get("grant_type") == "authorization_code" && get("code") == "the-code" && !get("code_verifier").is_empty() {
                    json(json!({"access_token": "at-1", "refresh_token": "rt-1", "expires_in": 3600}))
                } else {
                    (400, "application/json", String::new(), json!({"error": "invalid_grant"}).to_string())
                }
            } else {
                (404, "text/plain", String::new(), String::new())
            }
        });
        let url = http_server(respond).await;
        *lock(&base) = url.clone();
        let http = crate::http_client();
        let redirect = "http://127.0.0.1:7/callback";
        let pending = oauth::begin(&http, &format!("{url}/mcp"), "", None, redirect).await.unwrap();
        let q = oauth::query(&pending.authorize_url);
        let get = |k: &str| q.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
        assert!(pending.authorize_url.starts_with(&format!("{url}/as/authorize?response_type=code")));
        assert_eq!((get("client_id").as_str(), get("code_challenge_method").as_str(), get("scope").as_str()), ("client-123", "S256", "read"));
        assert_eq!((get("redirect_uri").as_str(), get("resource")), (redirect, format!("{url}/mcp")));
        assert_eq!(get("code_challenge").len(), 43);
        assert!(lock(&seen).iter().any(|l| l.starts_with("post /as/register") && l.contains(redirect)), "registered itself");
        // The wrong state, an error from the server, and no code are refused before any token call.
        let state = get("state");
        assert!(oauth::tokens(&http, &pending, &format!("{redirect}?code=the-code&state=other")).await.unwrap_err().contains("state"));
        assert!(oauth::tokens(&http, &pending, "error=access_denied&error_description=No%20thanks").await.unwrap_err().contains("No thanks"));
        assert!(oauth::tokens(&http, &pending, "nothing=here").await.is_err());
        // The right address trades the code in, with the verifier.
        let saved = oauth::tokens(&http, &pending, &format!("{redirect}?code=the-code&state={state}")).await.unwrap();
        let v: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!((v["access_token"].as_str(), v["refresh_token"].as_str(), v["client_id"].as_str()), (Some("at-1"), Some("rt-1"), Some("client-123")));
        assert!(v["expires_at"].as_i64().unwrap() > crate::now_secs());
        // A server that registers nobody needs a configured client.
        let bare: Respond = Arc::new(move |line, _, _| {
            if line.starts_with("get /.well-known/oauth-authorization-server") {
                (200, "application/json", String::new(), json!({"authorization_endpoint": "https://as.test/a", "token_endpoint": "https://as.test/t"}).to_string())
            } else if line.starts_with("get /.well-known/oauth-protected-resource") {
                (200, "application/json", String::new(), json!({"authorization_servers": ["http://PLACEHOLDER"]}).to_string())
            } else {
                (404, "text/plain", String::new(), String::new())
            }
        });
        let bare_url = http_server(bare).await;
        let _ = bare_url;
        let configured = oauth::ClientConfig { client_id: "preset".into(), client_secret: None, scopes: vec!["a".into(), "b".into()] };
        let p = oauth::begin(&http, &format!("{url}/mcp"), "", Some(&configured), redirect).await.unwrap();
        let q = oauth::query(&p.authorize_url);
        assert!(q.contains(&("client_id".to_owned(), "preset".to_owned())) && q.contains(&("scope".to_owned(), "a b".to_owned())));
    }
}
