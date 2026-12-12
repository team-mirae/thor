//! The session store shared by every interface: `thor` in the terminal, the
//! web UI through `thord`, and editors through `thor acp`. One person, one
//! store: a session started in one interface can be continued in another.
//!
//! Layout, in `$XDG_DATA_HOME/thor/sessions` (else `~/.local/share/thor/sessions`):
//!
//! - `<id>.json`: [`Saved`], the session's metadata and model history,
//!   replaced atomically (written to a temp file, then renamed).
//! - `<id>.events.jsonl`: the append-only event log, one [`Event`] per line,
//!   `seq` contiguous from 1.
//! - `<id>.lock`: present while some interface runs a turn on the session
//!   ([`TurnLock`]). It names the process; a lock whose process is gone is stale.

use crate::events::{Event, EventKind, StopReason};
use crate::provider::{Block, Message, Role};
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Idle,
    Running,
    Waiting,
    Stopped,
    Error,
}

/// Which interface last ran a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interface {
    /// `thor` in a terminal.
    Cli,
    /// The web UI, through `thord`. Sessions saved before this field existed
    /// were all thord's.
    #[default]
    Web,
    /// An editor, through `thor acp`.
    Acp,
}

impl Interface {
    /// The program a person would recognise, for messages.
    pub fn program(self) -> &'static str {
        match self {
            Interface::Cli => "thor",
            Interface::Web => "thord",
            Interface::Acp => "thor acp",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// A session's metadata: the `session` object of the HTTP API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub title: String,
    pub endpoint: String,
    /// The model the session last used; empty if unknown.
    #[serde(default)]
    pub model: String,
    pub cwd: String,
    pub state: State,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub interface: Interface,
}

impl Meta {
    pub fn new(id: &str, endpoint: &str, model: &str, cwd: &Path, interface: Interface) -> Self {
        let now = crate::now_rfc3339();
        Self {
            id: id.to_owned(),
            title: String::new(),
            endpoint: endpoint.to_owned(),
            model: model.to_owned(),
            cwd: cwd.display().to_string(),
            state: State::Idle,
            created_at: now.clone(),
            updated_at: now,
            usage: Usage::default(),
            interface,
        }
    }

    /// Copy what the agent knows (endpoint, model, cwd, usage, title) into
    /// the metadata and stamp it updated.
    pub fn update_from(&mut self, agent: &crate::agent::Agent) {
        self.endpoint = agent.endpoint.name.clone();
        self.model = agent.endpoint.model().to_owned();
        self.cwd = agent.cwd.display().to_string();
        self.usage = Usage { input_tokens: agent.usage.input_tokens, output_tokens: agent.usage.output_tokens };
        if self.title.is_empty() {
            self.title = title_of(&agent.history);
        }
        self.updated_at = crate::now_rfc3339();
    }
}

/// What is saved in `<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    pub session: Meta,
    #[serde(default)]
    pub history: Vec<Message>,
}

impl Saved {
    /// Restore the saved history and usage into an agent, and the saved
    /// model when the agent is on the same endpoint.
    pub fn restore_into(&self, agent: &mut crate::agent::Agent) {
        agent.history = self.history.clone();
        agent.repair();
        agent.usage.input_tokens = self.session.usage.input_tokens;
        agent.usage.output_tokens = self.session.usage.output_tokens;
        agent.session_id = self.session.id.clone();
        if agent.endpoint.name == self.session.endpoint && !self.session.model.is_empty() {
            agent.endpoint.model = Some(self.session.model.clone());
        }
    }
}

/// A session title from the user's first message: its first non-blank
/// line, at most 60 characters.
pub fn title_from(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 60 {
        format!("{}…", line.chars().take(59).collect::<String>())
    } else {
        line.to_owned()
    }
}

/// [`title_from`] the first user text in a history.
pub fn title_of(history: &[Message]) -> String {
    history
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            Block::Text { text } => Some(title_from(text)),
            _ => None,
        })
        .unwrap_or_default()
}

