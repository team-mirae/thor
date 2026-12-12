//! One registry for everything the model can call.
//!
//! A tool has a source (`system`, `mcp`, `skill`, `courier`, `secret`,
//! `agent`), a network need, a sandbox class and a permission subject,
//! whatever it came from. Each source builds [`Tool`]s and adds them to a
//! [`Registry`]; the agent loop only knows the registry.
//!
//! Naming: a tool's `id` is stable and namespaced (`fs.read`,
//! `shell.sandboxed`, `mcp.github.create_issue`, `skill.pdf`). Permission
//! rules, events and `/tools` use the id. The model sees `name`, which fits
//! every provider's rules (`fs_read`, `mcp__github__create_issue`).

pub mod agent;
pub mod courier;
pub mod mcp;
pub mod policy;
pub mod port;
pub mod secret;
pub mod skill;
pub mod system;

use crate::agent::Host;
use crate::provider::ToolSpec;
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Most bytes of tool output sent back to the model.
pub const MODEL_OUTPUT_MAX: usize = 30_000;
/// Longest model-facing tool name providers accept.
pub const MAX_NAME: usize = 64;

/// Where a tool comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Built in: the filesystem and the shell.
    System,
    Mcp,
    Skill,
    Courier,
    Secret,
    /// Subagents.
    Agent,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::System => "system",
            Source::Mcp => "mcp",
            Source::Skill => "skill",
            Source::Courier => "courier",
            Source::Secret => "secret",
            Source::Agent => "agent",
        }
    }
}

/// What network a tool needs to work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// Works offline.
    None,
    Lan,
    Internet,
}

impl Network {
    pub fn name(self) -> &'static str {
        match self {
            Network::None => "none",
            Network::Lan => "lan",
            Network::Internet => "internet",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "none" | "offline" => Some(Network::None),
            "lan" => Some(Network::Lan),
            "internet" => Some(Network::Internet),
            _ => None,
        }
    }
}

/// How a tool's work is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Confined {
    /// Pure: touches nothing outside thor.
    None,
    /// Seatbelt / bubblewrap, or thor's own write checks.
    Sandboxed,
    /// Runs as the user, unconfined.
    User,
    /// Runs elsewhere: an MCP server over HTTP, courier.
    Remote,
}

impl Confined {
    pub fn name(self) -> &'static str {
        match self {
            Confined::None => "none",
            Confined::Sandboxed => "sandboxed",
            Confined::User => "user",
            Confined::Remote => "remote",
        }
    }
}

/// Whether a tool can be called right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "reason", rename_all = "lowercase")]
pub enum State {
    Ready,
    /// Needs a network that is not there.
    Offline(String),
    /// Its server failed.
    Down(String),
    /// Needs the user's approval first.
    Untrusted(String),
}

impl State {
    pub fn is_ready(&self) -> bool {
        *self == State::Ready
    }

    /// `ready`, `offline: no network`, …
    pub fn label(&self) -> String {
        match self {
            State::Ready => "ready".into(),
            State::Offline(r) => format!("offline: {r}"),
            State::Down(r) => format!("down: {r}"),
            State::Untrusted(r) => format!("needs approval: {r}"),
        }
    }
}

/// What is known about a tool before it is called.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Meta {
    /// Stable and namespaced: `fs.read`, `mcp.github.create_issue`.
    pub id: String,
    /// What the model calls: at most 64 of `[A-Za-z0-9_-]`.
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    pub source: Source,
    pub network: Network,
    pub sandbox: Confined,
    /// Where it was defined: a file, an MCP server and its URL, a skill folder.
    pub provenance: String,
    #[serde(flatten)]
    pub state: State,
}

impl Meta {
    /// A ready, offline-capable, pure tool; adjust with the builder methods.
    pub fn new(id: impl Into<String>, description: impl Into<String>, input_schema: Value, source: Source) -> Self {
        let id = id.into();
        Self {
            name: model_name(&id),
            id,
            description: description.into(),
            input_schema,
            output_schema: None,
            source,
            network: Network::None,
            sandbox: Confined::None,
            provenance: "built in".into(),
            state: State::Ready,
        }
    }

    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn network(mut self, n: Network) -> Self {
        self.network = n;
        self
    }

