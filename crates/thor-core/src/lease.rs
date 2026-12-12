//! Session ownership. A client (one `thor` run, one browser tab through
//! thord, one `thor acp` session) holds a session for as long as it has it
//! open, not just during a turn. The holder is recorded in `<id>.lock`:
//!
//! ```json
//! {"client":"6f1c…","interface":"cli","pid":1234,"host":"mbp","label":"thor in ~/Projects/atlas",
//!  "since":"2026-12-12T06:04:00Z","heartbeat":"2026-12-12T06:12:31Z"}
//! ```
//!
//! Holders refresh `heartbeat` every [`HEARTBEAT_EVERY`]. A lease is free when
//! the file is missing, its process is gone (same host), or its heartbeat is
//! older than [`STALE_AFTER`]. Opening a free session takes it; a held one is
//! only taken by an explicit claim, which overwrites the record even if the
//! old holder is alive. The old holder notices within [`POLL_EVERY`] (it
//! polls the file and compares `client`), stops its turn and never writes to
//! the session again: every write goes through [`Lease::check`].

use crate::events::{Event, EventKind, StopReason};
use crate::store::{Interface, Saved, State, Store, StoreError};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often a holder refreshes its heartbeat.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// A heartbeat older than this frees the lease.
pub const STALE_AFTER: Duration = Duration::from_secs(20);
/// How often a holder checks it still holds the lease.
pub const POLL_EVERY: Duration = Duration::from_millis(500);

/// Who holds a session, as written in `<id>.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    /// A random id per client instance (a `thor` run, a browser tab, an
    /// editor session). Leases are compared by it.
    pub client: String,
    pub interface: Interface,
    /// The process holding it (for the web: thord).
    pub pid: u32,
    /// The host name of that process.
    pub host: String,
    /// Human text, e.g. `thor in ~/Projects/atlas` or `web (Safari)`.
    pub label: String,
    /// When this holder took the session (RFC 3339).
    pub since: String,
    /// The last time the holder said it is still there (RFC 3339).
    pub heartbeat: String,
}

impl Holder {
    /// A record for this process, taken now.
    pub fn new(client: impl Into<String>, interface: Interface, label: impl Into<String>) -> Self {
        let now = crate::now_rfc3339();
        Self {
            client: client.into(),
            interface,
            pid: std::process::id(),
            host: hostname(),
            label: label.into(),
            since: now.clone(),
            heartbeat: now,
        }
    }

    /// Whether this record still holds its session at `now` (Unix seconds):
    /// its heartbeat is at most [`STALE_AFTER`] old and, on this host, its
    /// process is alive.
    pub fn live_at(&self, now: i64) -> bool {
        let fresh = crate::parse_rfc3339(&self.heartbeat)
            .is_some_and(|t| now - t <= STALE_AFTER.as_secs() as i64);
        fresh && (self.host != hostname() || crate::store::pid_alive(self.pid))
    }

    pub fn live(&self) -> bool {
        self.live_at(crate::now_secs())
    }

    /// Who this is, in words: `thor in ~/Projects/atlas (terminal, pid 1234)`,
    /// `web (Safari)`, `Zed in ~/x (editor, pid 99)`; the host is added when it is
    /// another machine.
    pub fn describe(&self) -> String {
        let mut s = match self.interface {
            Interface::Cli => format!("{} (terminal, pid {})", self.label, self.pid),
            Interface::Web => self.label.clone(),
            Interface::Acp => format!("{} (editor, pid {})", self.label, self.pid),
        };
        if self.host != hostname() {
            s.push_str(&format!(" on {}", self.host));
        }
        s
    }

    /// Same holder taking the same lease (heartbeats aside).
    fn same_take(&self, other: &Holder) -> bool {
        self.client == other.client && self.since == other.since && self.pid == other.pid
    }
}