/// Events that retell a history: user messages, assistant text, tool calls
/// and their results, with a `turn_done` closing each user turn. Used to
/// import sessions saved without an event log, and to replay them.
pub fn events_from_history(history: &[Message]) -> Vec<EventKind> {
    let mut out = Vec::new();
    let mut open = false;
    for m in history {
        for b in &m.content {
            match (m.role, b) {
                (Role::User, Block::Text { text }) => {
                    if open {
                        out.push(EventKind::TurnDone { stop_reason: StopReason::EndTurn });
                    }
                    out.push(EventKind::UserMessage { text: text.clone() });
                    open = true;
                }
                (Role::Assistant, Block::Text { text }) => out.push(EventKind::TextDelta { text: text.clone() }),
                (_, Block::ToolUse { id, name, input }) => out.push(EventKind::ToolCall {
                    call_id: id.clone(),
                    tool: name.clone(),
                    summary: crate::tools::call_summary(name, input),
                    input: input.clone(),
                }),
                (_, Block::ToolResult { tool_use_id, content, is_error }) => out.push(EventKind::ToolResult {
                    call_id: tool_use_id.clone(),
                    ok: !is_error,
                    summary: if *is_error { "error".into() } else { "ok".into() },
                    output: crate::truncate(content, crate::agent::EVENT_OUTPUT_MAX),
                }),
            }
        }
    }
    if open {
        out.push(EventKind::TurnDone { stop_reason: StopReason::EndTurn });
    }
    out
}

/// The process holding a session's turn lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub pid: u32,
    pub interface: Interface,
}

impl Holder {
    /// This process, as `interface`.
    pub fn me(interface: Interface) -> Self {
        Self { pid: std::process::id(), interface }
    }

    pub fn is_me(&self) -> bool {
        self.pid == std::process::id()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("give a session id (see `thor sessions`)")]
    NoId,
    #[error("no saved session matches `{0}` (see `thor sessions`)")]
    NotFound(String),
    #[error("`{0}` matches {1} sessions; give more of the id")]
    Ambiguous(String, usize),
    #[error("session {id} is running in {} (pid {})", holder.interface.program(), holder.pid)]
    Locked { id: String, holder: Holder },
    #[error("{}: {err}", path.display())]
    Io { path: PathBuf, err: String },
}

impl StoreError {
    fn io(path: &Path, err: impl std::fmt::Display) -> Self {
        Self::Io { path: path.to_owned(), err: err.to_string() }
    }
}

/// Held while an interface runs a turn on a session; removing `<id>.lock`
/// when dropped.
#[derive(Debug)]
pub struct TurnLock {
    path: PathBuf,
    holder: Holder,
}

impl TurnLock {
    pub fn holder(&self) -> Holder {
        self.holder
    }
}

impl Drop for TurnLock {
    fn drop(&mut self) {
        // Only remove the file if it is still ours.
        if read_holder(&self.path) == Some(self.holder) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether a process with this pid exists.
pub fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists; nothing is sent.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn read_holder(path: &Path) -> Option<Holder> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Cheap fingerprint of a session's files, to notice changes made by other
/// processes without reading them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stamp {
    pub json_modified: Option<std::time::SystemTime>,
    pub json_len: u64,
    pub events_len: u64,
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

/// Where sessions live: `$XDG_DATA_HOME/thor/sessions`, else
/// `~/.local/share/thor/sessions`.
pub fn default_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::home_dir().map(|h| h.join(".local/share")))?;
    Some(base.join("thor/sessions"))
}

