//! Operator configuration.
//!
//! Base URLs are set by the operator only. Users pick an endpoint by name
//! (e.g. `Provider`, `pxpipe`, `proxy-test`); they never supply a URL.

use serde::Deserialize;
use std::collections::HashSet;

/// Wire protocol an endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Anthropic,
    Openai,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    /// Name users pick, e.g. `Provider`.
    pub name: String,
    pub base_url: String,
    pub protocol: Protocol,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Endpoint used when the user does not pick one. Defaults to the first.
    #[serde(default)]
    pub default_endpoint: Option<String>,
    #[serde(rename = "endpoint", default)]
    pub endpoints: Vec<Endpoint>,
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
}
