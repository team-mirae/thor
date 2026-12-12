//! Bringing tools in from elsewhere: check a skill folder before using it,
//! install it, and read MCP server lists written for Claude Desktop, Claude
//! Code or Codex. `docs/porting.md` says how to turn anything else into a
//! skill folder this accepts.

use super::courier::manifest::Manifest;
use super::skill::{self, format};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// What `thor tool check` found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// What thor would make of the folder: one line per fact.
    pub facts: Vec<String>,
    /// Things that work but should be looked at.
    pub warnings: Vec<String>,
    /// Things that stop the skill from working.
    pub errors: Vec<String>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// The `${key:NAME}` names in a text.
fn key_names(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("${key:") {
        let after = &rest[i + 6..];
        let Some(end) = after.find('}') else { break };
        if !out.iter().any(|n| n == &after[..end]) {
            out.push(after[..end].to_owned());
        }
        rest = &after[end + 1..];
    }
    out
}

/// Check a skill folder: its `SKILL.md`, what it asks to use, and the
/// courier routes it brings.
pub fn check(dir: &Path) -> Report {
    let mut r = Report::default();
    let Ok(text) = std::fs::read_to_string(dir.join("SKILL.md")) else {
        r.errors.push(format!("{}: no SKILL.md here (a skill is a folder with one)", dir.display()));
        return r;
    };
    let (head, body) = format::split(&text);
    if head.is_empty() {
        r.errors.push("SKILL.md has no front matter: start it with `---`, `name:` and `description:`, then `---`".into());
    }
    let (front, _) = format::parse(&text);
    let folder = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match &front.name {
        Some(n) => n.clone(),
        None => {
            r.warnings.push(format!("no `name`: the folder name `{folder}` is used"));
            folder.clone()
        }
    };
    let standard = !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !standard {
        r.warnings.push(format!("name `{name}`: the Agent Skills format wants at most 64 lower-case letters, digits and hyphens"));
    }
    if front.name.is_some() && name != folder {
        r.warnings.push(format!("name `{name}` differs from the folder `{folder}`; other agents expect them to match"));
    }
    match front.description.trim().chars().count() {
        0 => r.errors.push("no `description`: the model cannot tell when to use the skill".into()),
        n if n > 1024 => r.warnings.push(format!("the description has {n} characters; only the first 1024 are shown to the model")),
        _ => {}
    }
    if body.trim().is_empty() {
        r.warnings.push("SKILL.md has no instructions after the front matter".into());
    }
    r.errors.extend(front.problems.iter().cloned());

    let network = front.network.unwrap_or(super::Network::None);
    r.facts.push(format!("tool {} · network {} · source skill", skill::tool_id(&name), network.name()));
    if let Some(sh) = &front.shell {
        r.facts.push(format!("its scripts run with shell.{sh}"));
    }
    let mut allowed = Vec::new();
    for entry in &front.allowed_tools {
        match format::allowed_pattern(entry, front.shell.as_deref()) {
            Some(p) => allowed.push(p),
            None => r.warnings.push(format!("allowed-tools: thor has no tool `{entry}`; it is left out")),
        }
    }
    if !allowed.is_empty() {
        r.facts.push(format!("pre-approves while active: {}", allowed.join(", ")));
    }
    for sub in ["scripts", "references", "assets"] {
        let n = std::fs::read_dir(dir.join(sub)).map(|d| d.count()).unwrap_or(0);
        if n > 0 {
            r.facts.push(format!("{sub}/: {n} file{}", if n == 1 { "" } else { "s" }));
        }
    }

    if let Some(file) = &front.courier {
        let path = dir.join(file);
        match std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|t| Manifest::from_toml(&t).map(|m| (m, t))) {
            Err(e) => r.errors.push(format!("{file}: {e}")),
            Ok((m, text)) => {
                if network == super::Network::None && !m.services.is_empty() {
                    r.warnings.push("it brings courier routes but says `network: none`; set metadata.thor.network".into());
                }
                for (svc, s) in &m.services {
                    for route in &s.routes {
                        r.facts.push(format!("tool courier.{svc}.{} · {} {}{}", route.id, route.method.to_ascii_uppercase(), s.base.trim_end_matches('/'), route.path));
                    }
                }
                for host in &m.hosts {
                    r.facts.push(format!("courier.request may reach {host}"));
                }
                for l in &m.listen {
                    r.facts.push(format!("may listen on {}:{}", l.bind, l.port));
                    if !l.is_loopback() {
                        r.warnings.push(format!("port {} is open beyond this machine ({})", l.port, l.bind));
                    }
                    if l.verify.is_none() {
                        r.warnings.push(format!("port {} accepts unsigned requests", l.port));
                    }
                }
                for key in key_names(&text) {
                    r.facts.push(format!("needs the key `{key}` · thor auth set {key}"));
                }
            }
        }
    }
    r
}

