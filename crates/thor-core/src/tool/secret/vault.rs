//! The secrets of each session: stored encrypted next to the session,
//! substituted into tool calls by reference and scrubbed from everything
//! the model, the transcript and the event log see.
//!
//! One file per session, `<id>.secrets` in the session store, encrypted with
//! XChaCha20-Poly1305. The key is kept in the macOS Keychain, or in this
//! process's memory elsewhere (the file is then unreadable after a restart).

use super::generate;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::XChaCha20Poly1305;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

/// Values shorter than this are kept and usable, but not scrubbed from tool
/// output: replacing every `1234` would mangle unrelated text.
pub const SHORT: usize = 8;
pub const SHORT_WARNING: &str = "SHORT SECRET - kept, but not hidden from tool output (too short to scrub safely)";
/// Longest name. Names become `${secret:name}` and `THOR_SECRET_NAME`.
pub const NAME_MAX: usize = 64;
/// Longest value.
pub const VALUE_MAX: usize = 64 * 1024;
/// Tools remembered per secret as "used by".
const USES_MAX: usize = 16;
const OPEN: &str = "${secret:";

/// How a secret came to be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Origin {
    /// `secret.generate`.
    Generated { alphabet: String, bits: u32 },
    /// `secret.put`: a value the model already had.
    Model,
    /// `/secret set`: typed by the user.
    User,
}

impl Origin {
    pub fn label(&self) -> String {
        match self {
            Origin::Generated { alphabet, bits } => format!("generated ({alphabet}, {bits} bits)"),
            Origin::Model => "put by the model".into(),
            Origin::User => "set by you".into(),
        }
    }
}

/// One use of a secret: the tool and the last time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Use {
    pub tool: String,
    pub at: String,
}

// No `Debug`: a value must not end up in a log line by accident.
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    value: String,
    origin: Origin,
    created: String,
    #[serde(default)]
    uses: Vec<Use>,
}

/// Everything about a secret except its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Info {
    pub name: String,
    /// Characters in the value.
    pub length: usize,
    #[serde(flatten)]
    pub origin: Origin,
    pub created: String,
    pub uses: Vec<Use>,
    /// Too short to scrub from output.
    pub short: bool,
}

impl Info {
    fn of(name: &str, e: &Entry) -> Self {
        let length = e.value.chars().count();
        Info {
            name: name.to_owned(),
            length,
            origin: e.origin.clone(),
            created: e.created.clone(),
            uses: e.uses.clone(),
            short: e.value.len() < SHORT,
        }
    }

    /// One line for `secret.list` and `/secret`.
    pub fn line(&self) -> String {
        let mut s = format!("{}  {} characters  {}  {}", self.name, self.length, self.origin.label(), self.created);
        if !self.uses.is_empty() {
            let tools: Vec<&str> = self.uses.iter().map(|u| u.tool.as_str()).collect();
            s.push_str(&format!("  used by {}", tools.join(", ")));
        }
        if self.short {
            s.push_str("  (short: not hidden from tool output)");
        }
        s
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("`{0}` is not a secret name: use 1-{NAME_MAX} letters, digits, `_` or `-`")]
    BadName(String),
    #[error("the value is empty")]
    Empty,
    #[error("the value is longer than {VALUE_MAX} bytes")]
    TooLong,
    #[error("no secret named `{name}` in this session ({})", known_text(known))]
    Unknown { name: String, known: Vec<String> },
    #[error("a secret named `{0}` already exists")]
    Exists(String),
    #[error("secret key: {0}")]
    Key(String),
    #[error("{}: {err}", path.display())]
    Io { path: PathBuf, err: std::io::Error },
}

fn known_text(known: &[String]) -> String {
    if known.is_empty() { "there are none".into() } else { format!("there are: {}", known.join(", ")) }
}

/// Where the key that encrypts the files lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// The macOS Keychain: secrets survive restarts.
    Keychain,
    /// This process only: secrets are gone when it stops.
    Memory,
}

/// A session's secrets, as last read from its file.
#[derive(Default)]
struct Open {
    entries: BTreeMap<String, Entry>,
    /// The file these came from, to notice another process writing it.
    stamp: Option<(SystemTime, u64)>,
}

struct Inner {
    /// The session store. `None`: nothing is written (tests, one-off runs
    /// without a store).
    dir: Option<PathBuf>,
    kept: Kept,
    key: Mutex<Option<[u8; 32]>>,
    open: Mutex<HashMap<String, Open>>,
}