impl Store {
    /// The store at `dir`, created if missing. Nothing else is touched.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| StoreError::io(&dir, e))?;
        Ok(Self { dir })
    }

    /// The store at [`default_dir`], with sessions from the old CLI-only
    /// store (`thor/cli`, next to it) imported on first use.
    pub fn open_default() -> Result<Self, StoreError> {
        let dir = default_dir().ok_or_else(|| StoreError::io(Path::new("~"), "neither $XDG_DATA_HOME nor $HOME is set"))?;
        let store = Self::open(&dir)?;
        if let Some(legacy) = dir.parent().map(|p| p.join("cli")) {
            match store.import_legacy_cli(&legacy) {
                Ok(0) => {}
                Ok(n) => eprintln!(
                    "thor: imported {n} saved CLI session(s) from {} into {} (old files kept in {}.migrated)",
                    legacy.display(),
                    dir.display(),
                    legacy.display()
                ),
                Err(e) => eprintln!("thor: could not import old CLI sessions: {e}"),
            }
        }
        Ok(store)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn json_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn events_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.events.jsonl"))
    }

    fn lock_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.lock"))
    }

    /// Ids of every saved session.
    pub fn ids(&self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        rd.flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let id = name.to_str()?.strip_suffix(".json")?;
                (!id.is_empty() && !id.contains('.')).then(|| id.to_owned())
            })
            .collect()
    }

    pub fn exists(&self, id: &str) -> bool {
        self.json_path(id).exists()
    }

    /// A fresh 8-hex-digit id not used by any saved session.
    pub fn new_id(&self) -> String {
        loop {
            let id = random_id();
            if !self.exists(&id) && !self.events_path(&id).exists() {
                return id;
            }
        }
    }

    /// Load a session. A turn recorded as running whose lock is gone (the
    /// process died) reads as `stopped`.
    pub fn load(&self, id: &str) -> Result<Saved, StoreError> {
        let path = self.json_path(id);
        let bytes = std::fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StoreError::NotFound(id.to_owned()),
            _ => StoreError::io(&path, e),
        })?;
        let mut saved: Saved = serde_json::from_slice(&bytes).map_err(|e| StoreError::io(&path, e))?;
        if matches!(saved.session.state, State::Running | State::Waiting) && self.holder(id).is_none() {
            saved.session.state = State::Stopped;
        }
        Ok(saved)
    }

    /// Load by id or unique id prefix. An exact id wins.
    pub fn find(&self, prefix: &str) -> Result<Saved, StoreError> {
        let ids = self.ids();
        let id = pick(prefix, &ids)?;
        self.load(&id)
    }

    /// Replace `<id>.json` atomically.
    pub fn save(&self, saved: &Saved) -> Result<(), StoreError> {
        let path = self.json_path(&saved.session.id);
        let tmp = self.dir.join(format!(".{}.json.{}.tmp", saved.session.id, std::process::id()));
        let bytes = serde_json::to_vec_pretty(saved).map_err(|e| StoreError::io(&path, e))?;
        std::fs::write(&tmp, bytes).map_err(|e| StoreError::io(&tmp, e))?;
        std::fs::rename(&tmp, &path).map_err(|e| StoreError::io(&path, e))
    }

    /// Every saved session's metadata, most recently updated first.
    pub fn list(&self) -> Vec<Meta> {
        let mut v: Vec<Meta> = self.ids().iter().filter_map(|id| self.load(id).ok()).map(|s| s.session).collect();
        v.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(b.id.cmp(&a.id)));
        v
    }

    /// The whole event log.
    pub fn read_events(&self, id: &str) -> Vec<Event> {
        self.read_events_from(id, 0, 1).0
    }

    /// Events from byte `offset` on, starting at seq `next_seq`. Returns the
    /// events and the offset after the last complete line read. Lines that
    /// do not parse are skipped (a write cut short by a crash); a gap in
    /// `seq` ends the read so the log stays contiguous.
    pub fn read_events_from(&self, id: &str, offset: u64, next_seq: u64) -> (Vec<Event>, u64) {
        let mut out = Vec::new();
        let Ok(mut f) = std::fs::File::open(self.events_path(id)) else { return (out, offset) };
        if f.seek(std::io::SeekFrom::Start(offset)).is_err() {
            return (out, offset);
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            return (out, offset);
        }
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else { return (out, offset) };
        let mut next = next_seq;
        let mut consumed = 0;
        for line in buf[..end + 1].split_inclusive(|b| *b == b'\n') {
            match serde_json::from_slice::<Event>(line) {
                Ok(e) if e.seq == next => {
                    out.push(e);
                    next += 1;
                }
                Ok(e) if e.seq < next => {}
                Ok(_) => break,
                Err(_) => {}
            }
            consumed += line.len();
        }
        (out, offset + consumed as u64)
    }

    /// Append one event to the log.
    pub fn append_event(&self, id: &str, ev: &Event) -> Result<(), StoreError> {
        let path = self.events_path(id);
        let io = |e: std::io::Error| StoreError::io(&path, e);
        let mut f = std::fs::OpenOptions::new().create(true).append(true).read(true).open(&path).map_err(io)?;
        let mut line = Vec::new();
        // Start on a fresh line if an earlier write was cut short.
        let len = f.metadata().map_err(io)?.len();
        if len > 0 {
            let mut last = [0u8];
            f.seek(std::io::SeekFrom::Start(len - 1)).map_err(io)?;
            f.read_exact(&mut last).map_err(io)?;
            if last[0] != b'\n' {
                line.push(b'\n');
            }
        }
        line.extend(serde_json::to_vec(ev).map_err(|e| StoreError::io(&path, e))?);
        line.push(b'\n');
        f.write_all(&line).map_err(io)
    }

    /// Take the turn lock for `id`. Fails with [`StoreError::Locked`] while a
    /// live process holds it; a lock left by a dead process is replaced.
    pub fn lock(&self, id: &str, interface: Interface) -> Result<TurnLock, StoreError> {
        let path = self.lock_path(id);
        let me = Holder::me(interface);
        for _ in 0..50 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    let bytes = serde_json::to_vec(&me).map_err(|e| StoreError::io(&path, e))?;
                    f.write_all(&bytes).map_err(|e| StoreError::io(&path, e))?;
                    return Ok(TurnLock { path, holder: me });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match read_holder(&path) {
                    Some(h) if pid_alive(h.pid) => return Err(StoreError::Locked { id: id.to_owned(), holder: h }),
                    Some(stale) => {
                        // Remove it only if it is still the stale one.
                        if read_holder(&path) == Some(stale) {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                    None => {
                        // Being written right now, or garbage left by a crash.
                        let old = std::fs::metadata(&path)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .is_some_and(|age| age > std::time::Duration::from_secs(2));
                        if old {
                            let _ = std::fs::remove_file(&path);
                        } else {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                },
                Err(e) => return Err(StoreError::io(&path, e)),
            }
        }
        Err(StoreError::io(&path, "could not take the lock"))
    }

    /// The live process running a turn on `id`, if any.
    pub fn holder(&self, id: &str) -> Option<Holder> {
        read_holder(&self.lock_path(id)).filter(|h| pid_alive(h.pid))
    }

    pub fn stamp(&self, id: &str) -> Stamp {
        let json = std::fs::metadata(self.json_path(id)).ok();
        Stamp {
            json_modified: json.as_ref().and_then(|m| m.modified().ok()),
            json_len: json.map(|m| m.len()).unwrap_or(0),
            events_len: std::fs::metadata(self.events_path(id)).map(|m| m.len()).unwrap_or(0),
        }
    }

    /// Import sessions saved by older `thor` versions in `legacy`
    /// (`<id>.json` each, history and totals only), then rename that
    /// directory to `<legacy>.migrated`. Each gets events retold from its
    /// history. Sessions whose id is already in the store are skipped.
    /// Returns how many were imported; 0 if there is no such directory.
    pub fn import_legacy_cli(&self, legacy: &Path) -> Result<usize, StoreError> {
        if !legacy.is_dir() {
            return Ok(0);
        }
        // Claim the directory first, so two processes never both import it.
        let claimed = legacy.with_file_name(format!(
            "{}.migrated",
            legacy.file_name().and_then(|n| n.to_str()).unwrap_or("cli")
        ));
        if claimed.exists() {
            return Ok(0);
        }
        if std::fs::rename(legacy, &claimed).is_err() {
            return Ok(0);
        }
        let mut n = 0;
        let rd = std::fs::read_dir(&claimed).map_err(|e| StoreError::io(&claimed, e))?;
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(old) = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<LegacyCli>(&b).ok()) else {
                eprintln!("thor: skipped unreadable old session {}", p.display());
                continue;
            };
            if old.id.is_empty() || self.exists(&old.id) {
                continue;
            }
            let title = if old.title.is_empty() { title_of(&old.history) } else { old.title };
            let session = Meta {
                id: old.id.clone(),
                title,
                endpoint: old.endpoint,
                model: String::new(),
                cwd: old.cwd.display().to_string(),
                state: State::Idle,
                created_at: old.created_at,
                updated_at: old.updated_at.clone(),
                usage: Usage { input_tokens: old.input_tokens, output_tokens: old.output_tokens },
                interface: Interface::Cli,
            };
            for (i, kind) in events_from_history(&old.history).into_iter().enumerate() {
                let ev = Event { seq: i as u64 + 1, at: old.updated_at.clone(), kind };
                self.append_event(&old.id, &ev)?;
            }
            self.save(&Saved { session, history: old.history })?;
            n += 1;
        }
        Ok(n)
    }
}