/// "claimed by web (Safari) at 15:12", or why there is no holder.
pub fn claimed_by(by: Option<&Holder>) -> String {
    match by {
        Some(h) => format!(
            "claimed by {} at {}",
            h.describe(),
            crate::local_hm(&h.since)
        ),
        None => "its lease file was removed".to_owned(),
    }
}

/// This machine's host name.
pub fn hostname() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its whole length; gethostname writes
        // at most that many bytes.
        let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
        if r != 0 {
            return "localhost".to_owned();
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    })
    .clone()
}

/// A fresh client id, shaped like a random (v4) UUID.
pub fn new_client_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let word = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        h.write_u32(std::process::id());
        h.write_u64(N.fetch_add(1, Ordering::Relaxed));
        h.write_u64(salt);
        h.finish()
    };
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&word(1).to_be_bytes());
    b[8..].copy_from_slice(&word(2).to_be_bytes());
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Whether a lease is still ours.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseState {
    Held,
    /// Someone claimed it (their record), or the file is gone (None).
    Lost(Option<Holder>),
}

/// A session held by this client. Dropping it (or [`Lease::release`])
/// removes `<id>.lock` if the record is still this one.
#[derive(Debug)]
pub struct Lease {
    store: Store,
    id: String,
    me: Holder,
    armed: AtomicBool,
}

impl Lease {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The record as taken (its heartbeat is the first one).
    pub fn holder(&self) -> &Holder {
        &self.me
    }

    pub fn client(&self) -> &str {
        &self.me.client
    }

    /// Whether the record in `<id>.lock` is still ours.
    pub fn state(&self) -> LeaseState {
        match self.store.read_lease(&self.id) {
            Some(h) if h.client == self.me.client => LeaseState::Held,
            other => LeaseState::Lost(other),
        }
    }

    /// Ok while we hold the lease; [`StoreError::CutOff`] once someone else does.
    pub fn check(&self) -> Result<(), StoreError> {
        match self.state() {
            LeaseState::Held => Ok(()),
            LeaseState::Lost(by) => Err(StoreError::CutOff {
                id: self.id.clone(),
                by: by.map(Box::new),
            }),
        }
    }

    /// Refresh the heartbeat, if we still hold the lease.
    pub fn heartbeat(&self) -> Result<(), StoreError> {
        let _guard = self.store.lease_guard()?;
        self.check()?;
        let mut rec = self.me.clone();
        rec.heartbeat = crate::now_rfc3339();
        self.store.write_lease(&self.id, &rec)
    }

    /// Append an event to the session's log, if we still hold it.
    pub fn append_event(&self, ev: &Event) -> Result<(), StoreError> {
        self.check()?;
        self.store.append_event(&self.id, ev)
    }

    /// Save the session, if we still hold it.
    pub fn save(&self, saved: &Saved) -> Result<(), StoreError> {
        if saved.session.id != self.id {
            return Err(StoreError::Io {
                path: self.store.dir().join(format!("{}.json", saved.session.id)),
                err: format!("the lease is for session {}", self.id),
            });
        }
        self.check()?;
        self.store.save(saved)
    }

    /// Give the session up: remove `<id>.lock` if it is still ours.
    pub fn release(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        let Ok(_guard) = self.store.lease_guard() else {
            return;
        };
        if self
            .store
            .read_lease(&self.id)
            .is_some_and(|h| h.same_take(&self.me))
        {
            let _ = std::fs::remove_file(self.store.lease_path(&self.id));
        }
    }

    /// Forget this lease without touching the file: for a lease replaced by a
    /// newer one of the same client.
    pub fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.release();
    }
}

impl Store {
    /// The record in `<id>.lock`, live or not.
    pub fn read_lease(&self, id: &str) -> Option<Holder> {
        serde_json::from_slice(&std::fs::read(self.lease_path(id)).ok()?).ok()
    }

    /// Who holds `id` now, if anyone: a live record.
    pub fn holder(&self, id: &str) -> Option<Holder> {
        self.read_lease(id).filter(Holder::live)
    }

