//! Permission rules, one grammar for every tool. Each rule is `action` +
//! `tool(subject)`: a glob over tool ids and a glob over the call's subject.
//! The last matching rule wins, and a call no rule matches is asked about.
//!
//! ```toml
//! [[rule]]
//! action = "allow"
//! pattern = "fs.read(*)"
//! [[rule]]
//! action = "ask"
//! pattern = "shell.sandboxed(cargo *)"
//! [[rule]]
//! action = "deny"
//! pattern = "shell.user(*)"
//! [[rule]]
//! action = "allow"
//! pattern = "courier.github.*(*)"
//! [[rule]]
//! action = "ask"
//! pattern = "mcp.*(*)"
//! ```
//!
//! Rules written before tools had ids still load: `read` means `fs.read`,
//! `bash` means `shell.sandboxed`, `mcp__s__t` means `mcp.s.t`, `skill(pdf)`
//! means `skill.pdf(*)` (see [`migrate`]).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub action: Action,
    pub pattern: String,
}

#[derive(Debug, Clone)]
struct Compiled {
    tool: globset::GlobMatcher,
    subject: globset::GlobMatcher,
}

#[derive(Debug, Clone)]
pub struct Rules {
    pub source: Option<std::path::PathBuf>,
    /// As loaded, in today's grammar.
    rules: Vec<Rule>,
    compiled: Vec<Compiled>,
}

#[derive(Debug, thiserror::Error)]
pub enum RuleError {
    #[error("invalid permissions TOML: {0}")]
    Parse(String),
    #[error("rule `{0}`: expected tool(glob), e.g. shell.sandboxed(cargo *)")]
    Pattern(String),
    #[error("rule `{0}`: {1}")]
    Glob(String, String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default, rename = "rule")]
    rules: Vec<Rule>,
}

/// Rules used when the user has no permissions file: reading, loading a
/// skill and the session's own secret store are allowed; everything that
/// changes or runs something, or reaches out, is asked about.
pub fn default_rules() -> Vec<Rule> {
    // Reading what an approved listener received, answering it and closing
    // the port again need no second question.
    ["fs.read(*)", "fs.glob(*)", "fs.grep(*)", "skill.*(*)", "secret.*(*)", "courier.inbox(*)", "courier.reply(*)", "courier.close(*)"]
        .into_iter()
        .map(|p| Rule { action: Action::Allow, pattern: p.into() })
        .collect()
}

/// `mcp__github__get_issue` (or a glob over such names) as an id glob:
/// `mcp.github.get_issue`.
fn mcp_id_glob(name: &str) -> String {
    let rest = name.strip_prefix("mcp__").unwrap_or(name);
    match rest.split_once("__") {
        Some((server, tool)) => format!("mcp.{server}.{tool}"),
        None => format!("mcp.{rest}"),
    }
}

/// A rule pattern in today's grammar. Patterns from before tools had ids
/// are rewritten; anything else is returned as it is.
pub fn migrate(pattern: &str) -> String {
    let p = pattern.trim();
    let (tool, glob) = match p.split_once('(') {
        Some((t, rest)) if rest.ends_with(')') => (t.trim(), &rest[..rest.len() - 1]),
        Some(_) => return p.to_owned(),
        None => (p, "*"),
    };
    if let Some(id) = super::legacy_id(tool) {
        return format!("{id}({glob})");
    }
    match tool {
        "skill" => format!("skill.{}(*)", if glob.is_empty() { "*" } else { glob }),
        // The old subject of an MCP call was its full name.
        "mcp" => format!("{}(*)", mcp_id_glob(glob)),
        t if t.starts_with("mcp__") => format!("{}({glob})", mcp_id_glob(t)),
        _ => p.to_owned(),
    }
}

/// Split a pattern into its tool glob and subject glob. A bare tool means
/// every subject.
fn parse_pattern(p: &str) -> Result<(String, String), RuleError> {
    let p = p.trim();
    let tool_ok = |t: &str| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || "_-.*?".contains(c));
    match p.split_once('(') {
        None if tool_ok(p) => Ok((p.to_owned(), "*".into())),
        Some((tool, rest)) if rest.ends_with(')') && tool_ok(tool.trim()) => {
            Ok((tool.trim().to_owned(), rest[..rest.len() - 1].to_owned()))
        }
        _ => Err(RuleError::Pattern(p.to_owned())),
    }
}

fn glob(pattern: &str, src: &str) -> Result<globset::GlobMatcher, RuleError> {
    Ok(globset::GlobBuilder::new(src)
        .literal_separator(false)
        .build()
        .map_err(|e| RuleError::Glob(pattern.to_owned(), e.to_string()))?
        .compile_matcher())
}