/// A session file of the old CLI-only store.
#[derive(Deserialize)]
struct LegacyCli {
    id: String,
    #[serde(default)]
    title: String,
    endpoint: String,
    cwd: PathBuf,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    history: Vec<Message>,
}

/// An exact id wins; otherwise the prefix must match exactly one id.
fn pick(prefix: &str, ids: &[String]) -> Result<String, StoreError> {
    if prefix.is_empty() {
        return Err(StoreError::NoId);
    }
    if ids.iter().any(|i| i == prefix) {
        return Ok(prefix.to_owned());
    }
    let hits: Vec<&String> = ids.iter().filter(|i| i.starts_with(prefix)).collect();
    match hits.as_slice() {
        [] => Err(StoreError::NotFound(prefix.to_owned())),
        [one] => Ok((*one).clone()),
        many => Err(StoreError::Ambiguous(prefix.to_owned(), many.len())),
    }
}

fn random_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    h.write_u32(std::process::id());
    format!("{:08x}", h.finish() as u32)
}

/// Appends a session's events with contiguous `seq`, for interfaces that do
/// not keep the log in memory (the CLI and ACP).
#[derive(Debug, Clone)]
pub struct Recorder {
    store: Store,
    id: String,
    last: u64,
}

impl Recorder {
    /// Continue the log of `id` after its last stored event.
    pub fn open(store: &Store, id: &str) -> Self {
        let last = store.read_events(id).last().map(|e| e.seq).unwrap_or(0);
        Self { store: store.clone(), id: id.to_owned(), last }
    }