    pub fn sandbox(mut self, s: Confined) -> Self {
        self.sandbox = s;
        self
    }

    pub fn provenance(mut self, p: impl Into<String>) -> Self {
        self.provenance = p.into();
        self
    }

    pub fn state(mut self, s: State) -> Self {
        self.state = s;
        self
    }
}

/// The model-facing name for an id: `fs.read` becomes `fs_read`.
pub fn model_name(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(MAX_NAME).collect()
}

/// One piece of a tool's result. Images and audio are kept as they are, so a
/// model that takes them gets them; the provider layer drops what a model
/// cannot take and says so.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(String),
    /// Base64 data.
    Image { mime_type: String, data: String },
    /// Base64 data.
    Audio { mime_type: String, data: String },
    ResourceLink { uri: String, name: String },
    /// Structured output (MCP `structuredContent`, courier JSON).
    Json(Value),
}

/// What a tool call produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    /// One line for the transcript and the cockpit.
    pub summary: String,
    pub content: Vec<Content>,
}

impl Outcome {
    pub fn ok(summary: impl Into<String>, text: impl Into<String>) -> Self {
        Self { ok: true, summary: summary.into(), content: vec![Content::Text(text.into())] }
    }

    /// A failure; its first line is the summary.
    pub fn err(msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self { ok: false, summary: first_line(&msg), content: vec![Content::Text(msg)] }
    }

    pub fn failed(summary: impl Into<String>, text: impl Into<String>) -> Self {
        Self { ok: false, summary: summary.into(), content: vec![Content::Text(text.into())] }
    }

    /// Everything as text for the model: text as is, structured output as
    /// JSON, and a one-line note for each piece that is not text.
    pub fn text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for c in &self.content {
            match c {
                Content::Text(t) => parts.push(t.clone()),
                Content::Image { mime_type, data } => parts.push(format!("[image: {mime_type}, {} bytes]", data.len() / 4 * 3)),
                Content::Audio { mime_type, data } => {
                    parts.push(format!("[audio: {mime_type}, {} bytes not shown]", data.len() / 4 * 3))
                }
                Content::ResourceLink { uri, name } if name.is_empty() => parts.push(format!("[resource link: {uri}]")),
                Content::ResourceLink { uri, name } => parts.push(format!("[resource link: {name} {uri}]")),
                Content::Json(v) => parts.push(v.to_string()),
            }
        }
        parts.join("\n")
    }

    /// The images, as (MIME type, base64 data).
    pub fn images(&self) -> Vec<(String, String)> {
        self.content
            .iter()
            .filter_map(|c| match c {
                Content::Image { mime_type, data } => Some((mime_type.clone(), data.clone())),
                _ => None,
            })
            .collect()
    }

    /// Append text (hook feedback, notes).
    pub fn push_text(&mut self, s: &str) {
        match self.content.last_mut() {
            Some(Content::Text(t)) => t.push_str(s),
            _ => self.content.push(Content::Text(s.trim_start_matches('\n').to_owned())),
        }
    }

    /// Rewrite every text piece (and structured output, as text) with `f`.
    pub fn map_text(&mut self, f: &dyn Fn(&str) -> String) {
        self.summary = f(&self.summary);
        for c in &mut self.content {
            match c {
                Content::Text(t) => *t = f(t),
                Content::Json(v) => {
                    let s = v.to_string();
                    let out = f(&s);
                    if out != s {
                        *c = Content::Text(out);
                    }
                }
                _ => {}
            }
        }
    }

    /// Keep at most `max` bytes of text in all.
    pub fn truncate(&mut self, max: usize) {
        let mut left = max;
        for c in &mut self.content {
            if let Content::Text(t) = c {
                if t.len() > left {
                    *t = crate::truncate(t, left);
                }
                left = left.saturating_sub(t.len());
            }
        }
    }
}

