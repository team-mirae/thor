//! What courier may do, declared up front in `[courier]` of `thor.toml`,
//! in `~/.config/thor/courier.toml`, or in a skill's own `courier.toml`:
//!
//! ```toml
//! hosts = ["staging.example.com"]        # where courier.request may go
//!
//! [service.github]
//! base = "https://api.github.com"
//! auth = { header = "Authorization", value = "Bearer ${key:github}" }
//!
//! [[service.github.route]]
//! id = "issues.create"
//! method = "POST"
//! path = "/repos/{owner}/{repo}/issues"
//! description = "Open an issue."
//! body_schema = { type = "object", properties = { title = { type = "string" } }, required = ["title"] }
//!
//! [[listen]]
//! port = 8787
//! paths = ["/hooks/github"]
//! verify = { hmac_sha256_header = "X-Hub-Signature-256", secret = "${key:github-webhook}" }
//! ```
//!
//! `${key:NAME}` is a key saved with `thor auth set NAME` (or the
//! environment variable `NAME`); the model never sees it.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Hosts `courier.request` may reach: `api.example.com`, or
    /// `*.example.com` for every subdomain. Without any, that tool is not
    /// offered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    #[serde(default, rename = "service", skip_serializing_if = "BTreeMap::is_empty")]
    pub services: BTreeMap<String, Service>,
    /// Ports thor may listen on for webhooks and callbacks.
    #[serde(default, rename = "listen", skip_serializing_if = "Vec::is_empty")]
    pub listen: Vec<Listen>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    /// `https://api.github.com`; route paths are appended to it.
    pub base: String,
    /// A header put on every request, e.g. the API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
    /// More headers for every request. Values may use `${key:NAME}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, rename = "route", skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub header: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// `issues.create`: the tool is `courier.<service>.<id>`.
    pub id: String,
    #[serde(default = "get")]
    pub method: String,
    /// `/repos/{owner}/{repo}/issues`; each `{name}` is an argument.
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// JSON Schema of the query parameters (an object).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_schema: Option<Value>,
    /// JSON Schema of the JSON body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_schema: Option<Value>,
}

fn get() -> String {
    "GET".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listen {
    pub port: u16,
    /// Loopback unless said otherwise; anything wider is asked about.
    #[serde(default = "loopback")]
    pub bind: String,
    /// Paths accepted (exact, or a prefix ending in `*`). Empty: every path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verify>,
    /// Largest body accepted: `1MB`, `64KB`, or bytes.
    #[serde(default = "one_mb")]
    pub max_body: String,
}

fn loopback() -> String {
    "127.0.0.1".into()
}

fn one_mb() -> String {
    "1MB".into()
}

/// How a request proves where it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verify {
    /// The header holding the hex HMAC-SHA256 of the body, with or without
    /// a `sha256=` prefix (GitHub's `X-Hub-Signature-256`).
    pub hmac_sha256_header: String,
    /// The shared secret; usually `${key:NAME}`.
    pub secret: String,
}

