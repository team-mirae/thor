//! Sessions: in memory, saved to the shared store, events broadcast to SSE
//! clients. The store (`thor_core::store`) is shared with `thor` and
//! `thor acp`; sessions they create or change are picked up by re-scanning
//! it, and a turn running in another interface is followed by tailing its
//! event log.
//!
//! Ownership (`thor_core::lease`): a browser tab (its `X-Thor-Client` id)
//! holds a session through thord. A mutating request takes the session if it
//! is free, and is refused with the holder if another client holds it; only
//! an explicit claim takes it from another holder. thord keeps the lease's
//! heartbeat while the tab is around (a request or an open event stream in
//! the last [`IDLE_AFTER`]) and gives it up after that. When another device
//! claims a session a tab holds here, the turn running for it is dropped at
//! once and nothing more is written for that tab.

use futures::future::BoxFuture;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thor_core::agent::{Agent, Ask, Elicit, Elicited, Host};
use thor_core::events::{Decision, Event, EventKind};
use thor_core::lease::{Holder, Lease, LeaseState, Watch};
use thor_core::store::{self as files, Interface, Saved, Stamp, StoreError};
use tokio::sync::{broadcast, oneshot};

pub use thor_core::store::{Meta, State, Usage as UsageJson};

/// A tab not seen (no request, no open event stream) for this long lets go of
/// the sessions it holds, unless a turn of its runs.
pub const IDLE_AFTER: Duration = thor_core::lease::STALE_AFTER;

/// Builds an agent for an endpoint name and working directory, or None if
/// the endpoint is not configured.
pub type Factory = Box<dyn Fn(&str, &Path) -> Option<Agent> + Send + Sync>;

struct Log {
    events: Vec<Event>,
    /// Bytes of `<id>.events.jsonl` already read or written.
    offset: u64,
}

/// A session held through thord on behalf of one browser tab.
struct Hold {
    lease: Arc<Lease>,
    /// Keeps the heartbeat and notices a claim from elsewhere.
    _watch: Watch,
    /// The last request or stream tick from the holding tab.
    seen: Instant,
}

/// Why a mutating request on a session was refused.
#[derive(Debug)]
pub enum Refused {
    /// Another client holds the session: claim it to take it over.
    Held(Box<Holder>),
    Other(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Held(h) => write!(
                f,
                "session is held by {}; claim it to take it over",
                h.describe()
            ),
            Refused::Other(m) => f.write_str(m),
        }
    }
}

impl From<StoreError> for Refused {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Held { holder, .. } => Refused::Held(holder),
            e => Refused::Other(e.to_string()),
        }
    }
}

pub struct Session {
    pub meta: Mutex<Meta>,
    log: Mutex<Log>,
    tx: broadcast::Sender<Event>,
    pub agent: tokio::sync::Mutex<Agent>,
    task: Mutex<Option<tokio::task::AbortHandle>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
    /// Questions tools have for the user, waiting for a client's answer.
    questions: Mutex<HashMap<String, oneshot::Sender<Elicited>>>,
    /// A turn (or compaction) runs inside this thord.
    running_here: AtomicBool,
    /// The session's files as thord last wrote or read them.
    stamp: Mutex<Stamp>,
    /// The tab holding this session through thord, if any.
    hold: Mutex<Option<Hold>>,
    files: files::Store,
}