/// The first non-empty line, cut to 120 characters.
pub fn first_line(s: &str) -> String {
    let l = s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim_end();
    if l.chars().count() > 120 { format!("{}…", l.chars().take(119).collect::<String>()) } else { l.to_owned() }
}

/// What a tool gets when it is called.
pub struct CallCx<'a> {
    pub cwd: &'a Path,
    pub dirs: &'a crate::Dirs,
    /// The session id.
    pub session: &'a str,
    /// The id of this call, for progress and events.
    pub call_id: &'a str,
    pub http: &'a reqwest::Client,
    /// The session's secrets, to use by reference. Never put a value in
    /// what the call returns.
    pub secrets: &'a secret::Vault,
    /// Progress, questions for the user, events. Stopping a turn drops the
    /// call's future, which reaches every tool: child processes are killed
    /// and requests abandoned.
    pub host: &'a mut dyn Host,
}

/// Something the model can call.
pub trait Tool: Send + Sync {
    fn meta(&self) -> &Meta;

    /// What permission rules match for this input, e.g. the path of
    /// `fs.write(src/main.rs)`. Empty when the tool has no subject.
    fn subject(&self, _input: &Value) -> String {
        String::new()
    }

    /// One line describing a call, for tool rows. Default: the subject.
    fn summary(&self, input: &Value) -> String {
        let s = first_line(&self.subject(input));
        if s.is_empty() { self.meta().id.clone() } else { s }
    }

    /// The subject glob "always allow" would save. Default: the exact
    /// subject, or `*` when there is none.
    fn always(&self, subject: &str) -> String {
        if subject.is_empty() || subject.contains(['*', '?', '[', '{', ')']) { "*".into() } else { subject.to_owned() }
    }

    /// A reason to ask the user about this call even when a rule allows
    /// it, e.g. a secret too weak to be one.
    fn confirm(&self, _input: &Value) -> Option<String> {
        None
    }

    /// The input as events and the transcript may show it. Default: as is.
    fn public_input(&self, input: &Value) -> Value {
        input.clone()
    }

    /// Offered to the model. False for aliases kept for older sessions.
    fn listed(&self) -> bool {
        true
    }

    /// What loading this tool pre-approves (a skill's `allowed-tools`).
    fn grant(&self) -> Option<skill::Grant> {
        None
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome>;
}

/// A source that offers no tools right now, and why (an MCP server that did
/// not start, a file waiting for approval).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Note {
    pub label: String,
    #[serde(flatten)]
    pub state: State,
}

/// Every tool of a session.
#[derive(Default, Clone)]
pub struct Registry {
    tools: Vec<Arc<dyn Tool>>,
    /// Model-facing name or id → index.
    index: HashMap<String, usize>,
    /// States set from outside a tool, by id (offline).
    overrides: HashMap<String, State>,
    pub notes: Vec<Note>,
    /// Tools left out because their name or id was taken.
    pub warnings: Vec<String>,
}

/// Names older sessions and rules use, and the ids they mean now.
pub fn legacy_id(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" => "fs.read",
        "write" => "fs.write",
        "edit" => "fs.edit",
        "glob" => "fs.glob",
        "grep" => "fs.grep",
        "bash" => "shell.sandboxed",
        "task" => "agent.task",
        _ => return None,
    })
}

/// A short label for a tool row: `read` for `fs.read`, `shell` for the
/// sandboxed shell, `task` for a subagent; other ids as they are.
pub fn short(id: &str) -> &str {
    match id {
        "shell.sandboxed" => "shell",
        "agent.task" => "task",
        _ => id.strip_prefix("fs.").unwrap_or(id),
    }
}

