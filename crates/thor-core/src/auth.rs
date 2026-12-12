//! API keys saved with `thor auth`, one per endpoint name.
//!
//! Stored in `$XDG_DATA_HOME/thor/auth.json` (else `~/.local/share/thor/auth.json`),
//! readable by the owner only. The endpoint's environment variable
//! (`api_key_env`) still wins over a saved key, so CI and one-off overrides work.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Credential {
    Api { key: String },
}

impl Credential {
    pub fn key(&self) -> &str {
        match self {
            Credential::Api { key } => key,
        }
    }
}

/// Endpoint name to credential.
pub type Store = BTreeMap<String, Credential>;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("neither $XDG_DATA_HOME nor $HOME is set")]
    NoHome,
    #[error("{}: {err}", path.display())]
    Io { path: PathBuf, err: std::io::Error },
    #[error("{}: {err}", path.display())]
    Invalid { path: PathBuf, err: serde_json::Error },
    #[error("the key is empty")]
    EmptyKey,
}

/// Where keys are saved.
pub fn path() -> Result<PathBuf, AuthError> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::home_dir().map(|h| h.join(".local/share")))
        .map(|base| base.join("thor/auth.json"))
        .ok_or(AuthError::NoHome)
}

pub fn load() -> Result<Store, AuthError> {
    load_from(&path()?)
}

/// The saved key for an endpoint, if any. A missing or unreadable file counts as none.
pub fn get(name: &str) -> Option<String> {
    load().ok()?.get(name).map(|c| c.key().to_owned())
}

/// Save a key for an endpoint, replacing any earlier one. Returns the file written.
pub fn set(name: &str, key: &str) -> Result<PathBuf, AuthError> {
    let path = path()?;
    set_in(&path, name, key)?;
    Ok(path)
}

/// Forget the saved key for an endpoint. Returns whether there was one.
pub fn remove(name: &str) -> Result<bool, AuthError> {
    remove_in(&path()?, name)
}

pub fn load_from(path: &Path) -> Result<Store, AuthError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| AuthError::Invalid { path: path.to_owned(), err }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::new()),
        Err(err) => Err(AuthError::Io { path: path.to_owned(), err }),
    }
}

pub fn set_in(path: &Path, name: &str, key: &str) -> Result<(), AuthError> {
    let key = key.trim();
    if key.is_empty() {
        return Err(AuthError::EmptyKey);
    }
    let mut store = load_from(path)?;
    store.insert(name.to_owned(), Credential::Api { key: key.to_owned() });
    save_to(path, &store)
}

pub fn remove_in(path: &Path, name: &str) -> Result<bool, AuthError> {
    let mut store = load_from(path)?;
    if store.remove(name).is_none() {
        return Ok(false);
    }
    save_to(path, &store)?;
    Ok(true)
}

/// Write the whole store atomically, mode 0600.
fn save_to(path: &Path, store: &Store) -> Result<(), AuthError> {
    let io = |err| AuthError::Io { path: path.to_owned(), err };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let body = serde_json::to_vec_pretty(store).expect("store serialises");
    {
        use std::io::Write;
        let mut f = opts.open(&tmp).map_err(io)?;
        f.write_all(&body).map_err(io)?;
        f.write_all(b"\n").map_err(io)?;
    }
    std::fs::rename(&tmp, path).map_err(io)
}

/// Where an endpoint's key comes from, in order of precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// The endpoint's environment variable is set.
    Env(String),
    /// Saved with `thor auth`.
    Saved,
    None,
}

/// Pick the key: the environment first, then the saved key.
pub fn resolve(env: Option<String>, saved: Option<String>) -> Option<String> {
    env.filter(|k| !k.trim().is_empty())
        .or(saved.filter(|k| !k.trim().is_empty()))
        .map(|k| k.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "thor-auth-{}-{}",
            std::process::id(),
            {
                static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            }
        ));
        d.join("thor/auth.json")
    }

    #[test]
    fn set_replace_remove_roundtrip() {
        let p = tmp();
        assert!(load_from(&p).unwrap().is_empty());
        set_in(&p, "zima", "  k1\n").unwrap();
        set_in(&p, "other", "k2").unwrap();
        set_in(&p, "zima", "k3").unwrap();
        let s = load_from(&p).unwrap();
        assert_eq!(s["zima"].key(), "k3");
        assert_eq!(s["other"].key(), "k2");
        assert!(remove_in(&p, "zima").unwrap());
        assert!(!remove_in(&p, "zima").unwrap());
        assert_eq!(load_from(&p).unwrap().len(), 1);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains(r#""type": "api""#), "{text}");
        std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp();
        set_in(&p, "zima", "k").unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn empty_key_rejected() {
        assert!(matches!(set_in(&tmp(), "zima", " \n"), Err(AuthError::EmptyKey)));
    }

    #[test]
    fn env_wins_over_saved() {
        assert_eq!(resolve(Some("e".into()), Some("s".into())).as_deref(), Some("e"));
        assert_eq!(resolve(Some("".into()), Some("s".into())).as_deref(), Some("s"));
        assert_eq!(resolve(None, Some(" s\n".into())).as_deref(), Some("s"));
        assert_eq!(resolve(None, None), None);
    }
}