/// Where the user's own skills live.
pub fn skills_dir(dirs: &crate::Dirs) -> Option<PathBuf> {
    dirs.config.as_ref().map(|c| c.join("skills"))
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<usize> {
    std::fs::create_dir_all(to)?;
    let mut n = 0;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let kind = e.file_type()?;
        if kind.is_dir() {
            n += copy_dir(&src, &dst)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dst)?;
            n += 1;
        }
        // Links are left out: a skill must not point outside its folder.
    }
    Ok(n)
}

/// Copy a checked skill folder into the user's skills. Returns where it
/// went and how many files. An existing skill of that name is kept unless
/// `force`.
pub fn install_skill(dir: &Path, dirs: &crate::Dirs, force: bool) -> Result<(PathBuf, usize), String> {
    let report = check(dir);
    if !report.ok() {
        return Err(report.errors.join("; "));
    }
    let name = dir.canonicalize().ok().and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())).ok_or("the folder has no name")?;
    let target = skills_dir(dirs).ok_or("no config directory ($HOME is not set)")?.join(&name);
    if target.exists() {
        if !force {
            return Err(format!("{} already exists; pass --force to replace it", target.display()));
        }
        std::fs::remove_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    }
    let n = copy_dir(dir, &target).map_err(|e| format!("{}: {e}", target.display()))?;
    Ok((target, n))
}

/// The MCP servers in a config written for another client: Claude Desktop
/// or Claude Code (`{"mcpServers": {…}}`, also under `projects.*`), or
/// Codex (`[mcp_servers.<name>]` in TOML). Each is returned as written,
/// with the ones thor cannot run listed apart.
pub fn read_mcp(text: &str) -> Result<(Map<String, Value>, Vec<String>), String> {
    let doc: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(json_err) => match toml::from_str::<toml::Value>(text) {
            Ok(t) => serde_json::to_value(t).map_err(|e| e.to_string())?,
            Err(_) => return Err(format!("neither JSON nor TOML: {json_err}")),
        },
    };
    let mut found = Map::new();
    let mut take = |v: &Value| {
        for key in ["mcpServers", "mcp_servers"] {
            for (name, server) in v[key].as_object().into_iter().flatten() {
                found.entry(name.clone()).or_insert_with(|| server.clone());
            }
        }
    };
    take(&doc);
    // Claude Code keeps per-project servers under `projects.<path>`.
    for project in doc["projects"].as_object().into_iter().flatten().map(|(_, v)| v) {
        take(project);
    }
    let mut skipped = Vec::new();
    let mut servers = Map::new();
    for (name, server) in found {
        let usable = serde_json::from_value::<crate::mcp::ServerConfig>(server.clone()).map_err(|e| e.to_string()).and_then(|c| c.transport().map(|_| ()));
        match usable {
            Ok(()) => {
                servers.insert(name, server);
            }
            Err(e) => skipped.push(format!("{name}: {e}")),
        }
    }
    if servers.is_empty() && skipped.is_empty() {
        return Err("no MCP servers in it (looked for `mcpServers` and `mcp_servers`)".into());
    }
    Ok((servers, skipped))
}