/// The id and one-line summary of a call found in a saved history, where
/// only the model-facing name is known and the registry of that time is
/// gone. Covers the tools whose names can be read back; others keep their
/// name.
pub fn replay(name: &str, input: &Value) -> (String, String) {
    let id = if let Some(id) = legacy_id(name) {
        id.to_owned()
    } else if let Some(rest) = name.strip_prefix(mcp::PREFIX) {
        match rest.split_once("__") {
            Some((server, tool)) => format!("mcp.{server}.{tool}"),
            None => format!("mcp.{rest}"),
        }
    } else if name == skill::LOADER {
        input["name"].as_str().map(skill::tool_id).unwrap_or_else(|| name.to_owned())
    } else {
        let split = |prefix: &str| name.strip_prefix(prefix).map(|rest| format!("{}.{rest}", prefix.trim_end_matches('_')));
        ["fs_", "shell_", "agent_", "skill_", "secret_", "courier_"].iter().find_map(|p| split(p)).unwrap_or_else(|| name.to_owned())
    };
    let key = match id.as_str() {
        "fs.read" | "fs.write" | "fs.edit" => "path",
        "fs.glob" | "fs.grep" => "pattern",
        "shell.sandboxed" | "shell.user" => "command",
        "agent.task" => "description",
        _ => "",
    };
    let summary = match input[key].as_str() {
        Some(s) if !s.is_empty() => first_line(s),
        _ if id.starts_with("mcp.") => first_line(&mcp::args_summary(input)),
        _ => String::new(),
    };
    let summary = if summary.is_empty() { id.clone() } else { summary };
    (id, summary)
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a tool. One whose id or name is taken is left out with a warning.
    pub fn add(&mut self, tool: Arc<dyn Tool>) -> bool {
        let m = tool.meta();
        if self.index.contains_key(&m.id) || self.index.contains_key(&m.name) {
            self.warnings.push(format!("tool `{}` skipped; `{}` is taken", m.id, m.name));
            return false;
        }
        let i = self.tools.len();
        self.index.insert(m.id.clone(), i);
        self.index.insert(m.name.clone(), i);
        self.tools.push(tool);
        true
    }

    pub fn note(&mut self, label: impl Into<String>, state: State) {
        self.notes.push(Note { label: label.into(), state });
    }

    /// Look a tool up by the name the model used, its id, or a name from an
    /// older session (`read`, `bash`).
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        let i = self.index.get(name).or_else(|| self.index.get(legacy_id(name)?))?;
        self.tools.get(*i)
    }

    /// The tool a call means: [`get`](Self::get), except that a call of the
    /// by-name skill loader goes to that skill's own tool, so permission
    /// rules and events see `skill.<name>`.
    pub fn resolve(&self, name: &str, input: &Value) -> Option<&Arc<dyn Tool>> {
        let tool = self.get(name)?;
        if tool.meta().id == skill::LOADER
            && let Some(own) = input["name"].as_str().and_then(|n| self.get(&skill::tool_id(n)))
        {
            return Some(own);
        }
        Some(tool)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.iter()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Keep only the tools `keep` accepts.
    pub fn retain(&mut self, keep: impl Fn(&Meta) -> bool) {
        let tools: Vec<_> = std::mem::take(&mut self.tools).into_iter().filter(|t| keep(t.meta())).collect();
        self.index.clear();
        for (i, t) in tools.iter().enumerate() {
            self.index.insert(t.meta().id.clone(), i);
            self.index.insert(t.meta().name.clone(), i);
        }
        self.tools = tools;
    }

    /// Whether `tool` can run now: its own state, unless the registry marked
    /// it (offline).
    pub fn state(&self, tool: &dyn Tool) -> State {
        let m = tool.meta();
        match (&m.state, self.overrides.get(&m.id)) {
            (State::Ready, Some(s)) => s.clone(),
            (s, _) => s.clone(),
        }
    }

    /// Mark the tools that need a network that is not there as offline.
    pub fn mark_offline(&mut self, reach: Reach) {
        for t in &self.tools {
            let m = t.meta();
            let cut_off = match m.network {
                Network::None => false,
                Network::Lan => !reach.lan,
                Network::Internet => !reach.internet,
            };
            if cut_off {
                self.overrides.insert(m.id.clone(), State::Offline("no network".into()));
            }
        }
    }

    /// What the model is offered. A tool that cannot run now is still
    /// listed, with the reason, so the model does not invent a substitute.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .filter(|t| t.listed())
            .map(|t| {
                let m = t.meta();
                let description = match self.state(t.as_ref()) {
                    State::Ready => m.description.clone(),
                    s => format!("[UNAVAILABLE - {}] {}", s.label(), m.description),
                };
                ToolSpec { name: m.name.clone(), description, schema: m.input_schema.clone() }
            })
            .collect()
    }

    /// Every listed tool, with the state it is in now.
    pub fn metas(&self) -> Vec<Meta> {
        self.tools.iter().filter(|t| t.listed()).map(|t| t.meta().clone().state(self.state(t.as_ref()))).collect()
    }

    pub fn tally(&self) -> Tally {
        let mut t = Tally::default();
        for tool in self.tools.iter().filter(|t| t.listed()) {
            let m = tool.meta();
            match &self.state(tool.as_ref()) {
                State::Ready => t.ready += 1,
                State::Offline(_) => t.offline += 1,
                State::Down(r) => t.down.push(format!("{}: {r}", m.id)),
                State::Untrusted(_) => t.untrusted += 1,
            }
        }
        for n in &self.notes {
            match &n.state {
                State::Ready => {}
                State::Offline(_) => t.offline += 1,
                State::Down(r) => t.down.push(format!("{}: {r}", n.label)),
                State::Untrusted(_) => t.untrusted += 1,
            }
        }
        t
    }
}

