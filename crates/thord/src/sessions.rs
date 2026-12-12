//! Sessions: in memory, saved to the shared store, events broadcast to SSE
//! clients. The store (`thor_core::store`) is shared with `thor` and
//! `thor acp`; sessions they create or change are picked up by re-scanning
//! it, and a turn running in another interface is followed by tailing its
//! event log.

use futures::future::BoxFuture;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thor_core::agent::{Agent, Ask, Host};
use thor_core::events::{Decision, Event, EventKind, StopReason};
use thor_core::store::{self as files, Interface, Saved, Stamp, StoreError, TurnLock};
use tokio::sync::{broadcast, oneshot};

pub use thor_core::store::{Meta, State, Usage as UsageJson};

/// Builds an agent for an endpoint name and working directory, or None if
/// the endpoint is not configured.
pub type Factory = Box<dyn Fn(&str, &Path) -> Option<Agent> + Send + Sync>;

struct Log {
    events: Vec<Event>,
    /// Bytes of `<id>.events.jsonl` already read or written.
    offset: u64,
}

pub struct Session {
    pub meta: Mutex<Meta>,
    log: Mutex<Log>,
    tx: broadcast::Sender<Event>,
    pub agent: tokio::sync::Mutex<Agent>,
    task: Mutex<Option<tokio::task::AbortHandle>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
    /// A turn (or compaction) runs inside this thord.
    running_here: AtomicBool,
    /// The session's files as thord last wrote or read them.
    stamp: Mutex<Stamp>,
    files: files::Store,
}