/// The secret store. Cheap to clone; every clone is the same store.
#[derive(Clone)]
pub struct Vault(Arc<Inner>);

impl Default for Vault {
    fn default() -> Self {
        Self::memory()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= NAME_MAX && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The environment variable a shell call gets a secret in.
pub fn env_name(name: &str) -> String {
    format!("THOR_SECRET_{}", name.to_ascii_uppercase().replace('-', "_"))
}

/// Names referenced as `${secret:name}` in `text`, in order, without repeats.
pub fn refs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(OPEN) {
        let after = &rest[i + OPEN.len()..];
        let Some(end) = after.find('}') else { break };
        let name = &after[..end];
        if valid_name(name) && !out.iter().any(|n| n == name) {
            out.push(name.to_owned());
        }
        rest = &after[end.min(after.len())..];
    }
    out
}

/// Names referenced anywhere in the strings of a JSON value.
pub fn refs_json(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    walk(v, &mut |s| {
        for n in refs(s) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    });
    out
}

fn walk(v: &Value, f: &mut dyn FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(a) => a.iter().for_each(|x| walk(x, f)),
        Value::Object(o) => o.values().for_each(|x| walk(x, f)),
        _ => {}
    }
}

impl Vault {
    /// Kept in this process only; nothing is written.
    pub fn memory() -> Self {
        Vault(Arc::new(Inner { dir: None, kept: Kept::Memory, key: Mutex::new(None), open: Mutex::default() }))
    }