/// Which networks can be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    pub lan: bool,
    pub internet: bool,
}

impl Reach {
    /// No network at all (`thor --offline`).
    pub fn none() -> Self {
        Self { lan: false, internet: false }
    }

    pub fn all() -> Self {
        Self { lan: true, internet: true }
    }

    /// Ask the routing table, without sending anything: connecting a UDP
    /// socket only picks a route. No route to a public address means no
    /// internet; no route to any private range either means no network.
    pub fn detect() -> Self {
        let routed = |addr: &str| std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect(addr)).is_ok();
        let internet = routed("1.1.1.1:53");
        let lan = internet || ["192.168.255.254:9", "10.255.255.254:9", "172.31.255.254:9"].iter().any(|a| routed(a));
        Self { lan, internet }
    }
}

/// Counts for the `TOOLS` reading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Tally {
    pub ready: usize,
    pub offline: usize,
    /// `github: 401`, one per tool or source that is down.
    pub down: Vec<String>,
    pub untrusted: usize,
}

impl Tally {
    /// `23 READY · 1 DOWN (github: 401) · 2 NEED APPROVAL`, the first
    /// problem named.
    pub fn reading(&self) -> String {
        let mut parts = vec![format!("{} READY", self.ready)];
        if self.offline > 0 {
            parts.push(format!("{} OFFLINE (no network)", self.offline));
        }
        if let Some(first) = self.down.first() {
            parts.push(format!("{} DOWN ({})", self.down.len(), first_line(first)));
        }
        if self.untrusted > 0 {
            parts.push(format!("{} NEED APPROVAL", self.untrusted));
        }
        parts.join(" · ")
    }

