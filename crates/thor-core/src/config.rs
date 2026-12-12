//! Operator configuration.
//!
//! Base URLs are set by the operator only. Users pick an endpoint by name
//! (e.g. `Provider`, `pxpipe`, `proxy-test`); they never supply a URL.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Wire protocol an endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Anthropic,
    Openai,
}

impl Protocol {
    /// Model used when the operator does not set one.
    pub fn default_model(self) -> &'static str {
        match self {
            Protocol::Anthropic => "claude-sonnet-5-5",
            Protocol::Openai => "gpt-5",
        }
    }

    /// Environment variable read for the API key when the operator does not name one.
    pub fn default_key_env(self) -> &'static str {
        match self {
            Protocol::Anthropic => "ANTHROPIC_API_KEY",
            Protocol::Openai => "OPENAI_API_KEY",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    /// Name users pick, e.g. `Provider`.
    pub name: String,
    pub base_url: String,
    pub protocol: Protocol,
    /// Model id sent to the endpoint. Defaults per protocol.
    #[serde(default)]
    pub model: Option<String>,
    /// Environment variable holding the API key. Defaults per protocol.
    /// The key itself never goes in the config file.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Context window in tokens. Automatic compaction starts when a model
    /// call's input passes 80% of it. Defaults to 128000.
    #[serde(default)]
    pub context_window: Option<u64>,
}

impl Endpoint {
    pub fn model(&self) -> &str {
        self.model.as_deref().unwrap_or(self.protocol.default_model())
    }

    pub fn key_env(&self) -> &str {
        self.api_key_env.as_deref().unwrap_or(self.protocol.default_key_env())
    }

    /// Context window in tokens: the configured value or 128000.
    pub fn context_window(&self) -> u64 {
        self.context_window.unwrap_or(crate::compact::DEFAULT_CONTEXT_WINDOW)
    }

    /// The API key from the environment, if set.
    pub fn api_key(&self) -> Option<String> {
        std::env::var(self.key_env()).ok().filter(|k| !k.is_empty())
    }
}

/// Where `thord` listens.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// Loopback address for the HTTP API and web UI.
    #[serde(default = "DaemonConfig::default_web")]
    pub web: String,
    /// Unix socket path. Defaults to `$XDG_RUNTIME_DIR/thord.sock`, else `/tmp/thord-$USER.sock`.
    #[serde(default)]
    pub socket: Option<String>,
    /// Directory holding the built web UI (`web/dist`).
    #[serde(default)]
    pub web_root: Option<String>,
}

impl DaemonConfig {
    fn default_web() -> String {
        "127.0.0.1:7420".into()
    }

    pub fn socket_path(&self) -> std::path::PathBuf {
        if let Some(s) = &self.socket {
            return s.into();
        }
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            return std::path::Path::new(&dir).join("thord.sock");
        }
        let user = std::env::var("USER").unwrap_or_else(|_| "thor".into());
        std::env::temp_dir().join(format!("thord-{user}.sock"))
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self { web: Self::default_web(), socket: None, web_root: None }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Endpoint used when the user does not pick one. Defaults to the first.
    #[serde(default)]
    pub default_endpoint: Option<String>,
    #[serde(rename = "endpoint", default)]
    pub endpoints: Vec<Endpoint>,
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// OS sandbox for the `bash` tool and write checks for `write` and `edit`.
    #[serde(default)]
    pub sandbox: crate::sandbox::SandboxConfig,
    /// How old history is condensed when the context fills up:
    /// `summary` (default), `truncate` or `off`.
    #[serde(default)]
    pub compaction: crate::compact::Compaction,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("invalid TOML: {0}")]
    Parse(String),
    #[error("no endpoints configured")]
    NoEndpoints,
    #[error("endpoint name must not be empty")]
    EmptyName,
    #[error("duplicate endpoint name `{0}`")]
    DuplicateName(String),
    #[error("endpoint `{0}`: base_url must start with http:// or https://")]
    BadScheme(String),
    #[error("unknown endpoint `{0}`")]
    UnknownEndpoint(String),
    #[error("endpoint `{0}`: context_window must be at least 1024")]
    BadContextWindow(String),
}

impl Config {
    pub fn from_toml(s: &str) -> Result<Self, ConfigError> {
        let cfg: Config = toml::from_str(s).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.endpoints.is_empty() {
            return Err(ConfigError::NoEndpoints);
        }
        let mut seen = HashSet::new();
        for ep in &self.endpoints {
            if ep.name.trim().is_empty() {
                return Err(ConfigError::EmptyName);
            }
            if !seen.insert(ep.name.as_str()) {
                return Err(ConfigError::DuplicateName(ep.name.clone()));
            }
            if !(ep.base_url.starts_with("https://") || ep.base_url.starts_with("http://")) {
                return Err(ConfigError::BadScheme(ep.name.clone()));
            }
            if ep.context_window.is_some_and(|w| w < 1024) {
                return Err(ConfigError::BadContextWindow(ep.name.clone()));
            }
        }
        if let Some(d) = &self.default_endpoint {
            self.endpoint(d)?;
        }
        Ok(())
    }

    /// Look up an endpoint by the name a user picked.
    pub fn endpoint(&self, name: &str) -> Result<&Endpoint, ConfigError> {
        self.endpoints
            .iter()
            .find(|e| e.name == name)
            .ok_or_else(|| ConfigError::UnknownEndpoint(name.to_owned()))
    }