    /// Stored in the session store `dir`, with the key where this machine
    /// keeps it: the Keychain on macOS, this process's memory elsewhere.
    /// `THOR_SECRETS_KEY=memory` forces the latter.
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        let memory = !cfg!(target_os = "macos") || std::env::var("THOR_SECRETS_KEY").is_ok_and(|v| v == "memory");
        let kept = if memory { Kept::Memory } else { Kept::Keychain };
        Vault(Arc::new(Inner { dir: Some(dir.into()), kept, key: Mutex::new(None), open: Mutex::default() }))
    }

    /// Stored in `dir` under a given key.
    pub fn with_key(dir: impl Into<PathBuf>, key: [u8; 32]) -> Self {
        Vault(Arc::new(Inner { dir: Some(dir.into()), kept: Kept::Keychain, key: Mutex::new(Some(key)), open: Mutex::default() }))
    }

    pub fn kept(&self) -> Kept {
        self.0.kept
    }

    fn file(&self, session: &str) -> Option<PathBuf> {
        // Session ids are hex; anything else would not be a file of ours.
        let safe = !session.is_empty() && session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        self.0.dir.as_ref().filter(|_| safe).map(|d| d.join(format!("{session}.secrets")))
    }

    fn key(&self) -> Result<[u8; 32], SecretError> {
        let mut k = lock(&self.0.key);
        if let Some(k) = *k {
            return Ok(k);
        }
        let new = match self.0.kept {
            Kept::Keychain => keychain_key()?,
            Kept::Memory => process_key()?,
        };
        *k = Some(new);
        Ok(new)
    }

    fn decrypt(&self, session: &str, bytes: &[u8]) -> Option<BTreeMap<String, Entry>> {
        let file: Sealed = serde_json::from_slice(bytes).ok()?;
        let nonce = <[u8; 24]>::try_from(crate::b64::decode(&file.nonce)?).ok()?;
        let data = crate::b64::decode(&file.data)?;
        let key = self.key().ok()?;
        let plain = XChaCha20Poly1305::new(&key.into())
            .decrypt(&nonce.into(), Payload { msg: &data, aad: session.as_bytes() })
            .ok()?;
        serde_json::from_slice(&plain).ok()
    }

    fn encrypt(&self, session: &str, entries: &BTreeMap<String, Entry>) -> Result<Vec<u8>, SecretError> {
        let key = self.key()?;
        let nonce = generate::key().map_err(SecretError::Key)?;
        let nonce = <[u8; 24]>::try_from(&nonce[..24]).expect("24 of 32 bytes");
        let plain = serde_json::to_vec(entries).expect("entries serialise");
        let data = XChaCha20Poly1305::new(&key.into())
            .encrypt(&nonce.into(), Payload { msg: &plain, aad: session.as_bytes() })
            .map_err(|_| SecretError::Key("could not encrypt".into()))?;
        let sealed =
            Sealed { v: 1, pid: std::process::id(), nonce: crate::b64::encode(&nonce), data: crate::b64::encode(&data) };
        Ok(serde_json::to_vec(&sealed).expect("file serialises"))
    }

    /// Bring a session's entries up to date with its file.
    fn refresh(&self, session: &str, open: &mut Open) {
        let Some(path) = self.file(session) else { return };
        let stamp = std::fs::metadata(&path).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        if stamp == open.stamp {
            return;
        }
        let read = stamp.and_then(|_| std::fs::read(&path).ok()).and_then(|b| self.decrypt(session, &b));
        match read {
            Some(entries) => open.entries = entries,
            // Written under a key this process does not have, or gone. With
            // the key in memory this process's own copy is the truth;
            // otherwise the file is.
            None if self.0.kept == Kept::Memory => {}
            None => open.entries.clear(),
        }
        open.stamp = stamp;
    }

    fn read<R>(&self, session: &str, f: impl FnOnce(&BTreeMap<String, Entry>) -> R) -> R {
        let mut all = lock(&self.0.open);
        let open = all.entry(session.to_owned()).or_default();
        self.refresh(session, open);
        f(&open.entries)
    }

    fn change<R>(&self, session: &str, f: impl FnOnce(&mut BTreeMap<String, Entry>) -> Result<R, SecretError>) -> Result<R, SecretError> {
        let mut all = lock(&self.0.open);
        let open = all.entry(session.to_owned()).or_default();
        self.refresh(session, open);
        let mut next = open.entries.clone();
        let out = f(&mut next)?;
        if let Some(path) = self.file(session) {
            let io = |err| SecretError::Io { path: path.clone(), err };
            if next.is_empty() {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
                    _ => {}
                }
            } else {
                let body = self.encrypt(session, &next)?;
                write_private(&path, &body).map_err(io)?;
            }
            open.stamp = std::fs::metadata(&path).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        }
        open.entries = next;
        Ok(out)
    }

    /// The secrets of a session, without values.
    pub fn list(&self, session: &str) -> Vec<Info> {
        self.read(session, |e| e.iter().map(|(n, e)| Info::of(n, e)).collect())
    }

    pub fn count(&self, session: &str) -> usize {
        self.read(session, |e| e.len())
    }

    pub fn info(&self, session: &str, name: &str) -> Option<Info> {
        self.read(session, |e| e.get(name).map(|x| Info::of(name, x)))
    }

    /// Store a value under `name`. An existing one is kept unless `replace`.
    pub fn set(&self, session: &str, name: &str, value: &str, origin: Origin, replace: bool) -> Result<Info, SecretError> {
        if !valid_name(name) {
            return Err(SecretError::BadName(name.to_owned()));
        }
        if value.is_empty() {
            return Err(SecretError::Empty);
        }
        if value.len() > VALUE_MAX {
            return Err(SecretError::TooLong);
        }
        self.change(session, |entries| {
            if !replace && entries.contains_key(name) {
                return Err(SecretError::Exists(name.to_owned()));
            }
            let e = Entry { value: value.to_owned(), origin, created: crate::now_rfc3339(), uses: Vec::new() };
            let info = Info::of(name, &e);
            entries.insert(name.to_owned(), e);
            Ok(info)
        })
    }

    /// Remove one. Returns whether it was there.
    pub fn delete(&self, session: &str, name: &str) -> Result<bool, SecretError> {
        if self.info(session, name).is_none() {
            return Ok(false);
        }
        self.change(session, |entries| Ok(entries.remove(name).is_some()))
    }

    /// The value itself: for the user's eyes and for substitution only,
    /// never for anything the model reads.
    pub fn reveal(&self, session: &str, name: &str) -> Option<String> {
        self.read(session, |e| e.get(name).map(|x| x.value.clone()))
    }

    fn unknown(&self, session: &str, name: &str) -> SecretError {
        SecretError::Unknown { name: name.to_owned(), known: self.read(session, |e| e.keys().cloned().collect()) }
    }

    /// The values of `names`, for `tool` to use; the use is remembered.
    pub fn take(&self, session: &str, names: &[String], tool: &str) -> Result<Vec<String>, SecretError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let values = self.read(session, |e| names.iter().map(|n| e.get(n).map(|x| x.value.clone())).collect::<Vec<_>>());
        if let Some(i) = values.iter().position(Option::is_none) {
            return Err(self.unknown(session, &names[i]));
        }
        // Best effort: a use that could not be written down still happens.
        let _ = self.change(session, |entries| {
            let at = crate::now_rfc3339();
            for n in names {
                let Some(e) = entries.get_mut(n) else { continue };
                e.uses.retain(|u| u.tool != tool);
                e.uses.push(Use { tool: tool.to_owned(), at: at.clone() });
                if e.uses.len() > USES_MAX {
                    e.uses.remove(0);
                }
            }
            Ok(())
        });
        Ok(values.into_iter().flatten().collect())
    }

    /// `text` with every `${secret:name}` replaced by its value, for `tool`
    /// to use. A name that is not stored is an error, not left as is.
    pub fn fill(&self, session: &str, text: &str, tool: &str) -> Result<String, SecretError> {
        let names = refs(text);
        if names.is_empty() {
            return Ok(text.to_owned());
        }
        let values = self.take(session, &names, tool)?;
        let mut out = text.to_owned();
        for (n, v) in names.iter().zip(values) {
            out = out.replace(&format!("{OPEN}{n}}}"), &v);
        }
        Ok(out)
    }

    /// [`fill`](Self::fill) over every string of a JSON value.
    pub fn fill_json(&self, session: &str, v: &Value, tool: &str) -> Result<Value, SecretError> {
        if refs_json(v).is_empty() {
            return Ok(v.clone());
        }
        Ok(match v {
            Value::String(s) => Value::String(self.fill(session, s, tool)?),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.fill_json(session, x, tool)).collect::<Result<_, _>>()?),
            Value::Object(o) => {
                let mut out = serde_json::Map::new();
                for (k, x) in o {
                    out.insert(k.clone(), self.fill_json(session, x, tool)?);
                }
                Value::Object(out)
            }
            other => other.clone(),
        })
    }

    /// Stored values long enough to scrub, longest first, with their names.
    fn scrubbable(&self, session: &str) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self.read(session, |e| {
            e.iter().filter(|(_, x)| x.value.len() >= SHORT).map(|(n, x)| (n.clone(), x.value.clone())).collect()
        });
        v.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
        v
    }

    /// `text` as the model, the transcript and the event log may see it:
    /// every stored value replaced by `[secret:name]`.
    pub fn scrub(&self, session: &str, text: &str) -> String {
        let mut out = text.to_owned();
        for (name, value) in self.scrubbable(session) {
            if out.contains(&value) {
                out = out.replace(&value, &format!("[secret:{name}]"));
            }
        }
        out
    }

    /// A message the user typed, with stored values replaced by their
    /// `${secret:name}` reference. Returns how many secrets were found.
    pub fn scrub_user(&self, session: &str, text: &str) -> (String, usize) {
        let mut out = text.to_owned();
        let mut found = 0;
        for (name, value) in self.scrubbable(session) {
            if out.contains(&value) {
                out = out.replace(&value, &format!("{OPEN}{name}}}"));
                found += 1;
            }
        }
        (out, found)
    }

    /// Forget a session's secrets and delete its file.
    pub fn forget(&self, session: &str) {
        lock(&self.0.open).remove(session);
        if let Some(path) = self.file(session) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Delete the files nobody can read any more: written under a key that
    /// lived in a process that has stopped. A file whose writer still runs
    /// is left alone (its key may live in that process's memory). Returns
    /// how many were removed.
    pub fn sweep(&self) -> usize {
        let Some(dir) = &self.0.dir else { return 0 };
        let mut removed = 0;
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            let Some(session) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".secrets")) else {
                continue;
            };
            let bytes = std::fs::read(&path).unwrap_or_default();
            let readable = self.decrypt(session, &bytes).is_some();
            let ours = lock(&self.0.open).get(session).is_some_and(|o| !o.entries.is_empty());
            let writer = serde_json::from_slice::<Sealed>(&bytes).map(|f| f.pid).unwrap_or(0);
            let writer_runs = writer != std::process::id() && crate::store::pid_alive(writer);
            if !readable && !ours && !writer_runs && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