impl Session {
    fn new(meta: Meta, events: Vec<Event>, offset: u64, mut agent: Agent, files: files::Store) -> Arc<Self> {
        agent.session_id = meta.id.clone();
        let (tx, _) = broadcast::channel(1024);
        let stamp = files.stamp(&meta.id);
        Arc::new(Self {
            meta: Mutex::new(meta),
            log: Mutex::new(Log { events, offset }),
            tx,
            agent: tokio::sync::Mutex::new(agent),
            task: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            running_here: AtomicBool::new(false),
            stamp: Mutex::new(stamp),
            files,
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

    pub fn running_here(&self) -> bool {
        self.running_here.load(Ordering::SeqCst)
    }

    /// Start a turn: take the session's turn lock and move to `running`.
    /// Fails if a turn already runs here or in another interface.
    pub fn try_start(&self) -> Result<TurnLock, String> {
        if self.running_here.swap(true, Ordering::SeqCst) {
            return Err("a turn is already running".into());
        }
        let id = self.id();
        match self.files.lock(&id, Interface::Web) {
            Ok(lock) => {
                let mut m = self.meta.lock().unwrap();
                m.state = State::Running;
                m.interface = Interface::Web;
                m.updated_at = thor_core::now_rfc3339();
                Ok(lock)
            }
            Err(e) => {
                self.running_here.store(false, Ordering::SeqCst);
                Err(match e {
                    StoreError::Locked { holder, .. } if holder.is_me() => "a turn is already running".into(),
                    e => e.to_string(),
                })
            }
        }
    }

    /// The turn that `try_start` began has ended (and is saved).
    pub fn done(&self) {
        self.running_here.store(false, Ordering::SeqCst);
    }

    pub fn set_state(&self, s: State) {
        let mut m = self.meta.lock().unwrap();
        m.state = s;
        m.updated_at = thor_core::now_rfc3339();
    }

    /// The live process of another interface running a turn on this session.
    pub fn held_elsewhere(&self) -> Option<StoreError> {
        let id = self.id();
        self.files
            .holder(&id)
            .filter(|h| !h.is_me())
            .map(|holder| StoreError::Locked { id, holder })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    pub fn events_after(&self, after: u64) -> Vec<Event> {
        self.log.lock().unwrap().events.iter().filter(|e| e.seq > after).cloned().collect()
    }

    /// Store, persist and broadcast an event, updating the session to match.
    pub fn emit(&self, kind: EventKind) {
        let id = {
            let mut m = self.meta.lock().unwrap();
            match &kind {
                EventKind::UserMessage { text } if m.title.is_empty() => m.title = files::title_from(text),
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
            m.id.clone()
        };
        let ev = {
            let mut log = self.log.lock().unwrap();
            let ev = Event { seq: log.events.len() as u64 + 1, at: thor_core::now_rfc3339(), kind };
            log.events.push(ev.clone());
            if let Err(e) = self.files.append_event(&id, &ev) {
                eprintln!("thord: could not save event: {e}");
            }
            let stamp = self.files.stamp(&id);
            log.offset = stamp.events_len;
            self.stamp.lock().unwrap().events_len = stamp.events_len;
            ev
        };
        let _ = self.tx.send(ev);
    }

    pub async fn save(&self) {
        let (history, endpoint, model) = {
            let a = self.agent.lock().await;
            (a.history.clone(), a.endpoint.name.clone(), a.endpoint.model().to_owned())
        };
        let session = {
            let mut m = self.meta.lock().unwrap();
            m.endpoint = endpoint;
            m.model = model;
            m.clone()
        };
        let id = session.id.clone();
        if let Err(e) = self.files.save(&Saved { session, history }) {
            eprintln!("thord: could not save session {id}: {e}");
        }
        *self.stamp.lock().unwrap() = self.files.stamp(&id);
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

    /// Stop the turn running here, if any. Open permission requests are
    /// denied. A turn running in another interface cannot be stopped here.
    pub async fn stop(self: &Arc<Self>) -> Result<(), String> {
        if !self.running_here()
            && let Some(e) = self.held_elsewhere()
        {
            return Err(e.to_string());
        }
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
        self.running_here.store(false, Ordering::SeqCst);
        self.save().await;
        Ok(())
    }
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
    pub files: files::Store,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Sessions that could not be loaded, and their files' stamp then, so
    /// they are retried only once they change.
    skipped: Mutex<HashMap<String, Stamp>>,
    factory: Factory,
}

impl Store {
    /// Load every saved session. `factory` builds an agent for an endpoint
    /// and cwd. Returns the problems found (sessions that were skipped).
    pub fn open(files: files::Store, factory: Factory) -> (Self, Vec<String>) {
        let store = Self { files, sessions: Mutex::default(), skipped: Mutex::default(), factory };
        let problems = store.rescan();
        (store, problems)
    }

    fn load_new(&self, id: &str) -> Result<Arc<Session>, String> {
        let saved = self.files.load(id).map_err(|e| e.to_string())?;
        let meta = &saved.session;
        let mut agent = (self.factory)(&meta.endpoint, Path::new(&meta.cwd))
            .ok_or_else(|| format!("session {id}: endpoint `{}` is no longer configured; skipped", meta.endpoint))?;
        saved.restore_into(&mut agent);
        let (events, offset) = self.files.read_events_from(id, 0, 1);
        Ok(Session::new(saved.session, events, offset, agent, self.files.clone()))
    }

    /// Pick up sessions other interfaces created or changed. Cheap when
    /// nothing changed: one directory listing and a stat per session.
    pub fn rescan(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for id in self.files.ids() {
            let known = self.sessions.lock().unwrap().get(&id).cloned();
            match known {
                Some(s) => self.refresh(&s),
                None => self.try_load(&id, &mut problems),
            }
        }
        problems
    }

    fn try_load(&self, id: &str, problems: &mut Vec<String>) {
        let stamp = self.files.stamp(id);
        if self.skipped.lock().unwrap().get(id) == Some(&stamp) {
            return;
        }
        match self.load_new(id) {
            Ok(s) => {
                self.skipped.lock().unwrap().remove(id);
                self.sessions.lock().unwrap().entry(id.to_owned()).or_insert(s);
            }
            Err(e) => {
                self.skipped.lock().unwrap().insert(id.to_owned(), stamp);
                problems.push(e);
            }
        }
    }

    /// Bring a session up to date with its files, unless a turn runs here
    /// (thord is then the only writer). New events are broadcast, so SSE
    /// clients follow a turn running in another interface.
    pub fn refresh(&self, s: &Arc<Session>) {
        if !s.running_here() {
            self.reload(s);
        }
    }

    /// [`Store::refresh`], also while a turn is starting here: called right
    /// after `try_start` took the lock, so the turn continues from the
    /// newest history and event log.
    pub fn reload(&self, s: &Arc<Session>) {
        let id = s.id();
        let stamp = self.files.stamp(&id);
        let before = *s.stamp.lock().unwrap();
        if stamp == before {
            return;
        }
        if stamp.json_modified != before.json_modified || stamp.json_len != before.json_len {
            let Ok(saved) = self.files.load(&id) else { return };
            // Busy (a request is using the agent): try again next time.
            let Ok(mut agent) = s.agent.try_lock() else { return };
            if agent.endpoint.name != saved.session.endpoint
                && let Some(a) = (self.factory)(&saved.session.endpoint, Path::new(&saved.session.cwd))
            {
                *agent = a;
            }
            saved.restore_into(&mut agent);
            let mut m = s.meta.lock().unwrap();
            let state = m.state;
            *m = saved.session;
            if s.running_here() {
                m.state = state;
                m.interface = Interface::Web;
            }
        }
        let fresh = {
            let mut log = s.log.lock().unwrap();
            let next = log.events.len() as u64 + 1;
            let (fresh, offset) = self.files.read_events_from(&id, log.offset, next);
            log.offset = offset;
            log.events.extend(fresh.iter().cloned());
            fresh
        };
        for ev in fresh {
            let _ = s.tx.send(ev);
        }
        *s.stamp.lock().unwrap() = stamp;
    }

    /// A session by id, re-read from disk if another interface changed it.
    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        let known = self.sessions.lock().unwrap().get(id).cloned();
        match known {
            Some(s) => {
                self.refresh(&s);
                Some(s)
            }
            None if self.files.exists(id) => {
                self.try_load(id, &mut Vec::new());
                self.sessions.lock().unwrap().get(id).cloned()
            }
            None => None,
        }
    }

    /// Sessions already in memory, without re-scanning.
    pub fn loaded(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }

    /// All sessions, newest first, after a re-scan.
    pub fn list(&self) -> Vec<Meta> {
        self.rescan();
        let mut v: Vec<Meta> = self.loaded().iter().map(|s| s.snapshot()).collect();
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        v
    }

    pub async fn create(&self, cwd: &Path, agent: Agent) -> Arc<Session> {
        let id = self.files.new_id();
        let meta = Meta::new(&id, &agent.endpoint.name, agent.endpoint.model(), cwd, Interface::Web);
        let s = Session::new(meta, Vec::new(), 0, agent, self.files.clone());
        self.sessions.lock().unwrap().insert(id, s.clone());
        s.save().await;
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thor_core::config::{Endpoint, Protocol};
    use thor_core::permissions::Rules;
    use thor_core::store::Recorder;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("thord-{tag}-{}-{:?}", std::process::id(), std::time::Instant::now()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn factory() -> Factory {
        Box::new(|name: &str, cwd: &Path| {
            (name == "ep").then(|| {
                let ep = Endpoint::new("ep", "http://127.0.0.1:9/v1", Protocol::Openai);
                let rules = Rules::new(thor_core::permissions::default_rules(), None).unwrap();
                Agent::new(thor_core::http_client(), ep, cwd.to_path_buf(), rules)
            })
        })
    }

    /// What another interface (here: the CLI) writes for a session.
    fn write_external(files: &files::Store, id: &str, text: &str) {
        let mut meta = Meta::new(id, "ep", "m", Path::new("/"), Interface::Cli);
        meta.title = files::title_from(text);
        let mut r = Recorder::open(files, id);
        r.record(EventKind::UserMessage { text: text.into() }).unwrap();
        r.record(EventKind::TextDelta { text: "ok".into() }).unwrap();
        r.record(EventKind::TurnDone { stop_reason: StopReason::EndTurn }).unwrap();
        let history = vec![thor_core::provider::Message::user_text(text)];
        files.save(&Saved { session: meta, history }).unwrap();
    }

    #[tokio::test]
    async fn rescan_picks_up_sessions_written_elsewhere() {
        let dir = temp_dir("rescan");
        let files = files::Store::open(&dir).unwrap();
        let (store, problems) = Store::open(files.clone(), factory());
        assert!(problems.is_empty());
        assert!(store.list().is_empty());

        // A session created by the CLI after thord started shows up.
        write_external(&files, "c11c0001", "from the terminal");
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].interface, Interface::Cli);
        assert_eq!(list[0].title, "from the terminal");
        let s = store.get("c11c0001").unwrap();
        assert_eq!(s.events_after(0).len(), 3);

        // A later turn there is followed: new events are read and broadcast.
        let mut rx = s.subscribe();
        let mut r = Recorder::open(&files, "c11c0001");
        r.record(EventKind::UserMessage { text: "again".into() }).unwrap();
        store.get("c11c0001");
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.seq, 4);
        assert_eq!(s.events_after(3).len(), 1);

        // While a CLI process holds the lock, thord refuses to start a turn
        // (or stop one).
        let mut cli = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let holder = thor_core::store::Holder { pid: cli.id(), interface: Interface::Cli };
        let lock_path = dir.join("c11c0001.lock");
        std::fs::write(&lock_path, serde_json::to_vec(&holder).unwrap()).unwrap();
        let err = s.try_start().unwrap_err();
        assert_eq!(err, format!("session c11c0001 is running in thor (pid {})", cli.id()));
        assert!(s.held_elsewhere().is_some());
        assert!(s.stop().await.is_err());
        assert!(!s.running_here());
        cli.kill().unwrap();
        cli.wait().unwrap();
        // Once that process is gone its lock is stale.
        let lock = s.try_start().unwrap();
        assert_eq!(s.state(), State::Running);
        drop(lock);
        s.set_state(State::Idle);
        s.done();

        // A session on an unknown endpoint is reported once, then skipped.
        let mut meta = Meta::new("dead0001", "gone", "", Path::new("/"), Interface::Acp);
        meta.title = "x".into();
        files.save(&Saved { session: meta, history: Vec::new() }).unwrap();
        assert_eq!(store.rescan().len(), 1);
        assert!(store.rescan().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn emitted_events_are_stored() {
        let dir = temp_dir("emit");
        let files = files::Store::open(&dir).unwrap();
        let (store, _) = Store::open(files.clone(), factory());
        let agent = (factory())("ep", Path::new("/")).unwrap();
        let s = store.create(Path::new("/"), agent).await;
        s.emit(EventKind::UserMessage { text: "hi".into() });
        s.save().await;
        let id = s.id();
        assert_eq!(files.read_events(&id).len(), 1);
        let saved = files.load(&id).unwrap();
        assert_eq!(saved.session.interface, Interface::Web);
        assert_eq!(saved.session.title, "hi");
        // Its own writes do not look like outside changes.
        store.refresh(&s);
        assert_eq!(s.events_after(0).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
