//! Saved CLI sessions, one JSON file each under
//! `$XDG_DATA_HOME/thor/cli/` (else `~/.local/share/thor/cli/`), so a
//! conversation can continue with `thor --resume ID`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thor_core::agent::Agent;
use thor_core::provider::{Block, Message, Role};

#[derive(Serialize, Deserialize)]
pub struct Saved {
    pub id: String,
    pub title: String,
    pub endpoint: String,
    pub cwd: PathBuf,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    pub history: Vec<Message>,
}

pub fn dir() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| thor_core::home_dir().map(|h| h.join(".local/share")))
        .ok_or_else(|| anyhow::anyhow!("neither $XDG_DATA_HOME nor $HOME is set"))?;
    Ok(base.join("thor/cli"))
}

pub fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos(),
    );
    h.write_u32(std::process::id());
    format!("{:08x}", h.finish() as u32)
}

/// The first user text, on one line, at most 60 characters.
pub fn title_of(history: &[Message]) -> String {
    let text = history
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or("");
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(60) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line,
    }
}

pub fn save(id: &str, agent: &Agent) -> anyhow::Result<()> {
    let d = dir()?;
    std::fs::create_dir_all(&d)?;
    let path = d.join(format!("{id}.json"));
    let now = thor_core::now_rfc3339();
    let created_at = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Saved>(&b).ok())
        .map(|s| s.created_at)
        .unwrap_or_else(|| now.clone());
    let s = Saved {
        id: id.to_owned(),
        title: title_of(&agent.history),
        endpoint: agent.endpoint.name.clone(),
        cwd: agent.cwd.clone(),
        created_at,
        updated_at: now,
        input_tokens: agent.usage.input_tokens,
        output_tokens: agent.usage.output_tokens,
        history: agent.history.clone(),
    };
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&s)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Load by id or unique id prefix.
pub fn load(prefix: &str) -> anyhow::Result<Saved> {
    let d = dir()?;
    let ids = ids_in(&d);
    let id = pick(prefix, &ids)?;
    let bytes = std::fs::read(d.join(format!("{id}.json")))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// An exact id wins; otherwise the prefix must match exactly one id.
fn pick<'a>(prefix: &str, ids: &'a [String]) -> anyhow::Result<&'a str> {
    if prefix.is_empty() {
        anyhow::bail!("give a session id (see `thor sessions`)");
    }
    if let Some(exact) = ids.iter().find(|i| *i == prefix) {
        return Ok(exact);
    }
    let hits: Vec<&String> = ids.iter().filter(|i| i.starts_with(prefix)).collect();
    match hits.as_slice() {
        [] => anyhow::bail!("no saved session matches `{prefix}` (see `thor sessions`)"),
        [one] => Ok(one),
        many => anyhow::bail!("`{prefix}` matches {} sessions; give more of the id", many.len()),
    }
}

fn ids_in(d: &std::path::Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(d) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_owned))
        .collect()
}

/// All saved sessions, newest first.
pub fn list() -> anyhow::Result<Vec<Saved>> {
    let d = dir()?;
    let mut v: Vec<Saved> = ids_in(&d)
        .into_iter()
        .filter_map(|id| serde_json::from_slice(&std::fs::read(d.join(format!("{id}.json"))).ok()?).ok())
        .collect();
    v.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        let m = |t: &str| Message { role: Role::User, content: vec![Block::Text { text: t.into() }] };
        assert_eq!(title_of(&[m("  fix\nthe   bug ")]), "fix the bug");
        assert_eq!(title_of(&[m(&"x".repeat(70))]).chars().count(), 61);
        assert_eq!(title_of(&[]), "");
    }

    #[test]
    fn picks_by_prefix() {
        let ids: Vec<String> = ["a3f00001", "a3f00002", "b0000000", "b0"].map(String::from).into();
        assert_eq!(pick("a3f00001", &ids).unwrap(), "a3f00001");
        assert!(pick("a3f", &ids).is_err());
        assert_eq!(pick("b0", &ids).unwrap(), "b0");
        assert_eq!(pick("b00", &ids).unwrap(), "b0000000");
        assert!(pick("c", &ids).is_err());
        assert!(pick("", &ids).is_err());
    }

    #[test]
    fn ids_are_hex() {
        let id = new_id();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