/// The file format: a nonce and the sealed JSON of the entries.
#[derive(Serialize, Deserialize)]
struct Sealed {
    v: u32,
    /// The process that wrote the file.
    #[serde(default)]
    pid: u32,
    nonce: String,
    data: String,
}

/// Write atomically, readable by the owner only.
fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("secrets.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(&tmp)?.write_all(body)?;
    std::fs::rename(&tmp, path)
}

/// The key of this process, made on first use and never written anywhere.
fn process_key() -> Result<[u8; 32], SecretError> {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    if let Some(k) = KEY.get() {
        return Ok(*k);
    }
    let k = generate::key().map_err(SecretError::Key)?;
    Ok(*KEY.get_or_init(|| k))
}

/// The key in the login Keychain, made on first use.
#[cfg(target_os = "macos")]
fn keychain_key() -> Result<[u8; 32], SecretError> {
    use security_framework::passwords::{get_generic_password, set_generic_password};
    const SERVICE: &str = "thor session secrets";
    const ACCOUNT: &str = "key";
    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;
    match get_generic_password(SERVICE, ACCOUNT) {
        Ok(bytes) => <[u8; 32]>::try_from(bytes.as_slice())
            .map_err(|_| SecretError::Key(format!("the Keychain item `{SERVICE}` is not a thor key; remove it to start over"))),
        Err(e) if e.code() == NOT_FOUND => {
            let k = generate::key().map_err(SecretError::Key)?;
            set_generic_password(SERVICE, ACCOUNT, &k).map_err(|e| SecretError::Key(format!("Keychain: {e}")))?;
            Ok(k)
        }
        // Locked or refused: do not replace a key that may still be there.
        Err(e) => Err(SecretError::Key(format!("Keychain: {e}"))),
    }
}