    /// Take `id` if it is free (or already this client's). Fails with
    /// [`StoreError::Held`] naming the live holder otherwise.
    pub fn acquire(&self, id: &str, me: Holder) -> Result<Lease, StoreError> {
        let _guard = self.lease_guard()?;
        if let Some(h) = self.holder(id).filter(|h| h.client != me.client) {
            return Err(StoreError::Held {
                id: id.to_owned(),
                holder: Box::new(h),
            });
        }
        self.write_lease(id, &me)?;
        Ok(Lease {
            store: self.clone(),
            id: id.to_owned(),
            me,
            armed: AtomicBool::new(true),
        })
    }

    /// Take `id` even if someone else holds it; they are cut off. Returns the
    /// lease and the live holder it was taken from, if any.
    pub fn claim(&self, id: &str, me: Holder) -> Result<(Lease, Option<Holder>), StoreError> {
        let _guard = self.lease_guard()?;
        let before = self.holder(id).filter(|h| h.client != me.client);
        self.write_lease(id, &me)?;
        Ok((
            Lease {
                store: self.clone(),
                id: id.to_owned(),
                me,
                armed: AtomicBool::new(true),
            },
            before,
        ))
    }

    pub(crate) fn write_lease(&self, id: &str, h: &Holder) -> Result<(), StoreError> {
        let path = self.lease_path(id);
        let tmp = self
            .dir()
            .join(format!(".{id}.lock.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec(h).map_err(|e| StoreError::Io {
            path: path.clone(),
            err: e.to_string(),
        })?;
        let io = |p: &std::path::Path, e: std::io::Error| StoreError::Io {
            path: p.to_owned(),
            err: e.to_string(),
        };
        let mut f = std::fs::File::create(&tmp).map_err(|e| io(&tmp, e))?;
        f.write_all(&bytes).map_err(|e| io(&tmp, e))?;
        drop(f);
        std::fs::rename(&tmp, &path).map_err(|e| io(&path, e))
    }

    /// An exclusive lock (flock on `.leases.lock` in the store) held while a
    /// lease record is read and rewritten, so a heartbeat never overwrites a
    /// claim made between its check and its write.
    pub(crate) fn lease_guard(&self) -> Result<std::fs::File, StoreError> {
        use std::os::fd::AsRawFd as _;
        let path = self.dir().join(".leases.lock");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| StoreError::Io {
                path: path.clone(),
                err: e.to_string(),
            })?;
        // SAFETY: the descriptor is valid while `f` lives; closing it releases the lock.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(StoreError::Io {
                path,
                err: std::io::Error::last_os_error().to_string(),
            });
        }
        Ok(f)
    }
}

