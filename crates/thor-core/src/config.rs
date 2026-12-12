//! The config file, `thor.toml`, shared by `thor`, `thord` and `thor acp`.
//!
//! Base URLs live in the config only. Sessions pick an endpoint by name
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
    /// Model used when the config does not set one.
    pub fn default_model(self) -> &'static str {
        match self {
            Protocol::Anthropic => "claude-sonnet-5-5",
            Protocol::Openai => "gpt-5",
        }
    }

    /// Environment variable read for the API key when the config does not name one.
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
    /// Other models users may switch to with `/model`. `model` stays the default.
    #[serde(default)]
    pub models: Vec<String>,
    /// Extra HTTP headers sent on every call. `${VAR}` in a value is read
    /// from the environment.
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// False for endpoints that take no key, such as a local Ollama.
    #[serde(default = "yes")]
    pub key_required: bool,
    /// Context window in tokens. Automatic compaction starts when a model
    /// call's input passes 80% of it. Defaults to 128000.
    #[serde(default)]
    pub context_window: Option<u64>,
    /// Reasoning effort sent with every call, e.g. `high`. Unset leaves it
    /// to the model. Only sent where [`Endpoint::effort_levels`] is not empty.
    #[serde(default)]
    pub effort: Option<String>,
    /// Ask for fast output (Anthropic `speed: "fast"`, OpenAI
    /// `service_tier: "fast"`). Only sent where [`Endpoint::fast_supported`].
    #[serde(default)]
    pub fast: bool,
    /// Whether the model takes images (a tool's screenshot, a picture from
    /// an MCP server). Default: yes for Anthropic, OpenAI and OpenRouter,
    /// no for other OpenAI-compatible servers. Images a model cannot take
    /// are described in text instead.
    #[serde(default)]
    pub images: Option<bool>,
}

/// Anthropic models that offer fast mode.
const ANTHROPIC_FAST: &[&str] = &["claude-opus-5-5", "claude-fable-5-2", "claude-mythos-5-2"];

fn yes() -> bool {
    true
}