    /// The last seq written.
    pub fn last_seq(&self) -> u64 {
        self.last
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn record(&mut self, kind: EventKind) -> Result<Event, StoreError> {
        let ev = Event { seq: self.last + 1, at: crate::now_rfc3339(), kind };
        self.store.append_event(&self.id, &ev)?;
        self.last = ev.seq;
        Ok(ev)
    }
}

/// What an interface does at the start of a turn, holding the lock: if
/// another interface changed the session since `recorder` last wrote,
/// reload the history into `agent` and continue the log after the newest
/// event. Returns true if it reloaded.
pub fn sync_before_turn(store: &Store, agent: &mut crate::agent::Agent, recorder: &mut Recorder, meta: &mut Meta) -> bool {
    let fresh = Recorder::open(store, &recorder.id);
    if fresh.last == recorder.last {
        return false;
    }
    *recorder = fresh;
    if let Ok(saved) = store.load(&recorder.id) {
        saved.restore_into(agent);
        let state = meta.state;
        *meta = saved.session;
        meta.state = state;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("thor-store-{tag}-{}-{}", std::process::id(), random_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn history() -> Vec<Message> {
        vec![
            Message::user_text("fix the bug\nplease"),
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Text { text: "Looking.".into() },
                    Block::ToolUse { id: "c1".into(), name: "bash".into(), input: serde_json::json!({"command": "ls"}) },
                ],
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult { tool_use_id: "c1".into(), content: "a.rs".into(), is_error: false }],
            },
            Message { role: Role::Assistant, content: vec![Block::Text { text: "Fixed.".into() }] },
            Message::user_text("thanks"),
            Message { role: Role::Assistant, content: vec![Block::Text { text: "Welcome.".into() }] },
        ]
    }