    /// Nothing is offline, down or waiting.
    pub fn all_ready(&self) -> bool {
        self.offline == 0 && self.down.is_empty() && self.untrusted == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixed(Meta);
    impl Tool for Fixed {
        fn meta(&self) -> &Meta {
            &self.0
        }
        fn call<'a>(&'a self, _: &'a mut CallCx<'_>, _: Value) -> BoxFuture<'a, Outcome> {
            Box::pin(async { Outcome::ok("ok", "done") })
        }
    }

    fn tool(id: &str) -> Arc<dyn Tool> {
        Arc::new(Fixed(Meta::new(id, "does a thing", json!({"type": "object"}), Source::System)))
    }

    #[test]
    fn names_fit_every_provider() {
        assert_eq!(model_name("fs.read"), "fs_read");
        assert_eq!(model_name("courier.github.issues.create"), "courier_github_issues_create");
        assert_eq!(model_name(&"x".repeat(80)).len(), MAX_NAME);
    }

    #[test]
    fn finds_tools_by_name_id_and_old_name() {
        let mut r = Registry::new();
        assert!(r.add(tool("fs.read")));
        assert!(r.add(tool("shell.sandboxed")));
        assert!(!r.add(tool("fs.read")), "a taken id is left out");
        assert_eq!(r.warnings.len(), 1);
        for name in ["fs.read", "fs_read", "read"] {
            assert_eq!(r.get(name).unwrap().meta().id, "fs.read", "{name}");
        }
        assert_eq!(r.get("bash").unwrap().meta().id, "shell.sandboxed");
        assert!(r.get("nope").is_none());
        r.retain(|m| m.id != "fs.read");
        assert!(r.get("read").is_none() && r.get("bash").is_some());
    }

    #[test]
    fn replays_calls_from_saved_histories() {
        assert_eq!(replay("bash", &json!({"command": "ls -la"})), ("shell.sandboxed".into(), "ls -la".into()));
        assert_eq!(replay("fs_write", &json!({"path": "a.rs"})), ("fs.write".into(), "a.rs".into()));
        assert_eq!(replay("shell_user", &json!({"command": "brew list"})), ("shell.user".into(), "brew list".into()));
        assert_eq!(replay("mcp__github__get_issue", &json!({"n": 1})), ("mcp.github.get_issue".into(), "{\"n\":1}".into()));
        assert_eq!(replay("skill", &json!({"name": "pdf"})), ("skill.pdf".into(), "skill.pdf".into()));
        assert_eq!(replay("skill_pdf", &json!({})), ("skill.pdf".into(), "skill.pdf".into()));
        assert_eq!(replay("task", &json!({"description": "find it"})), ("agent.task".into(), "find it".into()));
        assert_eq!(replay("something_else", &json!({})).0, "something_else");
    }

    #[test]
    fn unavailable_tools_are_listed_with_the_reason() {
        let mut r = Registry::new();
        r.add(tool("fs.read"));
        r.add(Arc::new(Fixed(Meta::new("courier.request", "HTTP", json!({}), Source::Courier).network(Network::Internet))));
        r.add(Arc::new(Fixed(Meta::new("mcp.nas.list", "LAN", json!({}), Source::Mcp).network(Network::Lan))));
        r.mark_offline(Reach { lan: true, internet: false });
        r.note("mcp github", State::Down("401".into()));
        r.note("project .mcp.json", State::Untrusted("not approved".into()));
        let specs = r.specs();
        assert_eq!(specs[0].description, "does a thing");
        assert_eq!(specs[1].description, "[UNAVAILABLE - offline: no network] HTTP");
        let t = r.tally();
        assert_eq!(specs[2].description, "LAN", "the LAN is still there");
        assert_eq!(t.reading(), "2 READY · 1 OFFLINE (no network) · 1 DOWN (mcp github: 401) · 1 NEED APPROVAL");
        assert_eq!(r.metas()[1].state, State::Offline("no network".into()));
        assert!(!t.all_ready());
        assert_eq!(Registry::new().tally().reading(), "0 READY");
    }

    #[test]
    fn outcome_text_keeps_every_piece() {
        let mut o = Outcome {
            ok: true,
            summary: "s".into(),
            content: vec![
                Content::Text("hello".into()),
                Content::Image { mime_type: "image/png".into(), data: "AAAA".into() },
                Content::Json(json!({"a": 1})),
            ],
        };
        assert_eq!(o.text(), "hello\n[image: image/png, 3 bytes]\n{\"a\":1}");
        assert_eq!(o.images(), [("image/png".to_owned(), "AAAA".to_owned())]);
        o.push_text("\n\nnote");
        assert!(o.text().ends_with("\nnote"));
        o.map_text(&|s| s.replace("hello", "[x]"));
        assert!(o.text().starts_with("[x]"));
        let mut long = Outcome::ok("s", "x".repeat(100));
        long.truncate(10);
        assert!(long.text().starts_with("xxxxxxxxxx\n… truncated 90 bytes"));
        assert_eq!(Outcome::err("bad thing\nmore").summary, "bad thing");
    }
}
