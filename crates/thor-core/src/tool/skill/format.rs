//! The Agent Skills format (agentskills.io), as used by Claude and by
//! ChatGPT/Codex: a folder with a `SKILL.md` whose YAML front matter gives
//! `name` and `description`, and optionally `license`, `compatibility`,
//! `metadata` and `allowed-tools`. thor's own settings live under
//! `metadata.thor`, so the file stays valid everywhere else:
//!
//! ```yaml
//! ---
//! name: release-notes
//! description: Draft release notes from merged PRs.
//! allowed-tools: fs.read fs.write courier.github.*
//! metadata:
//!   thor:
//!     network: internet
//!     shell: sandboxed          # or user, if a script needs the real environment
//!     courier: courier.toml     # routes this skill brings
//! ---
//! ```

use crate::tool::Network;
use serde_json::{Map, Value};

/// Front matter of a `SKILL.md`, as far as thor uses it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Front {
    pub name: Option<String>,
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    /// `allowed-tools`, one entry per tool as written.
    pub allowed_tools: Vec<String>,
    /// `metadata.thor.network`.
    pub network: Option<Network>,
    /// `metadata.thor.shell`: `sandboxed` or `user`.
    pub shell: Option<String>,
    /// `metadata.thor.courier`: a courier manifest, relative to the skill.
    pub courier: Option<String>,
    /// Things that are wrong but do not stop the skill from loading.
    pub problems: Vec<String>,
}

/// Split a document into its front matter (as text) and its body. Without
/// front matter the whole text is the body.
pub fn split(text: &str) -> (&str, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix("---").filter(|r| r.starts_with('\n') || r.starts_with("\r\n")) else {
        return ("", text);
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    if let Some(body) = rest.strip_prefix("---") {
        // Empty front matter.
        return ("", body.split_once('\n').map_or("", |(_, b)| b));
    }
    match rest.find("\n---") {
        Some(i) => {
            let after = &rest[i + 4..];
            (&rest[..i], after.split_once('\n').map_or("", |(_, b)| b))
        }
        None => ("", text),
    }
}

fn unquote(v: &str) -> &str {
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return &v[1..v.len() - 1];
        }
    }
    v
}

/// A scalar: quotes removed, an inline `[a, b]` list split, a trailing
/// comment (` # …`) dropped from an unquoted value.
fn scalar(v: &str) -> Value {
    let v = v.trim();
    if v.starts_with(['"', '\'']) {
        return unquote(v).into();
    }
    let v = v.split(" #").next().unwrap_or(v).trim();
    if let Some(inner) = v.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        return inner.split(',').map(|s| unquote(s.trim())).filter(|s| !s.is_empty()).map(Value::from).collect();
    }
    v.into()
}

/// Read the subset of YAML that front matter uses: nested maps by
/// indentation, `- item` lists, `>` and `|` block scalars, quoted and plain
/// values. Anything fancier is read as plain text.
pub fn yaml(head: &str) -> Value {
    let lines: Vec<(usize, &str)> = head
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .map(|l| (l.len() - l.trim_start().len(), l.trim()))
        .collect();
    let mut i = 0;
    block(&lines, &mut i, lines.first().map_or(0, |l| l.0))
}

fn block(lines: &[(usize, &str)], i: &mut usize, indent: usize) -> Value {
    if lines.get(*i).is_some_and(|l| l.1 == "-" || l.1.starts_with("- ")) {
        let mut items = Vec::new();
        while let Some(&(ind, text)) = lines.get(*i) {
            if ind != indent || !(text == "-" || text.starts_with("- ")) {
                break;
            }
            *i += 1;
            items.push(scalar(text[1..].trim()));
        }
        return Value::Array(items);
    }
    let mut map = Map::new();
    while let Some(&(ind, text)) = lines.get(*i) {
        if ind != indent {
            if ind > indent {
                // A stray deeper line: skip it.
                *i += 1;
                continue;
            }
            break;
        }
        *i += 1;
        let Some((key, rest)) = text.split_once(':') else { continue };
        let (key, rest) = (unquote(key.trim()).to_owned(), rest.trim());
        let deeper = lines.get(*i).is_some_and(|l| l.0 > indent);
        let value = if matches!(rest, ">" | "|" | ">-" | "|-" | ">+" | "|+") {
            let mut parts = Vec::new();
            while let Some(&(ind, text)) = lines.get(*i) {
                if ind <= indent {
                    break;
                }
                parts.push(text);
                *i += 1;
            }
            parts.join(if rest.starts_with('|') { "\n" } else { " " }).into()
        } else if rest.is_empty() && deeper {
            let next = lines[*i].0;
            block(lines, i, next)
        } else if deeper && !lines[*i].1.contains(": ") && !lines[*i].1.ends_with(':') && !lines[*i].1.starts_with("- ") {
            // A plain value continued on indented lines.
            let mut parts = vec![unquote(rest).to_owned()];
            while let Some(&(ind, text)) = lines.get(*i) {
                if ind <= indent {
                    break;
                }
                parts.push(text.to_owned());
                *i += 1;
            }
            parts.join(" ").into()
        } else {
            scalar(rest)
        };
        map.insert(key, value);
    }
    Value::Object(map)
}