impl Session {
    fn new(
        meta: Meta,
        events: Vec<Event>,
        offset: u64,
        mut agent: Agent,
        files: files::Store,
    ) -> Arc<Self> {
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
            questions: Mutex::new(HashMap::new()),
            running_here: AtomicBool::new(false),
            stamp: Mutex::new(stamp),
            hold: Mutex::new(None),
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

    /// Who holds the session now (any interface), or None if it is free.
    pub fn holder(&self) -> Option<Holder> {
        self.files.holder(&self.id())
    }

    /// The lease thord holds for a tab, while it still holds it.
    fn lease(&self) -> Option<Arc<Lease>> {
        let hold = self.hold.lock().unwrap();
        hold.as_ref()
            .filter(|h| h.lease.state() == LeaseState::Held)
            .map(|h| h.lease.clone())
    }

    /// The tab `client` was just seen: keep holding for it.
    pub fn touch(&self, client: &str) {
        if let Some(h) = self.hold.lock().unwrap().as_mut()
            && h.lease.client() == client
        {
            h.seen = Instant::now();
        }
    }

    /// Make sure `me` holds the session before it changes anything: take it
    /// if it is free (or already `me`'s); refuse if another client holds it.
    pub fn take(self: &Arc<Self>, me: Holder) -> Result<(), Refused> {
        {
            let mut hold = self.hold.lock().unwrap();
            if let Some(h) = hold.as_mut()
                && h.lease.client() == me.client
                && h.lease.state() == LeaseState::Held
            {
                h.seen = Instant::now();
                return Ok(());
            }
        }
        let lease = self.files.acquire(&self.id(), me)?;
        // A turn left open by a holder that died is recorded as stopped.
        thor_core::lease::settle_after_claim(&lease)?;
        self.install(lease);
        Ok(())
    }

    /// Take the session from whoever holds it; the old holder is cut off (a
    /// turn it runs, here or in another interface, is stopped). Returns the
    /// previous holder.
    pub async fn claim(self: &Arc<Self>, me: Holder) -> Result<Option<Holder>, Refused> {
        let client = me.client.clone();
        let (lease, before) = self.files.claim(&self.id(), me)?;
        let old = self.hold.lock().unwrap().take();
        if let Some(old) = old {
            if old.lease.client() == client {
                // The same tab again: its new record must outlive the old lease.
                old.lease.disarm();
            } else {
                // Another tab held it through this thord: cut it off here.
                drop(old);
                self.abort_turn().await;
            }
        }
        thor_core::lease::settle_after_claim(&lease)?;
        self.install(lease);
        Ok(before)
    }

    /// Hold `lease` from now on, and stop the tab's turn as soon as another
    /// device claims the session.
    fn install(self: &Arc<Self>, lease: Lease) {
        let lease = Arc::new(lease);
        let watch = Watch::start(lease.clone());
        let mut seen = watch.subscribe();
        *self.hold.lock().unwrap() = Some(Hold {
            lease: lease.clone(),
            _watch: watch,
            seen: Instant::now(),
        });
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            // Ends when the hold is dropped (its watcher stops).
            while seen.changed().await.is_ok() {
                if matches!(*seen.borrow(), LeaseState::Lost(_)) {
                    if let Some(s) = weak.upgrade() {
                        s.cut_off(&lease).await;
                    }
                    break;
                }
            }
        });
    }

    /// Another device claimed the session from the tab holding `lease`.
    async fn cut_off(&self, lease: &Arc<Lease>) {
        let was = {
            let mut hold = self.hold.lock().unwrap();
            match hold.as_ref() {
                Some(h) if Arc::ptr_eq(&h.lease, lease) => hold.take(),
                _ => None,
            }
        };
        if was.is_some() {
            self.abort_turn().await;
        }
    }

    /// Drop the running turn without writing anything (the session belongs to
    /// someone else now): the new holder records it as stopped.
    async fn abort_turn(&self) {
        let handle = self.task.lock().unwrap().take();
        if let Some(h) = handle {
            h.abort();
        }
        self.pending.lock().unwrap().clear();
        self.questions.lock().unwrap().clear();
        if self.running_here.load(Ordering::SeqCst) {
            // Waits for the aborted turn to let go of the agent.
            self.agent.lock().await.repair();
            self.running_here.store(false, Ordering::SeqCst);
        }
    }

    /// Give the session up if its tab has gone quiet and no turn runs.
    pub fn release_if_idle(&self) {
        let mut hold = self.hold.lock().unwrap();
        let idle = hold
            .as_ref()
            .is_some_and(|h| h.seen.elapsed() > IDLE_AFTER || h.lease.state() != LeaseState::Held);
        if idle
            && !self.running_here()
            && self.state() != State::Waiting
            && let Some(h) = hold.take()
        {
            h.lease.release();
        }
    }

    /// Give the session up now (thord is shutting down).
    pub fn release(&self) {
        if let Some(h) = self.hold.lock().unwrap().take() {
            h.lease.release();
        }
    }

    /// Start a turn and move to `running`. The caller holds the session
    /// ([`Session::take`]). Fails if a turn already runs.
    pub fn try_start(&self) -> Result<(), String> {
        if self.running_here.swap(true, Ordering::SeqCst) {
            return Err("a turn is already running".into());
        }
        if let Some(Err(e)) = self.lease().map(|l| l.check()) {
            self.running_here.store(false, Ordering::SeqCst);
            return Err(e.to_string());
        }
        let mut m = self.meta.lock().unwrap();
        m.state = State::Running;
        m.interface = Interface::Web;
        m.updated_at = thor_core::now_rfc3339();
        Ok(())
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

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    pub fn events_after(&self, after: u64) -> Vec<Event> {
        self.log
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| e.seq > after)
            .cloned()
            .collect()
    }

    /// Store, persist and broadcast an event, updating the session to match.
    /// Nothing happens unless thord holds the session: a tab that was cut off
    /// writes nothing.
    pub fn emit(&self, kind: EventKind) {
        let Some(lease) = self.lease() else {
            eprintln!(
                "thord: session {} is held elsewhere; event dropped",
                self.id()
            );
            return;
        };
        let id = {
            let mut m = self.meta.lock().unwrap();
            match &kind {
                EventKind::UserMessage { text } if m.title.is_empty() => {
                    m.title = files::title_from(text)
                }
                EventKind::PermissionRequest { .. } | EventKind::Elicitation { .. } => {
                    m.state = State::Waiting
                }
                EventKind::PermissionDecision { .. } | EventKind::ElicitationResult { .. } => {
                    m.state = State::Running
                }
                EventKind::Usage {
                    input_tokens,
                    output_tokens,
                } => {
                    m.usage = UsageJson {
                        input_tokens: *input_tokens,
                        output_tokens: *output_tokens,
                    }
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
            let ev = Event {
                seq: log.events.len() as u64 + 1,
                at: thor_core::now_rfc3339(),
                kind,
            };
            match lease.append_event(&ev) {
                Ok(()) => {}
                Err(e @ StoreError::CutOff { .. }) => {
                    eprintln!("thord: {e}; event dropped");
                    return;
                }
                Err(e) => eprintln!("thord: could not save event: {e}"),
            }
            log.events.push(ev.clone());
            let stamp = self.files.stamp(&id);
            log.offset = stamp.events_len;
            self.stamp.lock().unwrap().events_len = stamp.events_len;
            ev
        };
        let _ = self.tx.send(ev);
    }

    /// Save the session, if thord still holds it.
    pub async fn save(&self) {
        let (history, endpoint, model) = {
            let a = self.agent.lock().await;
            (
                a.history.clone(),
                a.endpoint.name.clone(),
                a.endpoint.model().to_owned(),
            )
        };
        let session = {
            let mut m = self.meta.lock().unwrap();
            m.endpoint = endpoint;
            m.model = model;
            m.clone()
        };
        let id = session.id.clone();
        let Some(lease) = self.lease() else { return };
        match lease.save(&Saved { session, history }) {
            Ok(()) => *self.stamp.lock().unwrap() = self.files.stamp(&id),
            Err(StoreError::CutOff { .. }) => {}
            Err(e) => eprintln!("thord: could not save session {id}: {e}"),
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

    /// Answer a tool's open question. False if there is none by that id.
    pub fn answer(&self, request_id: &str, a: Elicited) -> bool {
        match self.questions.lock().unwrap().remove(request_id) {
            Some(tx) => tx.send(a).is_ok(),
            None => false,
        }
    }

    /// Stop the turn running here, if any. Open permission requests are
    /// denied and open questions cancelled. The caller holds the session ([`Session::take`]).
    pub async fn stop(self: &Arc<Self>) {
        let handle = self.task.lock().unwrap().take();
        if let Some(h) = handle {
            h.abort();
        }
        self.pending.lock().unwrap().clear();
        self.questions.lock().unwrap().clear();
        if matches!(self.state(), State::Running | State::Waiting) {
            self.emit(EventKind::TurnDone {
                stop_reason: thor_core::events::StopReason::Stopped,
            });
            self.set_state(State::Stopped);
        }
        let mut a = self.agent.lock().await;
        a.repair();
        drop(a);
        self.running_here.store(false, Ordering::SeqCst);
        self.save().await;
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

    fn elicit(&mut self, question: Elicit) -> BoxFuture<'_, Elicited> {
        let (tx, rx) = oneshot::channel();
        self.0.questions.lock().unwrap().insert(question.request_id, tx);
        Box::pin(async move { rx.await.unwrap_or_else(|_| Elicited::cancel()) })
    }

    /// The value is not sent anywhere from here: the `secret_shown` event
    /// tells the session's holder, whose client fetches it for its own
    /// screen (`GET /api/sessions/:id/secrets/:name`).
    fn reveal(&mut self, _secret: thor_core::tool::secret::Reveal) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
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
        let store = Self {
            files,
            sessions: Mutex::default(),
            skipped: Mutex::default(),
            factory,
        };
        let problems = store.rescan();
        (store, problems)
    }

    fn load_new(&self, id: &str) -> Result<Arc<Session>, String> {
        let saved = self.files.load(id).map_err(|e| e.to_string())?;
        let meta = &saved.session;
        let mut agent = (self.factory)(&meta.endpoint, Path::new(&meta.cwd)).ok_or_else(|| {
            format!(
                "session {id}: endpoint `{}` is no longer configured; skipped",
                meta.endpoint
            )
        })?;
        saved.restore_into(&mut agent);
        let (events, offset) = self.files.read_events_from(id, 0, 1);
        Ok(Session::new(
            saved.session,
            events,
            offset,
            agent,
            self.files.clone(),
        ))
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
                self.sessions
                    .lock()
                    .unwrap()
                    .entry(id.to_owned())
                    .or_insert(s);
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
            let Ok(saved) = self.files.load(&id) else {
                return;
            };
            // Busy (a request is using the agent): try again next time.
            let Ok(mut agent) = s.agent.try_lock() else {
                return;
            };
            if agent.endpoint.name != saved.session.endpoint
                && let Some(a) =
                    (self.factory)(&saved.session.endpoint, Path::new(&saved.session.cwd))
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

    /// A new session, held by `me` (the tab that created it).
    pub async fn create(
        &self,
        cwd: &Path,
        agent: Agent,
        me: Holder,
    ) -> Result<Arc<Session>, Refused> {
        let id = self.files.new_id();
        let meta = Meta::new(
            &id,
            &agent.endpoint.name,
            agent.endpoint.model(),
            cwd,
            Interface::Web,
        );
        let s = Session::new(meta, Vec::new(), 0, agent, self.files.clone());
        s.take(me)?;
        self.sessions.lock().unwrap().insert(id, s.clone());
        s.save().await;
        Ok(s)
    }

    /// Let go of sessions whose tabs have gone quiet.
    pub fn release_idle(&self) {
        for s in self.loaded() {
            s.release_if_idle();
        }
    }

    /// Let go of every session (thord is shutting down).
    pub fn release_all(&self) {
        for s in self.loaded() {
            s.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thor_core::config::{Endpoint, Protocol};
    use thor_core::events::StopReason;
    use thor_core::permissions::Rules;
    use thor_core::store::Recorder;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "thord-{tag}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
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
        r.record(EventKind::UserMessage { text: text.into() })
            .unwrap();
        r.record(EventKind::TextDelta { text: "ok".into() })
            .unwrap();
        r.record(EventKind::TurnDone {
            stop_reason: StopReason::EndTurn,
        })
        .unwrap();
        let history = vec![thor_core::provider::Message::user_text(text)];
        files
            .save(&Saved {
                session: meta,
                history,
            })
            .unwrap();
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
        r.record(EventKind::UserMessage {
            text: "again".into(),
        })
        .unwrap();
        store.get("c11c0001");
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.seq, 4);
        assert_eq!(s.events_after(3).len(), 1);

        // While the CLI holds the session, a tab cannot take it; once that
        // process is gone its lease is free.
        let mut cli = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut rec = Holder::new("cli-1", Interface::Cli, "thor in ~");
        rec.pid = cli.id();
        std::fs::write(dir.join("c11c0001.lock"), serde_json::to_vec(&rec).unwrap()).unwrap();
        let tab = || Holder::new("tab-1", Interface::Web, "web (Safari)");
        match s.take(tab()) {
            Err(Refused::Held(h)) => assert_eq!(h.client, "cli-1"),
            other => panic!("{other:?}"),
        }
        assert_eq!(s.holder().unwrap().client, "cli-1");
        cli.kill().unwrap();
        cli.wait().unwrap();
        s.take(tab()).unwrap();
        assert_eq!(s.holder().unwrap().client, "tab-1");
        s.try_start().unwrap();
        assert_eq!(s.state(), State::Running);
        s.set_state(State::Idle);
        s.done();
        s.release();
        assert!(s.holder().is_none());

        // A session on an unknown endpoint is reported once, then skipped.
        let mut meta = Meta::new("dead0001", "gone", "", Path::new("/"), Interface::Acp);
        meta.title = "x".into();
        files
            .save(&Saved {
                session: meta,
                history: Vec::new(),
            })
            .unwrap();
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
        let s = store
            .create(
                Path::new("/"),
                agent,
                Holder::new("tab-1", Interface::Web, "web"),
            )
            .await
            .unwrap();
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

    #[tokio::test]
    async fn a_claim_elsewhere_cuts_the_tab_off() {
        let dir = temp_dir("cutoff");
        let files = files::Store::open(&dir).unwrap();
        let (store, _) = Store::open(files.clone(), factory());
        let agent = (factory())("ep", Path::new("/")).unwrap();
        let s = store
            .create(
                Path::new("/"),
                agent,
                Holder::new("tab-1", Interface::Web, "web"),
            )
            .await
            .unwrap();
        let id = s.id();
        s.try_start().unwrap();
        s.emit(EventKind::UserMessage {
            text: "long job".into(),
        });
        // A turn task that would run forever.
        let task = tokio::spawn(std::future::pending::<()>());
        s.set_task(task.abort_handle());

        // The CLI claims it.
        let (cli, before) = files
            .claim(&id, Holder::new("cli-1", Interface::Cli, "thor in ~"))
            .unwrap();
        assert_eq!(before.unwrap().client, "tab-1");
        thor_core::lease::settle_after_claim(&cli).unwrap();
        let t = Instant::now();
        while s.running_here() && t.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!s.running_here(), "the turn was not stopped");
        assert!(task.await.unwrap_err().is_cancelled());
        let n = files.read_events(&id).len();
        // The cut-off tab writes nothing more.
        s.emit(EventKind::TextDelta {
            text: "late".into(),
        });
        s.save().await;
        assert_eq!(files.read_events(&id).len(), n);
        assert_eq!(files.holder(&id).unwrap().client, "cli-1");
        assert!(matches!(
            s.take(Holder::new("tab-1", Interface::Web, "web")),
            Err(Refused::Held(_))
        ));
        // It sees the stopped turn the claim recorded.
        store.refresh(&s);
        assert!(matches!(
            s.events_after(0).last().unwrap().kind,
            EventKind::TurnDone {
                stop_reason: StopReason::Stopped
            }
        ));
        drop(cli);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