    /// Resolve the user's choice, falling back to the default.
    pub fn pick(&self, choice: Option<&str>) -> Result<&Endpoint, ConfigError> {
        match choice.or(self.default_endpoint.as_deref()) {
            Some(n) => self.endpoint(n),
            None => Ok(&self.endpoints[0]),
        }
    }

    /// Names users may choose from, in operator order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.endpoints.iter().map(|e| e.name.as_str())
    }

    /// Paths searched for the operator config, in order: `$THOR_CONFIG`,
    /// `/etc/thor/thord.toml`, `~/.config/thor/thord.toml`.
    pub fn search_paths() -> Vec<std::path::PathBuf> {
        let mut v = Vec::new();
        if let Ok(p) = std::env::var("THOR_CONFIG") {
            v.push(p.into());
        }
        v.push("/etc/thor/thord.toml".into());
        if let Some(h) = crate::home_dir() {
            v.push(h.join(".config/thor/thord.toml"));
        }
        v
    }

    /// Load from an explicit path, or the first search path that exists.
    pub fn load(explicit: Option<&std::path::Path>) -> Result<(Self, std::path::PathBuf), LoadError> {
        let path = match explicit {
            Some(p) => p.to_path_buf(),
            None => Self::search_paths()
                .into_iter()
                .find(|p| p.exists())
                .ok_or(LoadError::NotFound(Self::search_paths()))?,
        };
        let text = std::fs::read_to_string(&path)
            .map_err(|e| LoadError::Read { path: path.clone(), err: e.to_string() })?;
        let cfg = Self::from_toml(&text).map_err(|e| LoadError::Invalid { path: path.clone(), err: e })?;
        Ok((cfg, path))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("no config found; looked in {}", .0.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", "))]
    NotFound(Vec<std::path::PathBuf>),
    #[error("{}: {err}", path.display())]
    Read { path: std::path::PathBuf, err: String },
    #[error("{}: {err}", path.display())]
    Invalid { path: std::path::PathBuf, err: ConfigError },
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
default_endpoint = "Provider"

[[endpoint]]
name = "Provider"
base_url = "https://api.anthropic.com"
protocol = "anthropic"

[[endpoint]]
name = "pxpipe"
base_url = "http://127.0.0.1:8787"
protocol = "anthropic"

[[endpoint]]
name = "proxy-test"
base_url = "https://proxy-test.example.com/v1"
protocol = "openai"
"#;

    #[test]
    fn parses_and_picks() {
        let c = Config::from_toml(SAMPLE).unwrap();
        assert_eq!(c.names().collect::<Vec<_>>(), ["Provider", "pxpipe", "proxy-test"]);
        assert_eq!(c.pick(None).unwrap().name, "Provider");
        assert_eq!(c.pick(Some("proxy-test")).unwrap().protocol, Protocol::Openai);
    }

    #[test]
    fn unknown_choice_rejected() {
        let c = Config::from_toml(SAMPLE).unwrap();
        assert_eq!(c.pick(Some("evil")).unwrap_err(), ConfigError::UnknownEndpoint("evil".into()));
    }

    #[test]
    fn duplicates_rejected() {
        let s = format!("{SAMPLE}\n[[endpoint]]\nname = \"pxpipe\"\nbase_url = \"http://x\"\nprotocol = \"openai\"\n");
        assert_eq!(Config::from_toml(&s).unwrap_err(), ConfigError::DuplicateName("pxpipe".into()));
    }

    #[test]
    fn bad_scheme_and_empty_rejected() {
        let s = "[[endpoint]]\nname = \"a\"\nbase_url = \"file:///etc\"\nprotocol = \"openai\"\n";
        assert_eq!(Config::from_toml(s).unwrap_err(), ConfigError::BadScheme("a".into()));
        assert_eq!(Config::from_toml("").unwrap_err(), ConfigError::NoEndpoints);
    }

    #[test]
    fn bad_default_rejected() {
        let s = SAMPLE.replace("default_endpoint = \"Provider\"", "default_endpoint = \"nope\"");
        assert_eq!(Config::from_toml(&s).unwrap_err(), ConfigError::UnknownEndpoint("nope".into()));
    }

    #[test]
    fn compaction_and_context_window() {
        let c = Config::from_toml(SAMPLE).unwrap();
        assert_eq!(c.compaction, crate::compact::Compaction::Summary);
        assert_eq!(c.endpoints[0].context_window(), 128_000);
        let s = format!("compaction = \"truncate\"\n{}", SAMPLE.replace("protocol = \"openai\"", "protocol = \"openai\"\ncontext_window = 32000"));
        let c = Config::from_toml(&s).unwrap();
        assert_eq!(c.compaction, crate::compact::Compaction::Truncate);
        assert_eq!(c.endpoint("proxy-test").unwrap().context_window(), 32_000);
        let off = format!("compaction = \"off\"\n{SAMPLE}");
        assert_eq!(Config::from_toml(&off).unwrap().compaction, crate::compact::Compaction::Off);
        assert!(matches!(Config::from_toml(&format!("compaction = \"magic\"\n{SAMPLE}")), Err(ConfigError::Parse(_))));
        let tiny = SAMPLE.replace("protocol = \"openai\"", "protocol = \"openai\"\ncontext_window = 10");
        assert_eq!(Config::from_toml(&tiny).unwrap_err(), ConfigError::BadContextWindow("proxy-test".into()));
    }
}