/// Entries of an `allowed-tools` value: a YAML list, or one string with
/// tools separated by spaces or commas (`Read Grep Bash(git status:*)`).
fn tool_list(v: &Value) -> Vec<String> {
    match v {
        Value::Array(items) => items.iter().filter_map(|i| i.as_str()).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect(),
        Value::String(s) => {
            let (mut out, mut cur, mut depth) = (Vec::new(), String::new(), 0usize);
            for c in s.chars() {
                match c {
                    '(' => {
                        depth += 1;
                        cur.push(c);
                    }
                    ')' => {
                        depth = depth.saturating_sub(1);
                        cur.push(c);
                    }
                    ' ' | ',' | '\t' if depth == 0 => {
                        if !cur.is_empty() {
                            out.push(std::mem::take(&mut cur));
                        }
                    }
                    _ => cur.push(c),
                }
            }
            if !cur.is_empty() {
                out.push(cur);
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Parse a `SKILL.md`: its front matter and its body.
pub fn parse(text: &str) -> (Front, &str) {
    let (head, body) = split(text);
    let y = yaml(head);
    let s = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let thor = &y["metadata"]["thor"];
    let mut front = Front {
        name: s(&y["name"]),
        description: s(&y["description"]).unwrap_or_default(),
        license: s(&y["license"]),
        compatibility: s(&y["compatibility"]),
        allowed_tools: tool_list(&y["allowed-tools"]),
        courier: s(&thor["courier"]),
        ..Default::default()
    };
    if let Some(n) = s(&thor["network"]) {
        front.network = Network::parse(&n);
        if front.network.is_none() {
            front.problems.push(format!("metadata.thor.network: `{n}` is not none, lan or internet"));
        }
    }
    if let Some(sh) = s(&thor["shell"]) {
        if matches!(sh.as_str(), "sandboxed" | "user") {
            front.shell = Some(sh);
        } else {
            front.problems.push(format!("metadata.thor.shell: `{sh}` is not sandboxed or user"));
        }
    }
    (front, body)
}

/// One `allowed-tools` entry as a permission pattern in thor's grammar, or
/// None for a tool thor does not have. Entries may be thor ids
/// (`fs.read`, `courier.github.*`) or Claude Code names (`Read`,
/// `Bash(git status:*)`); `shell` says which shell `Bash` means.
pub fn allowed_pattern(entry: &str, shell: Option<&str>) -> Option<String> {
    let entry = entry.trim();
    let (tool, arg) = match entry.split_once('(') {
        Some((t, rest)) if rest.ends_with(')') => (t.trim(), Some(rest[..rest.len() - 1].trim())),
        Some(_) => return None,
        None => (entry, None),
    };
    let glob = arg.filter(|a| !a.is_empty()).unwrap_or("*");
    let id = match tool {
        "Read" => "fs.read",
        "Write" => "fs.write",
        "Edit" | "MultiEdit" => "fs.edit",
        "Glob" | "LS" => "fs.glob",
        "Grep" => "fs.grep",
        "Task" | "Agent" => "agent.task",
        "Bash" => {
            // Claude Code writes prefixes as `git status:*`.
            let glob = glob.strip_suffix(":*").map(|p| format!("{p} *")).unwrap_or_else(|| glob.to_owned());
            let id = if shell == Some("user") { "shell.user" } else { "shell.sandboxed" };
            return Some(format!("{id}({glob})"));
        }
        _ => {
            let p = crate::tool::policy::migrate(entry);
            let known = ["fs.", "shell.", "mcp.", "skill.", "courier.", "secret.", "agent."];
            return known.iter().any(|k| p.starts_with(k)).then_some(p);
        }
    };
    Some(format!("{id}({glob})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splits_front_matter_from_the_body() {
        assert_eq!(split("---\nname: pdf\n---\n# Body\n"), ("name: pdf", "# Body\n"));
        assert_eq!(split("---\r\nname: x\r\n---\r\nbody"), ("name: x\r", "body"));
        assert_eq!(split("no front matter"), ("", "no front matter"));
        assert_eq!(split("---\nnever closed"), ("", "---\nnever closed"));
        assert_eq!(split("---\n---\nbody"), ("", "body"));
    }

    #[test]
    fn reads_nested_maps_lists_and_block_scalars() {
        let y = yaml(
            "name: release-notes\ndescription: \"Draft notes: from PRs\"\nallowed-tools:\n  - Read\n  - Bash(git log:*)\n\
             metadata:\n  author: me\n  thor:\n    network: internet\n    shell: user   # needs brew\n\
             long: >\n  line one\n  line two\nkeep: |\n  a\n  b\ntags: [x, \"y z\"]\n# a comment\nplain: one\n  two\n",
        );
        assert_eq!(y["name"], "release-notes");
        assert_eq!(y["description"], "Draft notes: from PRs");
        assert_eq!(y["allowed-tools"], json!(["Read", "Bash(git log:*)"]));
        assert_eq!(y["metadata"]["thor"], json!({"network": "internet", "shell": "user"}));
        assert_eq!(y["metadata"]["author"], "me");
        assert_eq!(y["long"], "line one line two");
        assert_eq!(y["keep"], "a\nb");
        assert_eq!(y["tags"], json!(["x", "y z"]));
        assert_eq!(y["plain"], "one two");
    }

    #[test]
    fn parses_a_skill_with_thor_metadata() {
        let (f, body) = parse(
            "---\nname: release-notes\ndescription: Draft release notes.\nlicense: MIT\n\
             allowed-tools: fs.read fs.write courier.github.*, Bash(git log:*)\n\
             metadata:\n  thor:\n    network: internet\n    shell: sandboxed\n    courier: courier.toml\n---\nDo it.\n",
        );
        assert_eq!(f.name.as_deref(), Some("release-notes"));
        assert_eq!(f.description, "Draft release notes.");
        assert_eq!(f.license.as_deref(), Some("MIT"));
        assert_eq!(f.allowed_tools, ["fs.read", "fs.write", "courier.github.*", "Bash(git log:*)"]);
        assert_eq!((f.network, f.shell.as_deref(), f.courier.as_deref()), (Some(Network::Internet), Some("sandboxed"), Some("courier.toml")));
        assert_eq!(body, "Do it.\n");
        assert!(f.problems.is_empty());
        let (f, _) = parse("---\nname: x\nmetadata:\n  thor:\n    network: wifi\n    shell: root\n---\n");
        assert_eq!(f.problems.len(), 2);
        let (f, body) = parse("just text");
        assert_eq!((f.name, body), (None, "just text"));
    }

    #[test]
    fn allowed_tools_become_permission_patterns() {
        for (entry, want) in [
            ("Read", Some("fs.read(*)")),
            ("Write(docs/*)", Some("fs.write(docs/*)")),
            ("Bash", Some("shell.sandboxed(*)")),
            ("Bash(git status:*)", Some("shell.sandboxed(git status *)")),
            ("Bash(npm test)", Some("shell.sandboxed(npm test)")),
            ("fs.read", Some("fs.read")),
            ("courier.github.*", Some("courier.github.*")),
            ("mcp__github__get_issue", Some("mcp.github.get_issue(*)")),
            ("bash(cargo *)", Some("shell.sandboxed(cargo *)")),
            ("WebFetch", None),
            ("Bash(unclosed", None),
        ] {
            assert_eq!(allowed_pattern(entry, None).as_deref(), want, "{entry}");
        }
        assert_eq!(allowed_pattern("Bash(brew:*)", Some("user")).as_deref(), Some("shell.user(brew *)"));
    }
}