    #[test]
    fn titles() {
        assert_eq!(title_from("\n  summarise this repo \nmore"), "summarise this repo");
        assert_eq!(title_from(&"a".repeat(80)).chars().count(), 60);
        assert_eq!(title_of(&history()), "fix the bug");
        assert_eq!(title_of(&[]), "");
    }

    #[test]
    fn picks_by_prefix() {
        let ids: Vec<String> = ["a3f00001", "a3f00002", "b0000000", "b0"].map(String::from).into();
        assert_eq!(pick("a3f00001", &ids).unwrap(), "a3f00001");
        assert!(matches!(pick("a3f", &ids), Err(StoreError::Ambiguous(_, 2))));
        assert_eq!(pick("b0", &ids).unwrap(), "b0");
        assert_eq!(pick("b00", &ids).unwrap(), "b0000000");
        assert!(matches!(pick("c", &ids), Err(StoreError::NotFound(_))));
        assert!(matches!(pick("", &ids), Err(StoreError::NoId)));
    }

    #[test]
    fn ids_are_hex() {
        let id = random_id();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn roundtrip() {
        let d = temp_dir("roundtrip");
        let store = Store::open(&d).unwrap();
        let id = store.new_id();
        let mut meta = Meta::new(&id, "ep", "m1", Path::new("/tmp"), Interface::Cli);
        meta.title = "hello".into();
        meta.usage = Usage { input_tokens: 5, output_tokens: 7 };
        store.save(&Saved { session: meta.clone(), history: history() }).unwrap();
        let back = store.load(&id).unwrap();
        assert_eq!(back.session, meta);
        assert_eq!(back.history, history());
        assert_eq!(store.find(&id[..6]).unwrap().session.id, id);
        assert_eq!(store.ids(), vec![id.clone()]);
        assert_eq!(store.list().len(), 1);
        // No temp files are left behind.
        let names: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names.len(), 1, "{names:?}");

        // A file saved by an older thord (no model, no interface) still reads.
        let old = r#"{"session":{"id":"0000abcd","title":"t","endpoint":"e","cwd":"/","state":"idle",
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
            "usage":{"input_tokens":1,"output_tokens":2}},"history":[]}"#;
        std::fs::write(d.join("0000abcd.json"), old).unwrap();
        let s = store.load("0000abcd").unwrap();
        assert_eq!(s.session.interface, Interface::Web);
        assert_eq!(s.session.model, "");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn events_append_with_contiguous_seq() {
        let d = temp_dir("events");
        let store = Store::open(&d).unwrap();
        let mut r = Recorder::open(&store, "s1");
        assert_eq!(r.last_seq(), 0);
        r.record(EventKind::UserMessage { text: "hi".into() }).unwrap();
        r.record(EventKind::TextDelta { text: "yo".into() }).unwrap();
        // A second writer (another process, later) continues the numbering.
        let mut r2 = Recorder::open(&store, "s1");
        assert_eq!(r2.last_seq(), 2);
        r2.record(EventKind::TurnDone { stop_reason: StopReason::EndTurn }).unwrap();
        let evs = store.read_events("s1");
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3]);

        // Incremental reads pick up where they left off.
        let (first, off) = store.read_events_from("s1", 0, 1);
        assert_eq!(first.len(), 3);
        r2.record(EventKind::Error { message: "x".into() }).unwrap();
        let (more, off2) = store.read_events_from("s1", off, 4);
        assert_eq!(more.len(), 1);
        assert_eq!(more[0].seq, 4);
        assert!(off2 > off);

        // A torn write is skipped and the next append starts a fresh line.
        let path = d.join("s1.events.jsonl");
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"seq\":5,\"at\":").unwrap();
        drop(f);
        let mut r3 = Recorder::open(&store, "s1");
        assert_eq!(r3.last_seq(), 4);
        r3.record(EventKind::TextDelta { text: "after".into() }).unwrap();
        let evs = store.read_events("s1");
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn lock_acquire_conflict_and_stale() {
        let d = temp_dir("lock");
        let store = Store::open(&d).unwrap();
        let lock = store.lock("s1", Interface::Cli).unwrap();
        assert_eq!(store.holder("s1"), Some(Holder::me(Interface::Cli)));
        // A second taker (here the same live pid) is refused with a clear message.
        match store.lock("s1", Interface::Web) {
            Err(e @ StoreError::Locked { .. }) => {
                assert_eq!(e.to_string(), format!("session s1 is running in thor (pid {})", std::process::id()))
            }
            other => panic!("{other:?}"),
        }
        drop(lock);
        assert!(!d.join("s1.lock").exists());
        assert_eq!(store.holder("s1"), None);

        // A lock left by a process that is gone is stale and replaced.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        assert!(!pid_alive(dead));
        std::fs::write(d.join("s2.lock"), serde_json::to_vec(&Holder { pid: dead, interface: Interface::Acp }).unwrap()).unwrap();
        assert_eq!(store.holder("s2"), None);
        let l2 = store.lock("s2", Interface::Web).unwrap();
        assert_eq!(l2.holder(), Holder::me(Interface::Web));

        // A session saved as running with no live lock reads as stopped.
        let mut meta = Meta::new("s3", "ep", "", Path::new("/"), Interface::Cli);
        meta.state = State::Running;
        store.save(&Saved { session: meta, history: Vec::new() }).unwrap();
        assert_eq!(store.load("s3").unwrap().session.state, State::Stopped);
        let _l3 = store.lock("s3", Interface::Cli).unwrap();
        assert_eq!(store.load("s3").unwrap().session.state, State::Running);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn migrates_a_legacy_cli_session() {
        let base = temp_dir("migrate");
        let legacy = base.join("thor/cli");
        std::fs::create_dir_all(&legacy).unwrap();
        let old = serde_json::json!({
            "id": "1234abcd", "title": "fix the bug", "endpoint": "anthropic", "cwd": "/work",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
            "input_tokens": 100, "output_tokens": 20, "history": history(),
        });
        std::fs::write(legacy.join("1234abcd.json"), old.to_string()).unwrap();
        std::fs::write(legacy.join("junk.json"), "not json").unwrap();

        let store = Store::open(base.join("thor/sessions")).unwrap();
        assert_eq!(store.import_legacy_cli(&legacy).unwrap(), 1);
        assert!(!legacy.exists());
        assert!(base.join("thor/cli.migrated/1234abcd.json").exists());
        // Only once.
        assert_eq!(store.import_legacy_cli(&legacy).unwrap(), 0);

        let s = store.load("1234abcd").unwrap();
        assert_eq!(s.session.interface, Interface::Cli);
        assert_eq!(s.session.endpoint, "anthropic");
        assert_eq!(s.session.cwd, "/work");
        assert_eq!(s.session.usage, Usage { input_tokens: 100, output_tokens: 20 });
        assert_eq!(s.history, history());
        let kinds: Vec<EventKind> = store.read_events("1234abcd").into_iter().map(|e| e.kind).collect();
        let users: Vec<&str> = kinds
            .iter()
            .filter_map(|k| match k {
                EventKind::UserMessage { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users, vec!["fix the bug\nplease", "thanks"]);
        let text: String = kinds
            .iter()
            .filter_map(|k| match k {
                EventKind::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Looking.Fixed.Welcome.");
        assert!(kinds.iter().any(|k| matches!(k, EventKind::ToolCall { call_id, summary, .. } if call_id == "c1" && summary == "ls")));
        assert!(kinds.iter().any(|k| matches!(k, EventKind::ToolResult { call_id, ok: true, .. } if call_id == "c1")));
        assert_eq!(kinds.iter().filter(|k| matches!(k, EventKind::TurnDone { .. })).count(), 2);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