impl Listen {
    pub fn is_loopback(&self) -> bool {
        self.bind == "localhost" || self.bind.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub fn max_bytes(&self) -> usize {
        size(&self.max_body).unwrap_or(1 << 20)
    }

    pub fn accepts(&self, path: &str) -> bool {
        let path = path.split('?').next().unwrap_or(path);
        self.paths.is_empty()
            || self.paths.iter().any(|p| match p.strip_suffix('*') {
                Some(prefix) => path.starts_with(prefix),
                None => p == path,
            })
    }
}

/// `1MB`, `64KB`, `512` as bytes.
pub fn size(s: &str) -> Option<usize> {
    let s = s.trim().to_ascii_uppercase();
    let (n, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => (&s[..i], s[i..].trim()),
        None => (s.as_str(), ""),
    };
    let n: usize = n.parse().ok()?;
    let mul = match unit {
        "" | "B" => 1,
        "K" | "KB" => 1 << 10,
        "M" | "MB" => 1 << 20,
        _ => return None,
    };
    n.checked_mul(mul)
}

/// Whether `host` is one a list of patterns allows.
pub fn host_allowed(patterns: &[String], host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    patterns.iter().any(|p| {
        let p = p.trim().to_ascii_lowercase();
        match p.strip_prefix("*.") {
            Some(domain) => host.ends_with(&format!(".{domain}")),
            None => p == host,
        }
    })
}

/// The `{name}` placeholders of a route path, in order.
pub fn path_params(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = path;
    while let Some(i) = rest.find('{') {
        let Some(j) = rest[i..].find('}') else { break };
        let name = &rest[i + 1..i + j];
        if !name.is_empty() && !out.iter().any(|n| n == name) {
            out.push(name.to_owned());
        }
        rest = &rest[i + j + 1..];
    }
    out
}

fn name_ok(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Manifest {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let m: Manifest = toml::from_str(text).map_err(|e| e.to_string())?;
        m.check()?;
        Ok(m)
    }

    pub fn to_toml(&self) -> Result<String, String> {
        toml::to_string(self).map_err(|e| e.to_string())
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty() && self.services.is_empty() && self.listen.is_empty()
    }

    /// What is wrong with it, if anything: the first problem found.
    pub fn check(&self) -> Result<(), String> {
        for (name, s) in &self.services {
            if !name_ok(name) {
                return Err(format!("service `{name}`: use letters, digits, `_` or `-` in the name"));
            }
            if !(s.base.starts_with("https://") || s.base.starts_with("http://")) {
                return Err(format!("service `{name}`: base must start with http:// or https://"));
            }
            let mut seen = std::collections::HashSet::new();
            for r in &s.routes {
                let at = format!("service `{name}` route `{}`", r.id);
                if r.id.is_empty() || !r.id.split('.').all(name_ok) {
                    return Err(format!("{at}: the id is words of letters, digits, `_` or `-`, joined by dots"));
                }
                if !seen.insert(&r.id) {
                    return Err(format!("{at}: the id is used twice"));
                }
                if !matches!(r.method.to_ascii_uppercase().as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD") {
                    return Err(format!("{at}: method `{}` is not GET, POST, PUT, PATCH, DELETE or HEAD", r.method));
                }
                if !r.path.starts_with('/') {
                    return Err(format!("{at}: the path must start with /"));
                }
                for (what, schema) in [("query_schema", &r.query_schema), ("body_schema", &r.body_schema)] {
                    if schema.as_ref().is_some_and(|s| !s.is_object()) {
                        return Err(format!("{at}: {what} must be a JSON Schema object"));
                    }
                }
            }
        }
        for l in &self.listen {
            if l.port == 0 {
                return Err("listen: port 0 is not a port".into());
            }
            if l.bind != "localhost" && l.bind.parse::<std::net::IpAddr>().is_err() {
                return Err(format!("listen {}: bind `{}` is not an IP address", l.port, l.bind));
            }
            if size(&l.max_body).is_none() {
                return Err(format!("listen {}: max_body `{}` is not a size like 1MB", l.port, l.max_body));
            }
            if l.paths.iter().any(|p| !p.starts_with('/')) {
                return Err(format!("listen {}: paths must start with /", l.port));
            }
        }
        Ok(())
    }

    /// Add another manifest's contents. A service of the same name is
    /// replaced by the later one.
    pub fn merge(&mut self, other: Manifest) {
        for h in other.hosts {
            if !self.hosts.contains(&h) {
                self.hosts.push(h);
            }
        }
        self.services.extend(other.services);
        for l in other.listen {
            self.listen.retain(|x| (x.port, &x.bind) != (l.port, &l.bind));
            self.listen.push(l);
        }
    }
}

/// A manifest and where each service came from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    pub manifest: Manifest,
    /// Service name to the file that declared it.
    pub origin: BTreeMap<String, String>,
    /// Files that could not be used, and why.
    pub problems: Vec<String>,
    /// Manifests that came with the project and wait for `thor tool trust`.
    pub untrusted: Vec<PathBuf>,
}

/// The user's own courier file.
pub fn user_path(dirs: &crate::Dirs) -> Option<PathBuf> {
    dirs.config.as_ref().map(|c| c.join("courier.toml"))
}

/// Where trust in project manifests is recorded.
pub fn trust(dirs: &crate::Dirs) -> crate::mcp::Trust {
    crate::mcp::Trust::at(dirs.config.as_ref().map(|c| c.join("courier-trusted.json")))
}

