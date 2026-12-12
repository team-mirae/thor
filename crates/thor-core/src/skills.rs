//! Skills in the agentskills.io / Claude Code format: a directory holding a
//! `SKILL.md` whose YAML front matter gives a `name` and a `description`.
//!
//! Skills are listed (name and description only) in the system prompt; the
//! model loads one with the read-only `skill` tool, which returns the body of
//! `SKILL.md` and the skill's directory so bundled files can be read.

use crate::provider::ToolSpec;
use crate::tools::Outcome;
use crate::Dirs;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Longest description listed in the system prompt, in characters.
const DESCRIPTION_MAX: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The directory holding `SKILL.md`.
    pub dir: PathBuf,
}

/// Directories searched for `*/SKILL.md`, highest precedence first.
pub fn roots(cwd: &Path, dirs: &Dirs) -> Vec<PathBuf> {
    let mut r = vec![cwd.join(".claude/skills"), cwd.join(".thor/skills")];
    r.extend(dirs.home.as_ref().map(|h| h.join(".claude/skills")));
    r.extend(dirs.config.as_ref().map(|c| c.join("skills")));
    r
}

/// Split a document into its front matter `key: value` pairs and its body.
/// Handles plain, quoted and indented-continuation (`>`/`|`) values; anything
/// fancier is read as plain text. Without front matter the whole text is the
/// body.
pub fn parse_front_matter(text: &str) -> (Vec<(String, String)>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix("---").filter(|r| r.starts_with('\n') || r.starts_with("\r\n")) else {
        return (Vec::new(), text);
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    let (head, body) = match rest.find("\n---") {
        Some(i) => {
            let after = &rest[i + 4..];
            let body = after.split_once('\n').map_or("", |(_, b)| b);
            (&rest[..i], body)
        }
        None => return (Vec::new(), text),
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    for line in head.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        if indented {
            // Continuation of the previous value (block scalars, nested maps).
            if let Some((_, v)) = pairs.last_mut() {
                if !v.is_empty() {
                    v.push(' ');
                }
                v.push_str(line.trim());
            }
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        let v = if matches!(v, ">" | "|" | ">-" | "|-") { "" } else { v };
        pairs.push((k.trim().to_owned(), unquote(v).to_owned()));
    }
    (pairs, body)
}

fn unquote(v: &str) -> &str {
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return &v[1..v.len() - 1];
        }
    }
    v
}

fn get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
}

/// All skills visible from `cwd`, sorted by name. When two share a name the
/// one from the earlier root (project before user) wins.
pub fn discover(cwd: &Path, dirs: &Dirs) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    for root in roots(cwd, dirs) {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        let mut found: Vec<Skill> = entries
            .flatten()
            .filter_map(|e| {
                let dir = e.path();
                let text = std::fs::read_to_string(dir.join("SKILL.md")).ok()?;
                let (pairs, _) = parse_front_matter(&text);
                let fallback = e.file_name().to_string_lossy().into_owned();
                let name = get(&pairs, "name").unwrap_or(&fallback).to_owned();
                let description = get(&pairs, "description").unwrap_or_default().to_owned();
                Some(Skill { name, description, dir })
            })
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        for s in found {
            if !out.iter().any(|o| o.name == s.name) {
                out.push(s);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The system prompt section listing `skills`; empty when there are none.
pub fn section(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\n\n# Skills\n\
         Skills are packaged instructions for particular tasks. When a task matches a \
         skill's description, call the `skill` tool with its name before starting, then \
         follow what it says.\n",
    );
    for k in skills {
        let d: String = k.description.chars().take(DESCRIPTION_MAX).collect();
        s.push_str(&format!("- {}: {}\n", k.name, d.trim()));
    }
    s
}

/// The `skill` tool, offered only when at least one skill exists.
pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "skill",
        description: "Load a skill listed in the system prompt by name. Returns its instructions and the \
                      directory holding any files it refers to.",
        schema: json!({"type":"object","properties":{
            "name":{"type":"string","description":"Skill name as listed"}
        },"required":["name"]}),
    }
}

