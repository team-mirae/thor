//! Endpoint presets and edits to the config file, `thor.toml`.
//!
//! thor is single-user: `thor endpoint add` writes the endpoint into the one
//! config file that thor, thord and thor acp all read. Comments and layout
//! are kept.

use crate::config::{Config, Protocol};
use std::path::{Path, PathBuf};
use toml_edit::{value, Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table};

/// A provider people commonly add, with its usual URL and key variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub label: &'static str,
    /// Suggested endpoint name.
    pub name: &'static str,
    /// Empty for custom endpoints: the user types it.
    pub base_url: &'static str,
    pub protocol: Protocol,
    pub key_env: &'static str,
    /// Suggested model, used when the model list cannot be fetched.
    pub model: &'static str,
    pub key_required: bool,
}

pub const PRESETS: &[Preset] = &[
    Preset { label: "Anthropic", name: "anthropic", base_url: "https://api.anthropic.com", protocol: Protocol::Anthropic, key_env: "ANTHROPIC_API_KEY", model: "claude-sonnet-5-5", key_required: true },
    Preset { label: "OpenAI", name: "openai", base_url: "https://api.openai.com/v1", protocol: Protocol::Openai, key_env: "OPENAI_API_KEY", model: "gpt-5", key_required: true },
    Preset { label: "OpenRouter", name: "openrouter", base_url: "https://openrouter.ai/api/v1", protocol: Protocol::Openai, key_env: "OPENROUTER_API_KEY", model: "", key_required: true },
    Preset { label: "Google Gemini (OpenAI-compatible)", name: "gemini", base_url: "https://generativelanguage.googleapis.com/v1beta/openai", protocol: Protocol::Openai, key_env: "GEMINI_API_KEY", model: "", key_required: true },
    Preset { label: "Groq", name: "groq", base_url: "https://api.groq.com/openai/v1", protocol: Protocol::Openai, key_env: "GROQ_API_KEY", model: "", key_required: true },
    Preset { label: "Mistral", name: "mistral", base_url: "https://api.mistral.ai/v1", protocol: Protocol::Openai, key_env: "MISTRAL_API_KEY", model: "", key_required: true },
    Preset { label: "xAI", name: "xai", base_url: "https://api.x.ai/v1", protocol: Protocol::Openai, key_env: "XAI_API_KEY", model: "", key_required: true },
    Preset { label: "DeepSeek", name: "deepseek", base_url: "https://api.deepseek.com/v1", protocol: Protocol::Openai, key_env: "DEEPSEEK_API_KEY", model: "", key_required: true },
    Preset { label: "Ollama (local, no key)", name: "ollama", base_url: "http://127.0.0.1:11434/v1", protocol: Protocol::Openai, key_env: "OLLAMA_API_KEY", model: "", key_required: false },
    Preset { label: "Custom OpenAI-compatible", name: "", base_url: "", protocol: Protocol::Openai, key_env: "", model: "", key_required: true },
    Preset { label: "Custom Anthropic-compatible", name: "", base_url: "", protocol: Protocol::Anthropic, key_env: "", model: "", key_required: true },
];

/// What `add_endpoint` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEndpoint {
    pub name: String,
    pub base_url: String,
    pub protocol: Protocol,
    pub model: Option<String>,
    pub models: Vec<String>,
    /// Written only when it differs from the protocol's default.
    pub api_key_env: Option<String>,
    pub key_required: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error("{}: {err}", path.display())]
    Io { path: PathBuf, err: String },
    #[error("{}: not valid TOML: {err}", path.display())]
    Parse { path: PathBuf, err: String },
    #[error("{}: `endpoint` is not a list of tables", path.display())]
    Shape { path: PathBuf },
    #[error("an endpoint named `{0}` already exists")]
    Exists(String),
    #[error("no endpoint named `{0}`")]
    Missing(String),
    #[error("the result would not be a valid config: {0}")]
    Invalid(crate::config::ConfigError),
}

/// The file `thor setup` and `thor endpoints …` write when no other is
/// chosen: `$THOR_CONFIG`, else `~/.config/thor/thor.toml`.
pub fn user_config_path() -> Option<PathBuf> {
    crate::config::thor_config_env().or_else(|| crate::config::user_config_dir().map(|d| d.join(crate::config::FILE_NAME)))
}

fn read_doc(path: &Path) -> Result<DocumentMut, EditError> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(EditError::Io { path: path.into(), err: e.to_string() }),
    };
    text.parse::<DocumentMut>().map_err(|e| EditError::Parse { path: path.into(), err: e.to_string() })
}

/// Check the edited document still loads, then write it atomically.
fn write_doc(path: &Path, doc: &DocumentMut) -> Result<(), EditError> {
    let mut text = doc.to_string();
    if !path.exists() {
        text = format!("# thor config, shared by thor, thord and editors (ACP).\n\n{text}");
    }
    Config::from_toml(&text).map_err(EditError::Invalid)?;
    let io = |e: std::io::Error| EditError::Io { path: path.into(), err: e.to_string() };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(io)?;
    std::fs::rename(&tmp, path).map_err(io)
}