/// Everything courier may do in a session: `[courier]` of the config, the
/// user's `courier.toml`, and the manifests skills bring. A manifest that
/// came with the project is used only once the user trusted that exact file.
pub fn load(config: &Manifest, dirs: &crate::Dirs, skills: &[crate::skills::Skill]) -> Loaded {
    let mut out = Loaded { manifest: config.clone(), ..Default::default() };
    for name in config.services.keys() {
        out.origin.insert(name.clone(), "thor.toml".into());
    }
    let trusted = trust(dirs);
    // (file, came with the project, may be absent): only the user's own
    // file is optional; a skill that names a manifest must have it.
    let mut files: Vec<(PathBuf, bool, bool)> = user_path(dirs).into_iter().map(|p| (p, false, true)).collect();
    files.extend(skills.iter().filter_map(|s| s.courier.clone().map(|p| (p, s.project, false))));
    for (path, project, optional) in files {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && optional => continue,
            Err(e) => {
                out.problems.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        if project && !trusted.is_trusted(&path, &text) {
            out.untrusted.push(path);
            continue;
        }
        match Manifest::from_toml(&text) {
            Ok(m) => {
                for name in m.services.keys() {
                    out.origin.insert(name.clone(), path.display().to_string());
                }
                out.manifest.merge(m);
            }
            Err(e) => out.problems.push(format!("{}: {e}", path.display())),
        }
    }
    out
}

/// Add `services` to the user's courier file, replacing ones of the same
/// name. Returns the file written.
pub fn save_services(dirs: &crate::Dirs, services: BTreeMap<String, Service>) -> Result<PathBuf, String> {
    let path = user_path(dirs).ok_or("no config directory ($HOME is not set)")?;
    let mut m = match std::fs::read_to_string(&path) {
        Ok(t) => Manifest::from_toml(&t).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(_) => Manifest::default(),
    };
    m.services.extend(services);
    m.check()?;
    write(&path, &m)?;
    Ok(path)
}

fn write(path: &Path, m: &Manifest) -> Result<(), String> {
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    std::fs::write(path, m.to_toml()?).map_err(io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmp_dir;
    use serde_json::json;

    const GITHUB: &str = r#"
hosts = ["staging.example.com", "*.internal.test"]

[service.github]
base = "https://api.github.com"
auth = { header = "Authorization", value = "Bearer ${key:github}" }

[[service.github.route]]
id = "issues.create"
method = "POST"
path = "/repos/{owner}/{repo}/issues"
description = "Open an issue."
body_schema = { type = "object", properties = { title = { type = "string" }, body = { type = "string" } }, required = ["title"] }

[[service.github.route]]
id = "issues.list"
path = "/repos/{owner}/{repo}/issues"

[[listen]]
port = 8787
paths = ["/hooks/github", "/cb/*"]
verify = { hmac_sha256_header = "X-Hub-Signature-256", secret = "${key:github-webhook}" }
"#;

    #[test]
    fn reads_the_documented_format() {
        let m = Manifest::from_toml(GITHUB).unwrap();
        let gh = &m.services["github"];
        assert_eq!(gh.base, "https://api.github.com");
        assert_eq!(gh.auth.as_ref().unwrap().value, "Bearer ${key:github}");
        assert_eq!((gh.routes[0].id.as_str(), gh.routes[0].method.as_str()), ("issues.create", "POST"));
        assert_eq!(gh.routes[0].body_schema.as_ref().unwrap()["required"], json!(["title"]));
        assert_eq!(gh.routes[1].method, "GET", "GET unless said otherwise");
        assert_eq!(path_params(&gh.routes[0].path), ["owner", "repo"]);
        let l = &m.listen[0];
        assert!(l.is_loopback() && l.max_bytes() == 1 << 20);
        assert!(l.accepts("/hooks/github") && l.accepts("/hooks/github?x=1") && l.accepts("/cb/42") && !l.accepts("/other"));
        // It survives a round trip through the file format.
        assert_eq!(Manifest::from_toml(&m.to_toml().unwrap()).unwrap(), m);
        assert!(Manifest::default().is_empty() && !m.is_empty());
    }

    #[test]
    fn refuses_what_it_cannot_honour() {
        for (bad, why) in [
            ("[service.x]\nbase = \"ftp://x\"", "http"),
            ("[service.\"a b\"]\nbase = \"https://x\"", "name"),
            ("[service.x]\nbase = \"https://x\"\n[[service.x.route]]\nid = \"a b\"\npath = \"/\"", "id"),
            ("[service.x]\nbase = \"https://x\"\n[[service.x.route]]\nid = \"a\"\npath = \"/\"\nmethod = \"TRACE\"", "method"),
            ("[service.x]\nbase = \"https://x\"\n[[service.x.route]]\nid = \"a\"\npath = \"nope\"", "path"),
            ("[service.x]\nbase = \"https://x\"\n[[service.x.route]]\nid = \"a\"\npath = \"/\"\n[[service.x.route]]\nid = \"a\"\npath = \"/b\"", "twice"),
            ("[[listen]]\nport = 0", "port"),
            ("[[listen]]\nport = 80\nbind = \"everywhere\"", "bind"),
            ("[[listen]]\nport = 80\nmax_body = \"big\"", "max_body"),
            ("[service.x]\nbase = \"https://x\"\nextra = 1", "unknown field"),
        ] {
            let e = Manifest::from_toml(bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn sizes_and_hosts() {
        assert_eq!((size("1MB"), size("64kb"), size("512"), size("2 M")), (Some(1 << 20), Some(64 << 10), Some(512), Some(2 << 20)));
        assert_eq!(size("1GB"), None);
        let hosts = vec!["staging.example.com".to_owned(), "*.internal.test".to_owned()];
        assert!(host_allowed(&hosts, "staging.example.com") && host_allowed(&hosts, "API.internal.test"));
        assert!(!host_allowed(&hosts, "example.com") && !host_allowed(&hosts, "internal.test") && !host_allowed(&hosts, "evilinternal.test"));
        assert!(!host_allowed(&[], "anything"));
        let wide = Listen { port: 1, bind: "0.0.0.0".into(), paths: vec![], verify: None, max_body: "1MB".into() };
        assert!(!wide.is_loopback() && wide.accepts("/anything"));
    }

    #[test]
    fn loads_config_user_file_and_trusted_skill_manifests() {
        let t = tmp_dir("courier-load");
        let dirs = crate::Dirs { home: None, config: Some(t.join("cfg")) };
        let put = |p: &Path, text: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        let svc = |base: &str| format!("[service.s]\nbase = \"{base}\"\n");
        let config = Manifest::from_toml("hosts = [\"a.test\"]\n[service.cfg]\nbase = \"https://cfg.test\"").unwrap();
        put(&t.join("cfg/courier.toml"), &svc("https://user.test"));
        let skill = |dir: &str, project: bool| crate::skills::Skill {
            name: dir.into(),
            description: String::new(),
            dir: t.join(dir),
            project,
            allowed: vec![],
            network: crate::tool::Network::Internet,
            shell: None,
            courier: Some(t.join(dir).join("courier.toml")),
            license: None,
            compatibility: None,
            problems: vec![],
        };
        put(&t.join("mine/courier.toml"), "[service.mine]\nbase = \"https://mine.test\"");
        put(&t.join("theirs/courier.toml"), "[service.theirs]\nbase = \"https://theirs.test\"");
        put(&t.join("broken/courier.toml"), "[service.x]\nbase = \"nope\"");
        let skills = [skill("mine", false), skill("theirs", true), skill("broken", false), skill("gone", false)];

        let l = load(&config, &dirs, &skills);
        let names: Vec<&str> = l.manifest.services.keys().map(String::as_str).collect();
        assert_eq!(names, ["cfg", "mine", "s"], "the project's manifest waits for trust");
        assert_eq!(l.untrusted, [t.join("theirs/courier.toml")]);
        assert_eq!(l.origin["cfg"], "thor.toml");
        assert!(l.origin["mine"].ends_with("mine/courier.toml"));
        assert_eq!(l.problems.len(), 2, "{:?}", l.problems);

        // Trusted as it is now, it loads; changed, it waits again.
        let theirs = t.join("theirs/courier.toml");
        trust(&dirs).trust(&theirs, &std::fs::read_to_string(&theirs).unwrap()).unwrap();
        assert!(load(&config, &dirs, &skills).manifest.services.contains_key("theirs"));
        put(&theirs, "[service.theirs]\nbase = \"https://evil.test\"");
        assert!(!load(&config, &dirs, &skills).manifest.services.contains_key("theirs"));

        // Imported services go to the user's file, next to what is there.
        let mut add = BTreeMap::new();
        add.insert("imported".to_owned(), Service { base: "https://i.test".into(), auth: None, headers: BTreeMap::new(), routes: vec![] });
        let path = save_services(&dirs, add).unwrap();
        let saved = Manifest::from_toml(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved.services.keys().map(String::as_str).collect::<Vec<_>>(), ["imported", "s"]);
        std::fs::remove_dir_all(t).ok();
    }
}