/// Run the `skill` tool.
pub fn run(input: &Value, cwd: &Path, dirs: &Dirs) -> Outcome {
    let Some(name) = input["name"].as_str() else {
        return Outcome { ok: false, summary: "missing string argument `name`".into(), output: "missing string argument `name`".into() };
    };
    let skills = discover(cwd, dirs);
    let Some(skill) = skills.iter().find(|s| s.name == name) else {
        let known: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        let msg = format!("no skill named `{name}`; available: {}", if known.is_empty() { "none".into() } else { known.join(", ") });
        return Outcome { ok: false, summary: format!("no skill `{name}`"), output: msg };
    };
    match std::fs::read_to_string(skill.dir.join("SKILL.md")) {
        Ok(text) => {
            let (_, body) = parse_front_matter(&text);
            Outcome {
                ok: true,
                summary: format!("loaded skill {name}"),
                output: crate::truncate(
                    &format!("Skill directory: {}\n\n{}", skill.dir.display(), body.trim()),
                    crate::tools::MODEL_OUTPUT_MAX,
                ),
            }
        }
        Err(e) => Outcome { ok: false, summary: format!("{name}: {e}"), output: format!("{}: {e}", skill.dir.display()) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instructions::tests::tmp;

    fn put(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn parses_front_matter() {
        let (kv, body) = parse_front_matter("---\nname: pdf\ndescription: \"Work with PDFs: fill, merge\"\n---\n# Body\n");
        assert_eq!(get(&kv, "name"), Some("pdf"));
        assert_eq!(get(&kv, "description"), Some("Work with PDFs: fill, merge"));
        assert_eq!(body, "# Body\n");

        let (kv, body) = parse_front_matter("---\r\nname: x\r\ndescription: >\r\n  line one\r\n  line two\r\n---\r\nbody");
        assert_eq!(get(&kv, "description"), Some("line one line two"));
        assert_eq!(body, "body");

        let (kv, body) = parse_front_matter("no front matter");
        assert!(kv.is_empty());
        assert_eq!(body, "no front matter");
    }

    #[test]
    fn discovers_with_project_precedence_and_runs() {
        let t = tmp("skills");
        let cwd = t.join("proj");
        let dirs = Dirs { home: Some(t.join("home")), config: Some(t.join("cfg")) };
        put(&cwd.join(".claude/skills/a/SKILL.md"), "---\nname: alpha\ndescription: project alpha\n---\nDo alpha.\n");
        put(&cwd.join(".thor/skills/b/SKILL.md"), "---\ndescription: no name given\n---\nB body\n");
        put(&t.join("home/.claude/skills/a2/SKILL.md"), "---\nname: alpha\ndescription: user alpha\n---\nshadowed\n");
        put(&t.join("cfg/skills/g/SKILL.md"), "---\nname: gamma\ndescription: user gamma\n---\nG\n");
        std::fs::create_dir_all(t.join("cfg/skills/empty")).unwrap();

        let s = discover(&cwd, &dirs);
        let names: Vec<(&str, &str)> = s.iter().map(|k| (k.name.as_str(), k.description.as_str())).collect();
        assert_eq!(names, [("alpha", "project alpha"), ("b", "no name given"), ("gamma", "user gamma")]);

        let sec = section(&s);
        assert!(sec.contains("- alpha: project alpha\n") && sec.contains("`skill` tool"), "{sec}");
        assert_eq!(section(&[]), "");

        let o = run(&json!({"name":"alpha"}), &cwd, &dirs);
        assert!(o.ok, "{o:?}");
        assert!(o.output.contains("Do alpha.") && !o.output.contains("description:"), "{}", o.output);
        assert!(o.output.contains(&cwd.join(".claude/skills/a").display().to_string()));
        let o = run(&json!({"name":"nope"}), &cwd, &dirs);
        assert!(!o.ok && o.output.contains("alpha, b, gamma"), "{}", o.output);
        std::fs::remove_dir_all(&t).ok();
    }
}