fn endpoints<'a>(doc: &'a mut DocumentMut, path: &Path) -> Result<&'a mut ArrayOfTables, EditError> {
    let item = doc.entry("endpoint").or_insert(Item::ArrayOfTables(ArrayOfTables::new()));
    item.as_array_of_tables_mut().ok_or_else(|| EditError::Shape { path: path.into() })
}

fn find(arr: &mut ArrayOfTables, name: &str) -> Option<usize> {
    arr.iter().position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
}

/// Append an endpoint. With `make_default`, also set `default_endpoint`.
pub fn add_endpoint(path: &Path, ep: &NewEndpoint, make_default: bool) -> Result<(), EditError> {
    let mut doc = read_doc(path)?;
    let arr = endpoints(&mut doc, path)?;
    if find(arr, &ep.name).is_some() {
        return Err(EditError::Exists(ep.name.clone()));
    }
    let mut t = Table::new();
    t["name"] = value(&ep.name);
    t["base_url"] = value(&ep.base_url);
    t["protocol"] = value(match ep.protocol {
        Protocol::Anthropic => "anthropic",
        Protocol::Openai => "openai",
    });
    if let Some(m) = &ep.model {
        t["model"] = value(m);
    }
    if !ep.models.is_empty() {
        t["models"] = value(ep.models.iter().collect::<Array>());
    }
    if let Some(env) = ep.api_key_env.as_deref().filter(|e| *e != ep.protocol.default_key_env() && !e.is_empty()) {
        t["api_key_env"] = value(env);
    }
    if !ep.key_required {
        t["key_required"] = value(false);
    }
    arr.push(t);
    if make_default {
        doc["default_endpoint"] = value(&ep.name);
    }
    write_doc(path, &doc)
}

/// Remove an endpoint, and `default_endpoint` if it named it.
pub fn remove_endpoint(path: &Path, name: &str) -> Result<(), EditError> {
    let mut doc = read_doc(path)?;
    let arr = endpoints(&mut doc, path)?;
    let i = find(arr, name).ok_or_else(|| EditError::Missing(name.into()))?;
    arr.remove(i);
    if doc.get("default_endpoint").and_then(|v| v.as_str()) == Some(name) {
        doc.remove("default_endpoint");
    }
    write_doc(path, &doc)
}

/// Set an endpoint's default model.
pub fn set_model(path: &Path, name: &str, model: &str) -> Result<(), EditError> {
    let mut doc = read_doc(path)?;
    let arr = endpoints(&mut doc, path)?;
    let i = find(arr, name).ok_or_else(|| EditError::Missing(name.into()))?;
    arr.get_mut(i).expect("found above")["model"] = value(model);
    write_doc(path, &doc)
}

/// Set an endpoint's default reasoning effort; None removes it (the model decides).
pub fn set_effort(path: &Path, name: &str, effort: Option<&str>) -> Result<(), EditError> {
    let mut doc = read_doc(path)?;
    let arr = endpoints(&mut doc, path)?;
    let i = find(arr, name).ok_or_else(|| EditError::Missing(name.into()))?;
    let t = arr.get_mut(i).expect("found above");
    match effort {
        Some(e) => t["effort"] = value(e),
        None => {
            t.remove("effort");
        }
    }
    write_doc(path, &doc)
}

/// Turn an endpoint's default fast mode on or off (off removes the key).
pub fn set_fast(path: &Path, name: &str, fast: bool) -> Result<(), EditError> {
    let mut doc = read_doc(path)?;
    let arr = endpoints(&mut doc, path)?;
    let i = find(arr, name).ok_or_else(|| EditError::Missing(name.into()))?;
    let t = arr.get_mut(i).expect("found above");
    if fast {
        t["fast"] = value(true);
    } else {
        t.remove("fast");
    }
    write_doc(path, &doc)
}

/// Set `default_endpoint`.
pub fn set_default(path: &Path, name: &str) -> Result<(), EditError> {
    let mut doc = read_doc(path)?;
    if find(endpoints(&mut doc, path)?, name).is_none() {
        return Err(EditError::Missing(name.into()));
    }
    doc["default_endpoint"] = value(name);
    write_doc(path, &doc)
}

/// Set one extra header on an endpoint (empty value removes it).
pub fn set_header(path: &Path, name: &str, header: &str, val: &str) -> Result<(), EditError> {
    let mut doc = read_doc(path)?;
    let arr = endpoints(&mut doc, path)?;
    let i = find(arr, name).ok_or_else(|| EditError::Missing(name.into()))?;
    let t = arr.get_mut(i).expect("found above");
    let headers = t.entry("headers").or_insert(value(InlineTable::new()));
    let Some(h) = headers.as_inline_table_mut() else {
        return Err(EditError::Shape { path: path.into() });
    };
    if val.is_empty() {
        h.remove(header);
    } else {
        h.insert(header, val.into());
    }
    write_doc(path, &doc)
}