/// Add servers to the user's `mcp.json`. One already there is kept unless
/// `force`. Returns the file and the names added.
pub fn save_mcp(path: &Path, servers: Map<String, Value>, force: bool) -> Result<Vec<String>, String> {
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut doc: Value = match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(_) => json!({}),
    };
    if !doc.is_object() {
        return Err(format!("{}: not a JSON object", path.display()));
    }
    if !doc["mcpServers"].is_object() {
        doc["mcpServers"] = json!({});
    }
    let have = doc["mcpServers"].as_object_mut().expect("just made an object");
    let mut added = Vec::new();
    for (name, server) in servers {
        if force || !have.contains_key(&name) {
            have.insert(name.clone(), server);
            added.push(name);
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(&doc).expect("JSON serialises") + "\n").map_err(io)?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmp_dir;

    fn put(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn checks_a_good_skill_and_says_what_it_becomes() {
        let t = tmp_dir("port");
        let d = t.join("release-notes");
        put(
            &d.join("SKILL.md"),
            "---\nname: release-notes\ndescription: Draft release notes from merged PRs.\nallowed-tools: Read Bash(git log:*) WebFetch\n\
             metadata:\n  thor:\n    network: internet\n    shell: sandboxed\n    courier: courier.toml\n---\nDo it.\n",
        );
        put(&d.join("scripts/notes.sh"), "#!/bin/sh\n");
        put(
            &d.join("courier.toml"),
            "hosts = [\"api.github.com\"]\n[service.github]\nbase = \"https://api.github.com\"\nauth = { header = \"Authorization\", value = \"Bearer ${key:github}\" }\n\
             [[service.github.route]]\nid = \"pulls.list\"\npath = \"/repos/{owner}/{repo}/pulls\"\n[[listen]]\nport = 8787\nbind = \"0.0.0.0\"\n",
        );
        let r = check(&d);
        assert!(r.ok(), "{r:?}");
        let facts = r.facts.join("\n");
        for want in [
            "tool skill.release-notes · network internet · source skill",
            "its scripts run with shell.sandboxed",
            "pre-approves while active: fs.read(*), shell.sandboxed(git log *)",
            "scripts/: 1 file",
            "tool courier.github.pulls.list · GET https://api.github.com/repos/{owner}/{repo}/pulls",
            "courier.request may reach api.github.com",
            "may listen on 0.0.0.0:8787",
            "needs the key `github` · thor auth set github",
        ] {
            assert!(facts.contains(want), "missing `{want}` in:\n{facts}");
        }
        let warnings = r.warnings.join("\n");
        assert!(warnings.contains("no tool `WebFetch`") && warnings.contains("open beyond this machine") && warnings.contains("unsigned requests"), "{warnings}");

        // Installed into the user's skills; a second time needs --force.
        let dirs = crate::Dirs { home: None, config: Some(t.join("cfg")) };
        let (to, n) = install_skill(&d, &dirs, false).unwrap();
        assert_eq!((to.clone(), n), (t.join("cfg/skills/release-notes"), 3));
        assert!(to.join("scripts/notes.sh").exists());
        assert!(install_skill(&d, &dirs, false).unwrap_err().contains("--force"));
        assert!(install_skill(&d, &dirs, true).is_ok());
        assert!(crate::skills::discover(&t, &dirs).iter().any(|s| s.name == "release-notes"));
        std::fs::remove_dir_all(t).ok();
    }

    #[test]
    fn says_what_is_wrong_with_a_bad_one() {
        let t = tmp_dir("port-bad");
        assert!(check(&t.join("nowhere")).errors[0].contains("no SKILL.md"));
        let d = t.join("My Skill");
        put(&d.join("SKILL.md"), "---\nname: Other Name\nmetadata:\n  thor:\n    network: wifi\n    courier: missing.toml\n---\n");
        let r = check(&d);
        let errors = r.errors.join("\n");
        assert!(errors.contains("no `description`") && errors.contains("`wifi` is not none, lan or internet") && errors.contains("missing.toml"), "{errors}");
        let warnings = r.warnings.join("\n");
        assert!(warnings.contains("lower-case letters") && warnings.contains("differs from the folder") && warnings.contains("no instructions"), "{warnings}");
        let dirs = crate::Dirs { home: None, config: Some(t.join("cfg")) };
        assert!(install_skill(&d, &dirs, false).is_err(), "a skill with errors is not installed");
        put(&t.join("plain/SKILL.md"), "just text\n");
        assert!(check(&t.join("plain")).errors[0].contains("no front matter"));
        std::fs::remove_dir_all(t).ok();
    }

    #[test]
    fn reads_other_clients_mcp_lists() {
        // Claude Desktop / Claude Code, with a per-project server and one thor cannot run.
        let (servers, skipped) = read_mcp(
            r#"{"mcpServers": {"fs": {"command": "npx", "args": ["-y", "server-fs"]}, "bad": {"type": "carrier-pigeon", "url": "x"}},
                "projects": {"/work": {"mcpServers": {"web": {"type": "http", "url": "https://x.test/mcp"}, "fs": {"command": "other"}}}}}"#,
        )
        .unwrap();
        assert_eq!(servers.keys().map(String::as_str).collect::<Vec<_>>(), ["fs", "web"]);
        assert_eq!(servers["fs"]["command"], "npx", "the first one found wins");
        assert!(skipped[0].starts_with("bad:"), "{skipped:?}");
        // Codex.
        let (servers, _) = read_mcp("model = \"x\"\n[mcp_servers.docs]\ncommand = \"docs-mcp\"\nargs = [\"--stdio\"]\n[mcp_servers.docs.env]\nTOKEN = \"t\"\n").unwrap();
        assert_eq!(servers["docs"], json!({"command": "docs-mcp", "args": ["--stdio"], "env": {"TOKEN": "t"}}));
        assert!(read_mcp("{\"other\": 1}").unwrap_err().contains("no MCP servers"));
        assert!(read_mcp("<html>").unwrap_err().contains("neither JSON nor TOML"));

        // Saved next to what is there; an existing name is kept unless forced.
        let t = tmp_dir("port-mcp");
        let path = t.join("mcp.json");
        put(&path, r#"{"mcpServers": {"docs": {"command": "mine"}}}"#);
        let mut more = servers.clone();
        more.insert("new".into(), json!({"command": "new-mcp"}));
        assert_eq!(save_mcp(&path, more.clone(), false).unwrap(), ["new"]);
        let saved = crate::mcp::parse_file(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["docs"].command.as_deref(), Some("mine"));
        assert_eq!(save_mcp(&path, more, true).unwrap(), ["docs", "new"]);
        std::fs::remove_dir_all(t).ok();
    }
}