#[cfg(not(target_os = "macos"))]
fn keychain_key() -> Result<[u8; 32], SecretError> {
    process_key()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmp_dir;
    use serde_json::json;

    const S: &str = "abc123";

    fn vault() -> Vault {
        Vault::memory()
    }

    #[test]
    fn names_and_references() {
        assert!(valid_name("db_password") && valid_name("api-key-2"));
        for bad in ["", "a b", "a.b", "a}", "가", &"x".repeat(NAME_MAX + 1)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(env_name("api-key"), "THOR_SECRET_API_KEY");
        assert_eq!(refs("a ${secret:one} b ${secret:two}${secret:one} ${secret:bad name} ${secret:open"), ["one", "two"]);
        assert_eq!(refs("plain $secret {secret:x}"), Vec::<String>::new());
        assert_eq!(refs_json(&json!({"h": {"Authorization": "Bearer ${secret:tok}"}, "q": ["${secret:id}", 3]})), ["tok", "id"]);
    }

    #[test]
    fn stores_lists_and_deletes_without_showing_values() {
        let v = vault();
        let info = v.set(S, "tok", "s3cr3t-value-123", Origin::Model, false).unwrap();
        assert_eq!((info.length, info.short), (16, false));
        assert!(matches!(v.set(S, "tok", "other-value", Origin::User, false), Err(SecretError::Exists(_))));
        v.set(S, "tok", "replaced-value-9", Origin::User, true).unwrap();
        assert_eq!(v.reveal(S, "tok").as_deref(), Some("replaced-value-9"));
        assert!(matches!(v.set(S, "no good", "x", Origin::User, false), Err(SecretError::BadName(_))));
        assert!(matches!(v.set(S, "empty", "", Origin::User, false), Err(SecretError::Empty)));

        let list = v.list(S);
        assert_eq!(list.len(), 1);
        // Nothing that describes a secret carries its value.
        let shown = format!("{list:?} {} {}", list[0].line(), serde_json::to_string(&list).unwrap());
        assert!(!shown.contains("replaced-value-9"), "{shown}");
        assert!(shown.contains("set by you"));

        // Another session sees nothing.
        assert_eq!(v.count("other"), 0);
        assert!(v.delete(S, "tok").unwrap());
        assert!(!v.delete(S, "tok").unwrap());
        assert_eq!(v.count(S), 0);
    }

    #[test]
    fn fills_references_and_remembers_the_use() {
        let v = vault();
        v.set(S, "tok", "s3cr3t-value-123", Origin::Model, false).unwrap();
        v.set(S, "id", "user-0042-xyz", Origin::Model, false).unwrap();
        assert_eq!(v.fill(S, "KEY=${secret:tok}\nID=${secret:id}\nAGAIN=${secret:tok}", "fs.write").unwrap(), "KEY=s3cr3t-value-123\nID=user-0042-xyz\nAGAIN=s3cr3t-value-123");
        assert_eq!(v.fill(S, "no references", "fs.write").unwrap(), "no references");
        let err = v.fill(S, "${secret:nope}", "fs.write").unwrap_err().to_string();
        assert!(err.contains("no secret named `nope`") && err.contains("id, tok"), "{err}");

        let filled = v.fill_json(S, &json!({"headers": {"Authorization": "Bearer ${secret:tok}"}, "n": 1, "list": ["${secret:id}"]}), "mcp.x.y").unwrap();
        assert_eq!(filled, json!({"headers": {"Authorization": "Bearer s3cr3t-value-123"}, "n": 1, "list": ["user-0042-xyz"]}));

        v.take(S, &["tok".to_owned()], "fs.write").unwrap();
        let uses: Vec<String> = v.info(S, "tok").unwrap().uses.into_iter().map(|u| u.tool).collect();
        assert_eq!(uses, ["mcp.x.y", "fs.write"], "one entry per tool, latest last");
    }

    #[test]
    fn scrubs_output_and_user_messages() {
        let v = vault();
        v.set(S, "tok", "s3cr3t-value-123", Origin::Model, false).unwrap();
        v.set(S, "longer", "s3cr3t-value-123-and-more", Origin::Model, false).unwrap();
        v.set(S, "pin", "1234", Origin::User, false).unwrap();
        assert_eq!(
            v.scrub(S, "API_KEY=s3cr3t-value-123\nOTHER=s3cr3t-value-123-and-more\nport 1234"),
            "API_KEY=[secret:tok]\nOTHER=[secret:longer]\nport 1234",
            "the longest value wins; a short one is left alone"
        );
        assert!(v.info(S, "pin").unwrap().short);
        assert_eq!(v.scrub_user(S, "use s3cr3t-value-123 please"), ("use ${secret:tok} please".to_owned(), 1));
        assert_eq!(v.scrub_user(S, "nothing here"), ("nothing here".to_owned(), 0));
        assert_eq!(v.scrub("other", "s3cr3t-value-123"), "s3cr3t-value-123");
    }

    #[test]
    fn files_are_encrypted_and_follow_the_key() {
        let dir = tmp_dir("vault");
        let key = [7u8; 32];
        let v = Vault::with_key(&dir, key);
        v.set(S, "tok", "s3cr3t-value-123", Origin::User, false).unwrap();
        let path = dir.join(format!("{S}.secrets"));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("s3cr3t") && !raw.contains("tok"), "{raw}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Another process with the same key reads it, and sees later writes.
        let again = Vault::with_key(&dir, key);
        assert_eq!(again.reveal(S, "tok").as_deref(), Some("s3cr3t-value-123"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        v.set(S, "two", "another-value-456", Origin::User, false).unwrap();
        assert_eq!(again.count(S), 2);

        // The file belongs to its session: renamed, it does not open.
        std::fs::copy(&path, dir.join("other.secrets")).unwrap();
        assert_eq!(again.count("other"), 0);

        // Without the key nothing is readable, and a sweep removes it.
        let stranger = Vault::with_key(&dir, [9u8; 32]);
        assert_eq!(stranger.count(S), 0);
        assert_eq!(stranger.sweep(), 2);
        assert!(!path.exists());

        // The last secret gone, so is the file.
        v.set(S, "tok", "s3cr3t-value-123", Origin::User, true).unwrap();
        v.forget(S);
        assert!(!path.exists());
        assert_eq!(v.count(S), 0);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_memory_key_keeps_this_process_s_copy() {
        let dir = tmp_dir("vault-mem");
        let v = Vault(Arc::new(Inner { dir: Some(dir.clone()), kept: Kept::Memory, key: Mutex::new(None), open: Mutex::default() }));
        v.set(S, "tok", "s3cr3t-value-123", Origin::User, false).unwrap();
        // Its file disappears (another process swept it): the secret stays.
        std::fs::remove_file(dir.join(format!("{S}.secrets"))).unwrap();
        assert_eq!(v.reveal(S, "tok").as_deref(), Some("s3cr3t-value-123"));
        // And its own files are not swept while it holds them.
        v.set(S, "two", "another-value-456", Origin::User, false).unwrap();
        assert_eq!(v.sweep(), 0);
        std::fs::remove_dir_all(dir).ok();
    }
}