/// A name not yet used in `cfg`, starting from `base`.
pub fn free_name(cfg: Option<&Config>, base: &str) -> String {
    let base = if base.is_empty() { "custom" } else { base };
    let taken = |n: &str| cfg.is_some_and(|c| c.endpoints.iter().any(|e| e.name == n));
    if !taken(base) {
        return base.into();
    }
    (2..).map(|i| format!("{base}-{i}")).find(|n| !taken(n)).expect("unbounded")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("thor-setup-{}-{:x}", std::process::id(), rand()));
        std::fs::create_dir_all(&d).unwrap();
        d.join("thor.toml")
    }

    fn rand() -> u64 {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u8(0);
        h.finish()
    }

    fn anthropic() -> NewEndpoint {
        NewEndpoint {
            name: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            protocol: Protocol::Anthropic,
            model: Some("claude-sonnet-5-5".into()),
            models: vec!["claude-opus-5-5".into()],
            api_key_env: Some("ANTHROPIC_API_KEY".into()),
            key_required: true,
        }
    }

    #[test]
    fn add_creates_file_and_keeps_comments() {
        let p = tmp();
        add_endpoint(&p, &anthropic(), true).unwrap();
        let (cfg, _) = Config::load(Some(&p)).unwrap();
        assert_eq!(cfg.default_endpoint.as_deref(), Some("anthropic"));
        let ep = &cfg.endpoints[0];
        assert_eq!(ep.model(), "claude-sonnet-5-5");
        assert_eq!(ep.models, ["claude-opus-5-5"]);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# thor config"), "{text}");
        assert!(!text.contains("api_key_env"), "default env is not written: {text}");

        let mut ol = anthropic();
        ol.name = "ollama".into();
        ol.base_url = "http://127.0.0.1:11434/v1".into();
        ol.protocol = Protocol::Openai;
        ol.key_required = false;
        ol.api_key_env = Some("OLLAMA_API_KEY".into());
        add_endpoint(&p, &ol, false).unwrap();
        assert!(matches!(add_endpoint(&p, &ol, false), Err(EditError::Exists(_))));
        let (cfg, _) = Config::load(Some(&p)).unwrap();
        assert_eq!(cfg.endpoints.len(), 2);
        assert!(!cfg.endpoints[1].key_required);
        assert_eq!(cfg.endpoints[1].key_env(), "OLLAMA_API_KEY");

        set_model(&p, "ollama", "qwen").unwrap();
        set_header(&p, "ollama", "X-Title", "thor").unwrap();
        // A comment of the user's survives the edits below.
        let commented = std::fs::read_to_string(&p).unwrap().replace(
            "name = \"anthropic\"",
            "# my main one\nname = \"anthropic\"",
        );
        std::fs::write(&p, commented).unwrap();
        set_effort(&p, "anthropic", Some("high")).unwrap();
        set_fast(&p, "anthropic", true).unwrap();
        let (cfg, _) = Config::load(Some(&p)).unwrap();
        assert_eq!(cfg.endpoints[0].effort.as_deref(), Some("high"));
        assert!(cfg.endpoints[0].fast);
        set_effort(&p, "anthropic", None).unwrap();
        set_fast(&p, "anthropic", false).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("# my main one") && !text.contains("effort") && !text.contains("fast"),
            "{text}"
        );
        assert!(matches!(
            set_effort(&p, "nope", None),
            Err(EditError::Missing(_))
        ));
        set_default(&p, "ollama").unwrap();
        let (cfg, _) = Config::load(Some(&p)).unwrap();
        assert_eq!(cfg.endpoints[1].model(), "qwen");
        assert_eq!(cfg.endpoints[1].headers["X-Title"], "thor");
        assert_eq!(cfg.default_endpoint.as_deref(), Some("ollama"));

        remove_endpoint(&p, "ollama").unwrap();
        let (cfg, _) = Config::load(Some(&p)).unwrap();
        assert_eq!(cfg.endpoints.len(), 1);
        assert_eq!(cfg.default_endpoint, None);
        assert!(matches!(remove_endpoint(&p, "ollama"), Err(EditError::Missing(_))));
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn refuses_invalid_result() {
        let p = tmp();
        let mut bad = anthropic();
        bad.base_url = "ftp://x".into();
        assert!(matches!(add_endpoint(&p, &bad, false), Err(EditError::Invalid(_))));
        assert!(!p.exists());
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn free_names() {
        let cfg = Config::from_toml("[[endpoint]]\nname = \"openai\"\nbase_url = \"https://x\"\nprotocol = \"openai\"\n").unwrap();
        assert_eq!(free_name(Some(&cfg), "openai"), "openai-2");
        assert_eq!(free_name(Some(&cfg), "groq"), "groq");
        assert_eq!(free_name(None, ""), "custom");
    }

    #[test]
    fn presets_are_valid() {
        for p in PRESETS {
            assert!(p.base_url.is_empty() || p.base_url.starts_with("https://") || p.base_url.starts_with("http://127."), "{p:?}");
        }
    }
}
