//! Permission rules. Each rule is `action` + `tool(glob)`; the last matching
//! rule wins, and a call no rule matches is asked about.
//!
//! ```toml
//! [[rule]]
//! action = "allow"
//! pattern = "bash(cargo *)"
//! ```

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub action: Action,
    pub pattern: String,
}

#[derive(Debug, Clone)]
struct Compiled {
    tool: String,
    glob: globset::GlobMatcher,
}

#[derive(Debug, Clone)]
pub struct Rules {
    pub source: Option<std::path::PathBuf>,
    rules: Vec<Rule>,
    compiled: Vec<Compiled>,
}

#[derive(Debug, thiserror::Error)]
pub enum RuleError {
    #[error("invalid permissions TOML: {0}")]
    Parse(String),
    #[error("rule `{0}`: expected tool(glob), e.g. bash(cargo *)")]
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

/// Rules used when the user has no permissions file: reading (including
/// loading skills) is allowed, everything that changes or runs something is
/// asked about.
pub fn default_rules() -> Vec<Rule> {
    ["read(*)", "glob(*)", "grep(*)", "skill(*)"]
        .into_iter()
        .map(|p| Rule { action: Action::Allow, pattern: p.into() })
        .collect()
}

fn parse_pattern(p: &str) -> Result<(String, String), RuleError> {
    let p = p.trim();
    match p.split_once('(') {
        None if !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
            Ok((p.to_owned(), "*".into()))
        }
        Some((tool, rest)) if rest.ends_with(')') && !tool.is_empty() => {
            Ok((tool.trim().to_owned(), rest[..rest.len() - 1].to_owned()))
        }
        _ => Err(RuleError::Pattern(p.to_owned())),
    }
}

impl Rules {
    pub fn new(rules: Vec<Rule>, source: Option<std::path::PathBuf>) -> Result<Self, RuleError> {
        let compiled = rules
            .iter()
            .map(|r| {
                let (tool, glob) = parse_pattern(&r.pattern)?;
                let glob = globset::GlobBuilder::new(&glob)
                    .literal_separator(false)
                    .build()
                    .map_err(|e| RuleError::Glob(r.pattern.clone(), e.to_string()))?
                    .compile_matcher();
                Ok(Compiled { tool, glob })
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

    /// Decide a tool call. Returns the action and the pattern that matched.
    ///
    /// A narrow bash allow rule such as `bash(cargo *)` does not cover a
    /// compound command (`cargo test; rm -rf ~`): those are asked about
    /// unless the matching rule is `bash(*)`.
    pub fn check(&self, tool: &str, subject: &str) -> (Action, Option<&str>) {
        for (r, c) in self.rules.iter().zip(&self.compiled).rev() {
            if c.tool == tool && c.glob.is_match(subject) {
                if tool == "bash" && r.action == Action::Allow && c.glob.glob().glob() != "*" && is_compound(subject) {
                    return (Action::Ask, Some(&r.pattern));
                }
                return (r.action, Some(&r.pattern));
            }
        }
        (Action::Ask, None)
    }
}

/// True if a shell command chains, pipes, redirects or substitutes.
pub fn is_compound(cmd: &str) -> bool {
    cmd.contains([';', '&', '|', '`', '>', '<', '\n']) || cmd.contains("$(")
}

/// The string a rule glob is matched against for each tool.
pub fn subject(tool: &str, input: &Value) -> String {
    let key = match tool {
        "bash" => "command",
        "read" | "write" | "edit" => "path",
        "glob" | "grep" => "pattern",
        "skill" => "name",
        _ => "",
    };
    input[key].as_str().unwrap_or_default().to_owned()
}

/// The rule "always allow" would add: the command's first word for bash,
/// the exact path for file edits.
pub fn always_pattern(tool: &str, subject: &str) -> String {
    match tool {
        "bash" => match subject.split_whitespace().next() {
            Some(w) if !w.contains(['*', '?', '[', '{']) => format!("bash({w} *)"),
            _ => "bash(*)".into(),
        },
        _ if subject.is_empty() || subject.contains(['*', '?', '[', '{', ')']) => format!("{tool}(*)"),
        _ => format!("{tool}({subject})"),
    }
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
pattern = "bash(*)"
[[rule]]
action = "allow"
pattern = "bash(cargo *)"
[[rule]]
action = "deny"
pattern = "bash(cargo publish*)"
"#,
            None,
        )
        .unwrap();
        assert_eq!(r.check("bash", "cargo test --workspace"), (Action::Allow, Some("bash(cargo *)")));
        assert_eq!(r.check("bash", "cargo publish").0, Action::Deny);
        assert_eq!(r.check("bash", "cargo test; rm -rf ~").0, Action::Ask);
        assert_eq!(r.check("bash", "cargo test | tee out").0, Action::Ask);
        assert_eq!(r.check("bash", "rm -rf /").0, Action::Ask);
        assert_eq!(r.check("write", "a.rs"), (Action::Ask, None));
    }

    #[test]
    fn star_crosses_slashes_and_bare_tool_means_all() {
        let r = Rules::new(vec![Rule { action: Action::Allow, pattern: "read".into() }], None).unwrap();
        assert_eq!(r.check("read", "/etc/passwd").0, Action::Allow);
        let r = Rules::new(vec![Rule { action: Action::Deny, pattern: "write(*.env)".into() }], None).unwrap();
        assert_eq!(r.check("write", "config/prod.env").0, Action::Deny);
    }

    #[test]
    fn rejects_bad_patterns() {
        assert!(Rules::new(vec![Rule { action: Action::Allow, pattern: "bash(".into() }], None).is_err());
        assert!(Rules::from_toml("[[rule]]\naction='maybe'\npattern='x'", None).is_err());
    }

    #[test]
    fn always_patterns() {
        assert_eq!(always_pattern("bash", "cargo test -q"), "bash(cargo *)");
        assert_eq!(always_pattern("write", "src/main.rs"), "write(src/main.rs)");
        assert_eq!(always_pattern("bash", ""), "bash(*)");
    }
}
