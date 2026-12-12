//! Sessions: in memory, saved to disk, events broadcast to SSE clients.

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thor_core::agent::{Agent, Ask, Host};
use thor_core::events::{Decision, Event, EventKind, StopReason};
use thor_core::provider::Message;
use tokio::sync::{broadcast, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Idle,
    Running,
    Waiting,
    Stopped,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageJson {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub title: String,
    pub endpoint: String,
    pub cwd: String,
    pub state: State,
    pub created_at: String,
    pub updated_at: String,
    pub usage: UsageJson,
}

/// What is saved in `<id>.json`.
#[derive(Serialize, Deserialize)]
struct Saved {
    session: Meta,
    history: Vec<Message>,
}

pub struct Session {
    pub meta: Mutex<Meta>,
    events: Mutex<Vec<Event>>,
    tx: broadcast::Sender<Event>,
    pub agent: tokio::sync::Mutex<Agent>,
    task: Mutex<Option<tokio::task::AbortHandle>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
    dir: PathBuf,
}

impl Session {
    fn new(meta: Meta, events: Vec<Event>, mut agent: Agent, dir: PathBuf) -> Arc<Self> {
        agent.session_id = meta.id.clone();
        let (tx, _) = broadcast::channel(1024);
        Arc::new(Self {
            meta: Mutex::new(meta),
            events: Mutex::new(events),
            tx,
            agent: tokio::sync::Mutex::new(agent),
            task: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            dir,
        })
    }

    pub fn id(&self) -> String {
        self.meta.lock().unwrap().id.clone()
    }

    pub fn snapshot(&self) -> Meta {
        self.meta.lock().unwrap().clone()
    }

    pub fn state(&self) -> State {
        self.meta.lock().unwrap().state
    }

    /// Move to `running` unless a turn is already running or waiting.
    pub fn try_start(&self) -> bool {
        let mut m = self.meta.lock().unwrap();
        if matches!(m.state, State::Running | State::Waiting) {
            return false;
        }
        m.state = State::Running;
        m.updated_at = thor_core::now_rfc3339();
        true
    }

    pub fn set_state(&self, s: State) {
        let mut m = self.meta.lock().unwrap();
        m.state = s;
        m.updated_at = thor_core::now_rfc3339();
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    pub fn events_after(&self, after: u64) -> Vec<Event> {
        self.events.lock().unwrap().iter().filter(|e| e.seq > after).cloned().collect()
    }

    /// Store, persist and broadcast an event, updating the session to match.
    pub fn emit(&self, kind: EventKind) {
        {
            let mut m = self.meta.lock().unwrap();
            match &kind {
                EventKind::UserMessage { text } if m.title.is_empty() => m.title = title_from(text),
                EventKind::PermissionRequest { .. } => m.state = State::Waiting,
                EventKind::PermissionDecision { .. } => m.state = State::Running,
                EventKind::Usage { input_tokens, output_tokens } => {
                    m.usage = UsageJson { input_tokens: *input_tokens, output_tokens: *output_tokens }
                }
                EventKind::EndpointChanged { endpoint } => m.endpoint = endpoint.clone(),
                // The agent no longer holds that much context.
                EventKind::Compacted { .. } => m.usage.input_tokens = 0,
                _ => {}
            }
            m.updated_at = thor_core::now_rfc3339();
        }
        let ev = {
            let mut evs = self.events.lock().unwrap();
            let ev = Event { seq: evs.len() as u64 + 1, at: thor_core::now_rfc3339(), kind };
            evs.push(ev.clone());
            ev
        };
        if let Err(e) = append_line(&self.dir.join(format!("{}.events.jsonl", self.id())), &ev) {
            eprintln!("thord: could not save event: {e}");
        }
        let _ = self.tx.send(ev);
    }

    pub async fn save(&self) {
        let history = self.agent.lock().await.history.clone();
        let saved = Saved { session: self.snapshot(), history };
        let path = self.dir.join(format!("{}.json", saved.session.id));
        let tmp = path.with_extension("json.tmp");
        let r = serde_json::to_vec_pretty(&saved)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = r {
            eprintln!("thord: could not save session {}: {e}", saved.session.id);
        }
    }

    pub fn set_task(&self, h: tokio::task::AbortHandle) {
        *self.task.lock().unwrap() = Some(h);
    }

    /// Answer an open permission request. False if there is none by that id.
    pub fn decide(&self, request_id: &str, d: Decision) -> bool {
        match self.pending.lock().unwrap().remove(request_id) {
            Some(tx) => tx.send(d).is_ok(),
            None => false,
        }
    }

    /// Stop the running turn, if any. Open permission requests are denied.
    pub async fn stop(self: &Arc<Self>) {
        let handle = self.task.lock().unwrap().take();
        if let Some(h) = handle {
            h.abort();
        }
        self.pending.lock().unwrap().clear();
        if matches!(self.state(), State::Running | State::Waiting) {
            self.emit(EventKind::TurnDone { stop_reason: StopReason::Stopped });
            self.set_state(State::Stopped);
        }
        let mut a = self.agent.lock().await;
        a.repair();
        drop(a);
        self.save().await;
    }
}

fn title_from(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 60 {
        format!("{}…", line.chars().take(59).collect::<String>())
    } else {
        line.to_owned()
    }
}

fn append_line(path: &Path, ev: &Event) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = serde_json::to_vec(ev).map_err(std::io::Error::other)?;
    line.push(b'\n');
    f.write_all(&line)
}

/// Agent host backed by a session: events go to the store, permission
/// questions wait for a client to answer.
pub struct SessionHost(pub Arc<Session>);

impl Host for SessionHost {
    fn emit(&mut self, ev: EventKind) {
        self.0.emit(ev)
    }

    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision> {
        let (tx, rx) = oneshot::channel();
        self.0.pending.lock().unwrap().insert(ask.request_id, tx);
        Box::pin(async move { rx.await.unwrap_or(Decision::Deny) })
    }
}

pub struct Store {
    pub dir: PathBuf,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Store {
    /// `$XDG_DATA_HOME/thor/sessions`, else `~/.local/share/thor/sessions`.
    pub fn default_dir() -> PathBuf {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| thor_core::home_dir().map(|h| h.join(".local/share")))
            .unwrap_or_else(std::env::temp_dir);
        base.join("thor/sessions")
    }

    /// Load saved sessions. Turns that were running when thord stopped are
    /// marked stopped. `make_agent` builds an agent for an endpoint and cwd.
    pub fn open(
        dir: PathBuf,
        make_agent: &dyn Fn(&str, &Path) -> Option<Agent>,
    ) -> std::io::Result<(Self, Vec<String>)> {
        std::fs::create_dir_all(&dir)?;
        let mut sessions = HashMap::new();
        let mut problems = Vec::new();
        for entry in std::fs::read_dir(&dir)?.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
            if !name.ends_with(".json") || name.ends_with(".events.json") {
                continue;
            }
            let saved: Saved = match std::fs::read(&p).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string())) {
                Ok(s) => s,
                Err(e) => {
                    problems.push(format!("{}: {e}", p.display()));
                    continue;
                }
            };
            let mut meta = saved.session;
            let Some(mut agent) = make_agent(&meta.endpoint, Path::new(&meta.cwd)) else {
                problems.push(format!("session {}: endpoint `{}` is no longer configured; skipped", meta.id, meta.endpoint));
                continue;
            };
            agent.history = saved.history;
            agent.repair();
            agent.usage.input_tokens = meta.usage.input_tokens;
            agent.usage.output_tokens = meta.usage.output_tokens;
            let events = read_events(&dir.join(format!("{}.events.jsonl", meta.id)));
            if matches!(meta.state, State::Running | State::Waiting) {
                meta.state = State::Stopped;
            }
            sessions.insert(meta.id.clone(), Session::new(meta, events, agent, dir.clone()));
        }
        Ok((Self { dir, sessions: Mutex::new(sessions) }, problems))
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    /// All sessions, newest first.
    pub fn list(&self) -> Vec<Meta> {
        let mut v: Vec<Meta> = self.sessions.lock().unwrap().values().map(|s| s.snapshot()).collect();
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        v
    }

    pub async fn create(&self, endpoint: &str, cwd: &Path, agent: Agent) -> Arc<Session> {
        let now = thor_core::now_rfc3339();
        let id = {
            let map = self.sessions.lock().unwrap();
            loop {
                let id = new_id();
                if !map.contains_key(&id) {
                    break id;
                }
            }
        };
        let meta = Meta {
            id: id.clone(),
            title: String::new(),
            endpoint: endpoint.to_owned(),
            cwd: cwd.display().to_string(),
            state: State::Idle,
            created_at: now.clone(),
            updated_at: now,
            usage: UsageJson::default(),
        };
        let s = Session::new(meta, Vec::new(), agent, self.dir.clone());
        self.sessions.lock().unwrap().insert(id, s.clone());
        s.save().await;
        s
    }
}

fn read_events(path: &Path) -> Vec<Event> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut out: Vec<Event> = Vec::new();
    for line in text.lines() {
        // Stop at the first unreadable line so seq stays contiguous.
        match serde_json::from_str::<Event>(line) {
            Ok(e) if e.seq == out.len() as u64 + 1 => out.push(e),
            _ => break,
        }
    }
    out
}

fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    format!("{:08x}", h.finish() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        assert_eq!(title_from("\n  summarise this repo \nmore"), "summarise this repo");
        assert_eq!(title_from(&"a".repeat(80)).chars().count(), 60);
    }

    #[test]
    fn ids_are_8_hex() {
        let id = new_id();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