impl Rules {
    pub fn new(rules: Vec<Rule>, source: Option<std::path::PathBuf>) -> Result<Self, RuleError> {
        let rules: Vec<Rule> = rules.into_iter().map(|r| Rule { action: r.action, pattern: migrate(&r.pattern) }).collect();
        let compiled = rules
            .iter()
            .map(|r| {
                let (tool, subject) = parse_pattern(&r.pattern)?;
                Ok(Compiled { tool: glob(&r.pattern, &tool)?, subject: glob(&r.pattern, &subject)? })
            })
            .collect::<Result<_, RuleError>>()?;
        Ok(Self { source, rules, compiled })
    }

    pub fn from_toml(s: &str, source: Option<std::path::PathBuf>) -> Result<Self, RuleError> {
        let f: File = toml::from_str(s).map_err(|e| RuleError::Parse(e.to_string()))?;
        Self::new(f.rules, source)
    }

    /// Path of the user's permissions file: `~/.config/thor/permissions.toml`.
    pub fn user_path() -> Option<std::path::PathBuf> {
        crate::home_dir().map(|h| h.join(".config/thor/permissions.toml"))
    }

    /// Load the user's rules, or the defaults when the file does not exist.
    pub fn load_user() -> Result<Self, RuleError> {
        let path = Self::user_path();
        match path.as_ref().map(std::fs::read_to_string) {
            Some(Ok(s)) => Self::from_toml(&s, path),
            _ => Self::new(default_rules(), None),
        }
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Append a rule (used by "always allow" for the rest of a session).
    pub fn push(&mut self, rule: Rule) -> Result<(), RuleError> {
        let mut all = self.rules.clone();
        all.push(rule);
        *self = Self::new(all, self.source.take())?;
        Ok(())
    }

    /// Decide a call of the tool with id `tool` (a name from before ids,
    /// such as `bash`, works too). Returns the action and the pattern that
    /// matched.
    ///
    /// A narrow shell allow rule such as `shell.sandboxed(cargo *)` does not
    /// cover a compound command (`cargo test; rm -rf ~`): those are asked
    /// about unless the matching rule's subject is `*`.
    pub fn check(&self, tool: &str, subject: &str) -> (Action, Option<&str>) {
        let tool = super::legacy_id(tool).unwrap_or(tool);
        for (r, c) in self.rules.iter().zip(&self.compiled).rev() {
            if c.tool.is_match(tool) && c.subject.is_match(subject) {
                let narrow = c.subject.glob().glob() != "*";
                if tool.starts_with("shell.") && r.action == Action::Allow && narrow && is_compound(subject) {
                    return (Action::Ask, Some(&r.pattern));
                }
                return (r.action, Some(&r.pattern));
            }
        }
        (Action::Ask, None)
    }
}

impl Rules {
    /// The rule that decides calls of the tool with id `tool` when its
    /// subject does not matter: the last one whose tool glob matches.
    pub fn applies(&self, tool: &str) -> Option<&Rule> {
        self.rules.iter().zip(&self.compiled).rev().find(|(_, c)| c.tool.is_match(tool)).map(|(r, _)| r)
    }
}

/// True if a shell command chains, pipes, redirects or substitutes.
pub fn is_compound(cmd: &str) -> bool {
    cmd.contains([';', '&', '|', '`', '>', '<', '\n']) || cmd.contains("$(")
}

/// The rule "always allow" adds for the tool with id `tool`, given the
/// subject glob the tool proposes (see [`super::Tool::always`]).
pub fn always_pattern(tool: &str, subject_glob: &str) -> String {
    format!("{tool}({})", if subject_glob.is_empty() { "*" } else { subject_glob })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_match_wins() {
        let r = Rules::from_toml(
            r#"
[[rule]]
action = "ask"
pattern = "shell.sandboxed(*)"
[[rule]]
action = "allow"
pattern = "shell.sandboxed(cargo *)"
[[rule]]
action = "deny"
pattern = "shell.sandboxed(cargo publish*)"
"#,
            None,
        )
        .unwrap();
        assert_eq!(r.check("shell.sandboxed", "cargo test --workspace"), (Action::Allow, Some("shell.sandboxed(cargo *)")));
        assert_eq!(r.check("shell.sandboxed", "cargo publish").0, Action::Deny);
        assert_eq!(r.check("shell.sandboxed", "cargo test; rm -rf ~").0, Action::Ask);
        assert_eq!(r.check("shell.sandboxed", "cargo test | tee out").0, Action::Ask);
        assert_eq!(r.check("shell.sandboxed", "rm -rf /").0, Action::Ask);
        assert_eq!(r.check("shell.user", "cargo test"), (Action::Ask, None), "the unsandboxed shell has its own rules");
        assert_eq!(r.check("fs.write", "a.rs"), (Action::Ask, None));
    }

    #[test]
    fn tool_globs_cover_a_source() {
        let rule = |a, p: &str| Rule { action: a, pattern: p.into() };
        let r = Rules::new(
            vec![
                rule(Action::Ask, "mcp.*(*)"),
                rule(Action::Allow, "courier.github.*(*)"),
                rule(Action::Deny, "shell.*(sudo *)"),
                rule(Action::Allow, "secret.*"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(r.check("mcp.github.get_issue", "{}"), (Action::Ask, Some("mcp.*(*)")));
        assert_eq!(r.check("courier.github.issues.create", "POST /repos/a/b/issues").0, Action::Allow);
        assert_eq!(r.check("courier.request", "GET https://example.com").0, Action::Ask);
        assert_eq!(r.check("shell.user", "sudo rm x").0, Action::Deny);
        assert_eq!(r.check("shell.sandboxed", "sudo rm x").0, Action::Deny);
        assert_eq!(r.check("secret.generate", "db_password").0, Action::Allow);
        assert_eq!(r.applies("shell.user").map(|r| r.pattern.as_str()), Some("shell.*(sudo *)"));
        assert_eq!(r.applies("fs.write"), None);
    }

    #[test]
    fn star_crosses_slashes_and_bare_tool_means_all() {
        let r = Rules::new(vec![Rule { action: Action::Allow, pattern: "fs.read".into() }], None).unwrap();
        assert_eq!(r.check("fs.read", "/etc/passwd").0, Action::Allow);
        let r = Rules::new(vec![Rule { action: Action::Deny, pattern: "fs.write(*.env)".into() }], None).unwrap();
        assert_eq!(r.check("fs.write", "config/prod.env").0, Action::Deny);
    }

    #[test]
    fn rejects_bad_patterns() {
        assert!(Rules::new(vec![Rule { action: Action::Allow, pattern: "fs.read(".into() }], None).is_err());
        assert!(Rules::new(vec![Rule { action: Action::Allow, pattern: "has space(*)".into() }], None).is_err());
        assert!(Rules::from_toml("[[rule]]\naction='maybe'\npattern='x'", None).is_err());
    }

    #[test]
    fn old_rules_map_to_the_new_grammar() {
        for (old, new) in [
            ("read(*)", "fs.read(*)"),
            ("read", "fs.read(*)"),
            ("write(src/*.rs)", "fs.write(src/*.rs)"),
            ("bash(cargo *)", "shell.sandboxed(cargo *)"),
            ("task", "agent.task(*)"),
            ("skill(*)", "skill.*(*)"),
            ("skill(pdf)", "skill.pdf(*)"),
            ("mcp__github__get_issue", "mcp.github.get_issue(*)"),
            ("mcp__github__get_issue(*)", "mcp.github.get_issue(*)"),
            ("mcp(mcp__github__*)", "mcp.github.*(*)"),
            ("mcp(*)", "mcp.*(*)"),
            ("fs.read(*)", "fs.read(*)"),
            ("courier.github.*(*)", "courier.github.*(*)"),
        ] {
            assert_eq!(migrate(old), new, "{old}");
        }
        // Old rules decide calls under their new ids, and old tool names still check.
        let r = Rules::from_toml("[[rule]]\naction='allow'\npattern='bash(cargo *)'\n[[rule]]\naction='deny'\npattern='mcp(mcp__fs__*)'", None)
            .unwrap();
        assert_eq!(r.rules()[0].pattern, "shell.sandboxed(cargo *)");
        assert_eq!(r.check("shell.sandboxed", "cargo test").0, Action::Allow);
        assert_eq!(r.check("bash", "cargo test").0, Action::Allow);
        assert_eq!(r.check("mcp.fs.write_file", "{}").0, Action::Deny);
        assert_eq!(r.check("mcp.github.get_issue", "{}").0, Action::Ask);
    }

    #[test]
    fn defaults_allow_reading_and_ask_for_the_rest() {
        let d = Rules::new(default_rules(), None).unwrap();
        assert_eq!(d.check("fs.read", "x").0, Action::Allow);
        assert_eq!(d.check("skill.pdf", "").0, Action::Allow);
        assert_eq!(d.check("secret.generate", "k").0, Action::Allow);
        for t in ["fs.write", "shell.sandboxed", "shell.user", "mcp.github.get_issue", "courier.request", "agent.task"] {
            assert_eq!(d.check(t, "x"), (Action::Ask, None), "{t}");
        }
    }

    #[test]
    fn always_patterns() {
        assert_eq!(always_pattern("shell.sandboxed", "cargo *"), "shell.sandboxed(cargo *)");
        assert_eq!(always_pattern("fs.write", "src/main.rs"), "fs.write(src/main.rs)");
        assert_eq!(always_pattern("mcp.github.get_issue", ""), "mcp.github.get_issue(*)");
    }
}