impl Endpoint {
    /// An endpoint with defaults for everything but its name, URL and protocol.
    pub fn new(name: impl Into<String>, base_url: impl Into<String>, protocol: Protocol) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into(),
            protocol,
            model: None,
            api_key_env: None,
            models: Vec::new(),
            headers: Default::default(),
            key_required: true,
            context_window: None,
            effort: None,
            fast: false,
            images: None,
        }
    }

    /// Host of the base URL, lower case, e.g. `api.openai.com`.
    fn host(&self) -> String {
        let rest = self.base_url.split_once("://").map(|(_, r)| r).unwrap_or(&self.base_url);
        rest.split(['/', ':']).next().unwrap_or("").to_ascii_lowercase()
    }

    /// Effort levels this endpoint accepts, lowest first. Empty when it has no
    /// effort setting (OpenAI-compatible servers other than OpenAI and OpenRouter).
    pub fn effort_levels(&self) -> &'static [&'static str] {
        match self.protocol {
            Protocol::Anthropic => &["low", "medium", "high", "xhigh", "max"],
            Protocol::Openai if matches!(self.host().as_str(), "api.openai.com" | "openrouter.ai") => {
                &["none", "minimal", "low", "medium", "high", "xhigh"]
            }
            Protocol::Openai => &[],
        }
    }

    /// The effort actually sent: the configured one, if the endpoint has the setting.
    pub fn effort_sent(&self) -> Option<&str> {
        self.effort.as_deref().filter(|e| self.effort_levels().contains(e))
    }

    /// Whether this endpoint and model offer fast mode.
    pub fn fast_supported(&self) -> bool {
        match self.protocol {
            Protocol::Anthropic => ANTHROPIC_FAST.iter().any(|m| self.model().starts_with(m)),
            Protocol::Openai => self.host() == "api.openai.com",
        }
    }

    /// Whether images are sent to this endpoint's model.
    pub fn takes_images(&self) -> bool {
        self.images.unwrap_or(match self.protocol {
            Protocol::Anthropic => true,
            Protocol::Openai => matches!(self.host().as_str(), "api.openai.com" | "openrouter.ai"),
        })
    }

    /// Whether fast mode is requested and sent.
    pub fn fast_sent(&self) -> bool {
        self.fast && self.fast_supported()
    }

    /// The default model first, then the other listed models, without repeats.
    pub fn model_choices(&self) -> Vec<String> {
        let mut v = vec![self.model().to_owned()];
        for m in &self.models {
            if !v.contains(m) {
                v.push(m.clone());
            }
        }
        v
    }

    /// Header values with `${VAR}` expanded from the environment (unset is empty).
    pub fn resolved_headers(&self) -> Vec<(String, String)> {
        self.headers.iter().map(|(k, v)| (k.clone(), expand_env(v, |n| std::env::var(n).ok()))).collect()
    }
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

    /// The API key: the endpoint's environment variable, else the key saved
    /// with `thor auth`.
    pub fn api_key(&self) -> Option<String> {
        crate::auth::resolve(std::env::var(self.key_env()).ok(), crate::auth::get(&self.name))
    }

    /// Where [`Endpoint::api_key`] would find the key.
    pub fn key_source(&self) -> crate::auth::KeySource {
        use crate::auth::KeySource;
        if std::env::var(self.key_env()).is_ok_and(|k| !k.trim().is_empty()) {
            KeySource::Env(self.key_env().to_owned())
        } else if crate::auth::get(&self.name).is_some_and(|k| !k.trim().is_empty()) {
            KeySource::Saved
        } else {
            KeySource::None
        }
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
    /// MCP servers for every session, as `[mcp_servers.<name>]` tables with
    /// the `.mcp.json` keys (`command`, `args`, `env`, or `type = "http"`,
    /// `url`, `headers`). See [`crate::mcp`].
    #[serde(default)]
    pub mcp_servers: std::collections::BTreeMap<String, crate::mcp::ServerConfig>,
    /// What courier may do: `[courier.service.<name>]` routes, `hosts` for
    /// ad-hoc requests and `[[courier.listen]]` ports. See
    /// [`crate::tool::courier`].
    #[serde(default)]
    pub courier: crate::tool::courier::Manifest,
    /// How old history is condensed when the context fills up:
    /// `summary` (default), `truncate` or `off`.
    #[serde(default)]
    pub compaction: crate::compact::Compaction,
    /// Colours of the full-screen `thor` UI: `dark` (default) paints the
    /// terminal's background and text in the thor palette; `terminal` keeps
    /// the terminal's own theme.
    #[serde(default)]
    pub theme: Theme,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Dark,
    Terminal,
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
        self.courier.check().map_err(|e| ConfigError::Parse(format!("[courier] {e}")))?;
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

    /// Endpoint names, in config order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.endpoints.iter().map(|e| e.name.as_str())
    }

    /// Paths searched for the config, in order: `$THOR_CONFIG`,
    /// `~/.config/thor/thor.toml`, then the old system-wide
    /// `/etc/thor/thord.toml` (read, never written).
    pub fn search_paths() -> Vec<std::path::PathBuf> {
        search_paths_for(thor_config_env(), crate::home_dir().as_deref())
    }

    /// Load from an explicit path, or the first search path that exists.
    /// Without either, a `~/.config/thor/thord.toml` from older versions is
    /// first renamed to `thor.toml`.
    pub fn load(explicit: Option<&std::path::Path>) -> Result<(Self, std::path::PathBuf), LoadError> {
        if explicit.is_none()
            && thor_config_env().is_none()
            && let Some(dir) = user_config_dir()
        {
            match rename_legacy(&dir) {
                Ok(Some(new)) => eprintln!(
                    "thor: renamed {} to {} (one config for thor, thord and thor acp)",
                    dir.join(LEGACY_FILE_NAME).display(),
                    new.display()
                ),
                Ok(None) => {}
                Err(e) => eprintln!("thor: could not rename {}: {e}", dir.join(LEGACY_FILE_NAME).display()),
            }
        }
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

/// The config file's name.
pub const FILE_NAME: &str = "thor.toml";
/// Its name before thor, thord and thor acp shared one file.
pub const LEGACY_FILE_NAME: &str = "thord.toml";
/// Old system-wide location, still read as a last resort but never written.
pub const SYSTEM_PATH: &str = "/etc/thor/thord.toml";

/// `$THOR_CONFIG`, if set and not empty.
pub fn thor_config_env() -> Option<std::path::PathBuf> {
    std::env::var_os("THOR_CONFIG").filter(|v| !v.is_empty()).map(Into::into)
}

/// `~/.config/thor`.
pub fn user_config_dir() -> Option<std::path::PathBuf> {
    crate::home_dir().map(|h| h.join(".config/thor"))
}

/// [`Config::search_paths`] for a given `$THOR_CONFIG` and home directory.
pub fn search_paths_for(env: Option<std::path::PathBuf>, home: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    v.extend(env);
    if let Some(h) = home {
        v.push(h.join(".config/thor").join(FILE_NAME));
    }
    v.push(SYSTEM_PATH.into());
    v
}

/// In `dir`, rename `thord.toml` to `thor.toml` when only the old file
/// exists. Returns the new path if it renamed.
pub fn rename_legacy(dir: &std::path::Path) -> std::io::Result<Option<std::path::PathBuf>> {
    let old = dir.join(LEGACY_FILE_NAME);
    let new = dir.join(FILE_NAME);
    if new.exists() || !old.is_file() {
        return Ok(None);
    }
    std::fs::rename(&old, &new)?;
    Ok(Some(new))
}

/// Replace `${VAR}` with `get(VAR)`, or nothing when unset.
pub fn expand_env(s: &str, get: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        match rest[i + 2..].find('}') {
            Some(j) => {
                out.push_str(&get(&rest[i + 2..i + 2 + j]).unwrap_or_default());
                rest = &rest[i + 3 + j..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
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

/// A model on some endpoint that matches the id typed after `/models`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelHit {
    pub endpoint: String,
    pub model: String,
    /// The model is that endpoint's default.
    pub is_default: bool,
}

/// What `/models ID` does with the hits.
#[derive(Debug, PartialEq, Eq)]
pub enum ModelChoice {
    /// One clear answer: use it, switching endpoint if it is elsewhere.
    Use(ModelHit),
    /// Several candidates: the user picks.
    Ask(Vec<ModelHit>),
    /// No endpoint offers it.
    Unknown,
}

/// An id reduced for loose comparison: `opus-5.5` and `claude-opus-5-5` meet
/// on `opus-5-5`.
fn loose(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect()
}

/// Models matching `want` among what each endpoint offers. An exact id on any
/// endpoint rules out partial matches; otherwise ids containing `want`
/// (ignoring case and punctuation) count.
pub fn match_models(offers: &[(&Endpoint, Vec<String>)], want: &str) -> Vec<ModelHit> {
    let hit = |ep: &Endpoint, m: &str| ModelHit {
        endpoint: ep.name.clone(),
        model: m.to_owned(),
        is_default: m == ep.model(),
    };
    let exact: Vec<ModelHit> =
        offers.iter().filter(|(_, ids)| ids.iter().any(|m| m == want)).map(|(ep, _)| hit(ep, want)).collect();
    if !exact.is_empty() {
        return exact;
    }
    let needle = loose(want);
    let mut hits = Vec::new();
    for (ep, ids) in offers {
        let mut found: Vec<&String> = ids.iter().filter(|m| loose(m).contains(&needle)).collect();
        // An alias and its dated snapshots are one model: keep the alias.
        if let Some(short) = found.iter().copied().min_by_key(|m| m.len())
            && found.iter().all(|m| m.starts_with(short.as_str()))
        {
            found = vec![short];
        }
        hits.extend(found.into_iter().map(|m| hit(ep, m)));
    }
    hits
}

/// Decide between hits. The current endpoint wins, since nothing has to
/// switch. Among other endpoints a single hit is used; with several, the one
/// that is its endpoint's default model is used, and failing that the user
/// is asked.
pub fn choose_model(hits: Vec<ModelHit>, current: &str) -> ModelChoice {
    let (mut here, mut others): (Vec<_>, Vec<_>) = hits.into_iter().partition(|h| h.endpoint == current);
    match (here.len(), others.len()) {
        (1, _) => return ModelChoice::Use(here.remove(0)),
        (0, 0) => return ModelChoice::Unknown,
        (0, 1) => return ModelChoice::Use(others.remove(0)),
        (0, _) => {}
        _ => return ModelChoice::Ask(here),
    }
    let mut defaults = others.iter().filter(|h| h.is_default);
    if let (Some(d), None) = (defaults.next(), defaults.next()) {
        return ModelChoice::Use(d.clone());
    }
    ModelChoice::Ask(others)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_thor_toml_then_the_old_system_file() {
        let home = std::path::Path::new("/home/me");
        assert_eq!(
            search_paths_for(Some("/x/c.toml".into()), Some(home)),
            vec![std::path::PathBuf::from("/x/c.toml"), home.join(".config/thor/thor.toml"), SYSTEM_PATH.into()]
        );
        assert_eq!(search_paths_for(None, None), vec![std::path::PathBuf::from(SYSTEM_PATH)]);
    }

    #[test]
    fn renames_the_legacy_file_once() {
        let dir = std::env::temp_dir().join(format!("thor-cfg-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Nothing to do without the old file.
        assert_eq!(rename_legacy(&dir).unwrap(), None);
        std::fs::write(dir.join("thord.toml"), "# old\n").unwrap();
        assert_eq!(rename_legacy(&dir).unwrap(), Some(dir.join("thor.toml")));
        assert!(!dir.join("thord.toml").exists());
        assert_eq!(std::fs::read_to_string(dir.join("thor.toml")).unwrap(), "# old\n");
        // With both present, the new one wins and the old one is left alone.
        std::fs::write(dir.join("thord.toml"), "# stray\n").unwrap();
        assert_eq!(rename_legacy(&dir).unwrap(), None);
        assert_eq!(std::fs::read_to_string(dir.join("thor.toml")).unwrap(), "# old\n");
        assert!(dir.join("thord.toml").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expands_env_in_headers() {
        let get = |n: &str| (n == "A").then(|| "1".to_owned());
        assert_eq!(expand_env("x ${A} y ${B} z", get), "x 1 y  z");
        assert_eq!(expand_env("plain", get), "plain");
        assert_eq!(expand_env("bad ${A", get), "bad ${A");
    }

    #[test]
    fn reads_models_headers_and_key_required() {
        let c = Config::from_toml(
            "[[endpoint]]\nname = \"o\"\nbase_url = \"http://127.0.0.1:11434/v1\"\nprotocol = \"openai\"\nmodel = \"a\"\nmodels = [\"b\", \"a\"]\nkey_required = false\nheaders = { X-Title = \"thor\" }\n",
        )
        .unwrap();
        let ep = &c.endpoints[0];
        assert_eq!(ep.model_choices(), ["a", "b"]);
        assert!(!ep.key_required);
        assert_eq!(ep.resolved_headers(), [("X-Title".to_owned(), "thor".to_owned())]);
    }

    #[test]
    fn finds_a_model_across_endpoints() {
        let mk = |name: &str, model: &str| {
            let mut e = Endpoint::new(name, "http://h", Protocol::Openai);
            e.model = Some(model.into());
            e
        };
        let (zima, ant, px) = (mk("zima", "qwen2.5:1.5b"), mk("anthropic", "claude-opus-5-5"), mk("pxpipe", "claude-sonnet-5-5"));
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let hit = |e: &str, m: &str, d: bool| ModelHit { endpoint: e.into(), model: m.into(), is_default: d };
        let two = [(&zima, ids(&["qwen2.5:1.5b"])), (&ant, ids(&["claude-opus-5-5", "claude-opus-5-5-20261101", "claude-sonnet-5-5"]))];

        // A short name finds the model on the other endpoint, alias over snapshot.
        let hits = match_models(&two, "opus-5.5");
        assert_eq!(hits, [hit("anthropic", "claude-opus-5-5", true)]);
        assert_eq!(choose_model(hits, "zima"), ModelChoice::Use(hit("anthropic", "claude-opus-5-5", true)));
        // The current endpoint wins without asking.
        let three = [two[0].clone(), two[1].clone(), (&px, ids(&["claude-sonnet-5-5", "claude-opus-5-5"]))];
        assert_eq!(
            choose_model(match_models(&three, "claude-opus-5-5"), "pxpipe"),
            ModelChoice::Use(hit("pxpipe", "claude-opus-5-5", false))
        );
        // Two other endpoints offer it: the one whose default it is gets used.
        assert_eq!(
            choose_model(match_models(&three, "opus-5.5"), "zima"),
            ModelChoice::Use(hit("anthropic", "claude-opus-5-5", true))
        );
        // Neither has it as the default: ask.
        let haiku = [two[0].clone(), (&ant, ids(&["claude-haiku-5-5"])), (&px, ids(&["claude-haiku-5-5"]))];
        assert_eq!(
            choose_model(match_models(&haiku, "haiku"), "zima"),
            ModelChoice::Ask(vec![hit("anthropic", "claude-haiku-5-5", false), hit("pxpipe", "claude-haiku-5-5", false)])
        );
        // Several on the current endpoint: ask among those only.
        assert_eq!(
            choose_model(match_models(&three, "claude"), "anthropic"),
            ModelChoice::Ask(vec![hit("anthropic", "claude-opus-5-5", true), hit("anthropic", "claude-opus-5-5-20261101", false), hit("anthropic", "claude-sonnet-5-5", false)])
        );
        assert_eq!(choose_model(match_models(&three, "gpt-9"), "zima"), ModelChoice::Unknown);
    }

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
    fn courier_table() {
        let c = Config::from_toml(&format!(
            "{SAMPLE}\n[courier]\nhosts = [\"staging.example.com\"]\n[courier.service.gh]\nbase = \"https://api.github.com\"\n\
             [[courier.service.gh.route]]\nid = \"user\"\npath = \"/user\"\n[[courier.listen]]\nport = 8787\n"
        ))
        .unwrap();
        assert_eq!(c.courier.hosts, ["staging.example.com"]);
        assert_eq!(c.courier.services["gh"].routes[0].id, "user");
        assert_eq!(c.courier.listen[0].port, 8787);
        assert!(Config::from_toml(SAMPLE).unwrap().courier.is_empty());
        let bad = Config::from_toml(&format!("{SAMPLE}\n[courier.service.x]\nbase = \"ftp://x\"\n")).unwrap_err();
        assert!(bad.to_string().contains("[courier] service `x`"), "{bad}");
    }

    #[test]
    fn mcp_servers_table() {
        let c = Config::from_toml(&format!(
            "{SAMPLE}\n[mcp_servers.gh]\ncommand = \"npx\"\nargs = [\"-y\", \"gh\"]\nenv = {{ T = \"${{GH}}\" }}\n\
             [mcp_servers.web]\ntype = \"http\"\nurl = \"https://x.test/mcp\"\n"
        ))
        .unwrap();
        assert_eq!(c.mcp_servers["gh"].args, ["-y", "gh"]);
        assert_eq!(c.mcp_servers["gh"].env["T"], "${GH}");
        assert_eq!(c.mcp_servers["web"].kind.as_deref(), Some("http"));
        assert!(Config::from_toml(SAMPLE).unwrap().mcp_servers.is_empty());
        assert!(matches!(Config::from_toml(&format!("mcp_server = 1\n{SAMPLE}")), Err(ConfigError::Parse(_))));
    }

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