/// After claiming a session: a turn the old holder left running (it was cut
/// off mid-turn and may write nothing more) is recorded as stopped, so every
/// viewer sees it end. Returns true if there was one.
pub fn settle_after_claim(lease: &Lease) -> Result<bool, StoreError> {
    let store = &lease.store;
    let mut saved = match store.load(lease.id()) {
        Ok(s) => s,
        Err(StoreError::NotFound(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    // thord marks a turn running only in memory, so also look at the log.
    if !matches!(saved.session.state, State::Running | State::Waiting)
        && !turn_open(store, lease.id())
    {
        return Ok(false);
    }
    let last = store
        .read_events(lease.id())
        .last()
        .map(|e| e.seq)
        .unwrap_or(0);
    let ev = Event {
        seq: last + 1,
        at: crate::now_rfc3339(),
        kind: EventKind::TurnDone {
            stop_reason: StopReason::Stopped,
        },
    };
    lease.append_event(&ev)?;
    saved.session.state = State::Stopped;
    saved.session.updated_at = crate::now_rfc3339();
    lease.save(&saved)?;
    Ok(true)
}

/// Whether the log has a user message after its last `turn_done` or `error`.
fn turn_open(store: &Store, id: &str) -> bool {
    let evs = store.read_events(id);
    let last_done = evs
        .iter()
        .rposition(|e| matches!(e.kind, EventKind::TurnDone { .. } | EventKind::Error { .. }));
    let last_user = evs
        .iter()
        .rposition(|e| matches!(e.kind, EventKind::UserMessage { .. }));
    match (last_user, last_done) {
        (Some(u), Some(d)) => u > d,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Keeps a lease alive from a thread of its own: checks it every
/// [`POLL_EVERY`] and refreshes the heartbeat every [`HEARTBEAT_EVERY`].
/// Once the lease is lost the thread stops and [`Watch::lost`] resolves.
pub struct Watch {
    rx: tokio::sync::watch::Receiver<LeaseState>,
    flag: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Watch {
    pub fn start(lease: Arc<Lease>) -> Self {
        let (tx, rx) = tokio::sync::watch::channel(LeaseState::Held);
        let flag = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (f, s) = (flag.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut beat = Instant::now();
            while !s.load(Ordering::SeqCst) {
                std::thread::sleep(POLL_EVERY);
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let mut state = lease.state();
                if state == LeaseState::Held && beat.elapsed() >= HEARTBEAT_EVERY {
                    beat = Instant::now();
                    if let Err(StoreError::CutOff { by, .. }) = lease.heartbeat() {
                        state = LeaseState::Lost(by.map(|b| *b));
                    }
                }
                if let LeaseState::Lost(_) = state {
                    f.store(true, Ordering::SeqCst);
                    tx.send_replace(state);
                    break;
                }
            }
        });
        Self { rx, flag, stop }
    }

    /// Set once the lease is lost; cheap to poll from a key-reading loop.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }

    pub fn state(&self) -> LeaseState {
        self.rx.borrow().clone()
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<LeaseState> {
        self.rx.clone()
    }
}

/// Resolves with the new holder once the watched lease is lost.
pub async fn lost(mut rx: tokio::sync::watch::Receiver<LeaseState>) -> Option<Holder> {
    let seen = rx
        .wait_for(|s| matches!(s, LeaseState::Lost(_)))
        .await
        .map(|s| match &*s {
            LeaseState::Lost(by) => by.clone(),
            LeaseState::Held => None,
        });
    match seen {
        Ok(by) => by,
        // The watcher stopped without losing the lease: never resolve.
        Err(_) => std::future::pending().await,
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Meta;

    fn store(tag: &str) -> Store {
        Store::open(crate::store::tests::temp_dir(tag)).unwrap()
    }

    fn cli(client: &str) -> Holder {
        Holder::new(client, Interface::Cli, "thor in ~/x")
    }

    #[test]
    fn take_free_and_release() {
        let s = store("lease-take");
        assert_eq!(s.holder("s1"), None);
        let lease = s.acquire("s1", cli("a")).unwrap();
        assert_eq!(s.holder("s1").unwrap().client, "a");
        assert_eq!(lease.state(), LeaseState::Held);
        lease.heartbeat().unwrap();
        // The same client may take it again (e.g. reopening).
        let again = s.acquire("s1", cli("a")).unwrap();
        again.disarm();
        // Someone else may not.
        match s.acquire("s1", cli("b")) {
            Err(StoreError::Held { holder, .. }) => assert_eq!(holder.client, "a"),
            other => panic!("{other:?}"),
        }
        drop(lease);
        assert_eq!(s.read_lease("s1"), None, "released on drop");
        let _b = s.acquire("s1", cli("b")).unwrap();
        std::fs::remove_dir_all(s.dir()).unwrap();
    }

    #[test]
    fn stale_by_heartbeat_and_by_pid() {
        let s = store("lease-stale");
        // A heartbeat 21 s old is stale even though the process lives.
        let mut old = cli("old");
        old.heartbeat = crate::rfc3339(crate::now_secs() - 21);
        assert!(!old.live());
        old.heartbeat = crate::rfc3339(crate::now_secs() - 19);
        assert!(old.live());
        old.heartbeat = crate::rfc3339(crate::now_secs() - 21);
        s.write_lease("s1", &old).unwrap();
        assert_eq!(s.holder("s1"), None);
        let lease = s.acquire("s1", cli("new")).unwrap();
        assert_eq!(s.holder("s1").unwrap().client, "new");
        drop(lease);

        // A fresh heartbeat from a dead process on this host is stale too.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let mut gone = cli("gone");
        gone.pid = dead;
        assert!(!gone.live());
        s.write_lease("s2", &gone).unwrap();
        assert_eq!(s.holder("s2"), None);
        s.acquire("s2", cli("new")).unwrap().disarm();
        // On another host the pid cannot be checked: only the heartbeat counts.
        gone.host = "elsewhere.invalid".into();
        assert!(gone.live());
        assert!(gone.describe().ends_with(" on elsewhere.invalid"));
        std::fs::remove_dir_all(s.dir()).unwrap();
    }

    #[test]
    fn claim_cuts_the_old_holder_off() {
        let s = store("lease-claim");
        let old = s.acquire("s1", cli("old")).unwrap();
        let mut meta = Meta::new("s1", "ep", "m", std::path::Path::new("/"), Interface::Cli);
        meta.state = State::Running;
        old.save(&Saved {
            session: meta.clone(),
            history: Vec::new(),
        })
        .unwrap();
        let ev = |seq: u64, kind| Event {
            seq,
            at: crate::now_rfc3339(),
            kind,
        };
        old.append_event(&ev(1, EventKind::UserMessage { text: "hi".into() }))
            .unwrap();

        let web = Holder::new("tab", Interface::Web, "web (Safari)");
        let (new, before) = s.claim("s1", web).unwrap();
        assert_eq!(before.unwrap().client, "old");
        assert_eq!(new.state(), LeaseState::Held);
        // The old holder is cut off: its guarded writes are refused.
        match old.state() {
            LeaseState::Lost(Some(h)) => assert_eq!(h.client, "tab"),
            other => panic!("{other:?}"),
        }
        let err = old
            .append_event(&ev(
                2,
                EventKind::TextDelta {
                    text: "late".into(),
                },
            ))
            .unwrap_err();
        assert!(matches!(err, StoreError::CutOff { .. }));
        assert!(
            err.to_string().contains("claimed by web (Safari) at "),
            "{err}"
        );
        assert!(
            old.save(&Saved {
                session: meta,
                history: Vec::new()
            })
            .is_err()
        );
        assert!(old.heartbeat().is_err());
        assert_eq!(s.read_events("s1").len(), 1);
        // The turn it left running is recorded as stopped by the new holder.
        assert!(settle_after_claim(&new).unwrap());
        assert!(matches!(
            s.read_events("s1")[1].kind,
            EventKind::TurnDone {
                stop_reason: StopReason::Stopped
            }
        ));
        assert_eq!(s.load("s1").unwrap().session.state, State::Stopped);
        assert!(!settle_after_claim(&new).unwrap());
        // Dropping the cut-off lease leaves the new holder's record alone.
        drop(old);
        assert_eq!(s.holder("s1").unwrap().client, "tab");
        std::fs::remove_dir_all(s.dir()).unwrap();
    }

    #[test]
    fn watch_notices_a_claim() {
        let s = store("lease-watch");
        let lease = Arc::new(s.acquire("s1", cli("a")).unwrap());
        let w = Watch::start(lease.clone());
        assert_eq!(w.state(), LeaseState::Held);
        let (_b, _) = s.claim("s1", cli("b")).unwrap();
        let t = Instant::now();
        while !w.flag().load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(3), "not noticed");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(t.elapsed() < Duration::from_millis(1500));
        assert!(matches!(w.state(), LeaseState::Lost(Some(ref h)) if h.client == "b"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(rt.block_on(lost(w.subscribe())).unwrap().client, "b");
        std::fs::remove_dir_all(s.dir()).unwrap();
    }

    #[test]
    fn client_ids_look_like_uuids() {
        let a = new_client_id();
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert_ne!(a, new_client_id());
    }
}
