//! The `skill` source: Agent Skills (agentskills.io), unchanged. A skill is
//! a folder with a `SKILL.md` and optional `scripts/`, `references/` and
//! `assets/`; Claude and ChatGPT/Codex skills drop in as they are.
//!
//! Each skill is a tool, `skill.<name>`: the model sees its name and
//! description, and calling it returns `SKILL.md` and the folder, whose
//! files it then reads with `fs.read` and runs with the shell. With more
//! than [`TOOLS_MAX`] skills the model gets one `skill` tool that takes a
//! name instead, and the skills are listed in the system prompt.
//!
//! `allowed-tools` is honoured: those tools are pre-approved while the skill
//! is active (from the call that loads it to the end of the turn), and
//! nothing else is. A skill that came with the project needs the user's
//! approval for that first, like a project `.mcp.json`.

pub mod discover;
pub mod format;

pub use discover::{discover, roots, Skill};

use crate::tool::{CallCx, Confined, Meta, Outcome, Source, State, Tool};
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

/// Longest description shown to the model, in characters.
const DESCRIPTION_MAX: usize = 1024;
/// Most skills offered as tools of their own.
pub const TOOLS_MAX: usize = 40;
/// Id and name of the tool that loads a skill by name.
pub const LOADER: &str = "skill";

/// The id of a skill's tool: `skill.<name>`, the name reduced to characters
/// ids allow.
pub fn tool_id(name: &str) -> String {
    let n: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    format!("skill.{n}")
}

/// What loading a skill pre-approves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub skill: String,
    /// Permission patterns from `allowed-tools`.
    pub patterns: Vec<String>,
    /// The skill came with the project: ask before honouring it.
    pub project: bool,
    /// The `SKILL.md` the grant was read from.
    pub file: PathBuf,
}

pub struct SkillTool {
    meta: Meta,
    skill: Skill,
    listed: bool,
}

impl SkillTool {
    fn new(skill: Skill, listed: bool, offline: bool) -> Self {
        let description: String = skill.description.chars().take(DESCRIPTION_MAX).collect();
        let description = if description.trim().is_empty() {
            format!("Load the `{}` skill: packaged instructions for a task.", skill.name)
        } else {
            format!("Skill: {} Call this before starting such a task; it returns the instructions to follow.", description.trim())
        };
        let state = if offline && skill.network != crate::tool::Network::None {
            State::Offline("no network".into())
        } else {
            State::Ready
        };
        let meta = Meta::new(tool_id(&skill.name), description, json!({"type": "object", "properties": {}}), Source::Skill)
            .network(skill.network)
            .sandbox(Confined::None)
            .provenance(skill.dir.display().to_string())
            .state(state);
        Self { meta, skill, listed }
    }

    pub fn grant(&self) -> Option<Grant> {
        (!self.skill.allowed.is_empty()).then(|| Grant {
            skill: self.skill.name.clone(),
            patterns: self.skill.allowed.clone(),
            project: self.skill.project,
            file: self.skill.dir.join("SKILL.md"),
        })
    }

    fn load(&self) -> Outcome {
        let s = &self.skill;
        match std::fs::read_to_string(s.dir.join("SKILL.md")) {
            Ok(text) => {
                let (_, body) = format::parse(&text);
                let mut out = format!("Skill directory: {}\n", s.dir.display());
                if let Some(sh) = &s.shell {
                    out.push_str(&format!("Run this skill's scripts with the shell.{sh} tool.\n"));
                }
                if !s.allowed.is_empty() {
                    out.push_str(&format!("Tools this skill asks to use without a prompt: {}\n", s.allowed.join(", ")));
                }
                out.push_str(&format!("\n{}", body.trim()));
                Outcome::ok(format!("loaded skill {}", s.name), out)
            }
            Err(e) => Outcome::failed(format!("{}: {e}", s.name), format!("{}: {e}", s.dir.display())),
        }
    }
}

impl Tool for SkillTool {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn summary(&self, _: &Value) -> String {
        self.skill.name.clone()
    }

    fn listed(&self) -> bool {
        self.listed
    }

    fn grant(&self) -> Option<Grant> {
        SkillTool::grant(self)
    }

    fn call<'a>(&'a self, _: &'a mut CallCx<'_>, _: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move { self.load() })
    }
}

/// Loads a skill by name. Offered to the model only when there are too many
/// skills for a tool each; always there for sessions that used it before.
/// The registry sends a call with a known name on to that skill's own tool,
/// so this only ever answers for a name nobody has.
struct Loader {
    meta: Meta,
    names: Vec<String>,
    listed: bool,
}

impl Tool for Loader {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        input["name"].as_str().unwrap_or_default().to_owned()
    }

    fn listed(&self) -> bool {
        self.listed
    }

    fn call<'a>(&'a self, _: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let Some(name) = input["name"].as_str() else { return Outcome::err("missing string argument `name`") };
            let known = if self.names.is_empty() { "none".into() } else { self.names.join(", ") };
            Outcome::failed(format!("no skill `{name}`"), format!("no skill named `{name}`; available: {known}"))
        })
    }
}

/// The tools for `skills`: one each, plus the by-name loader.
pub fn tools(skills: &[Skill], offline: bool) -> Vec<Arc<dyn Tool>> {
    let each = skills.len() <= TOOLS_MAX;
    let mut out: Vec<Arc<dyn Tool>> =
        skills.iter().map(|s| Arc::new(SkillTool::new(s.clone(), each, offline)) as Arc<dyn Tool>).collect();
    if !skills.is_empty() {
        out.push(Arc::new(Loader {
            meta: Meta::new(
                LOADER,
                "Load a skill listed in the system prompt by name. Returns its instructions and the directory holding \
                 any files it refers to.",
                json!({"type":"object","properties":{
                    "name":{"type":"string","description":"Skill name as listed"}
                },"required":["name"]}),
                Source::Skill,
            ),
            names: skills.iter().map(|s| s.name.clone()).collect(),
            listed: !each,
        }));
    }
    out
}

/// The system prompt section about `skills`; empty when there are none.
pub fn section(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    if skills.len() <= TOOLS_MAX {
        return "\n\n# Skills\n\
                Skills are packaged instructions for particular tasks; each `skill_…` tool loads one. When a task \
                matches a skill's description, call that tool before starting, then follow what it says.\n"
            .to_owned();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{call_tool, tmp_dir};
    use crate::tool::{Network, Registry};
    use crate::Dirs;
    use std::path::Path;

    fn put(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[tokio::test]
    async fn discovers_with_project_precedence_and_loads() {
        let t = tmp_dir("skills");
        let cwd = t.join("proj");
        let dirs = Dirs { home: Some(t.join("home")), config: Some(t.join("cfg")) };
        put(&cwd.join(".claude/skills/a/SKILL.md"), "---\nname: alpha\ndescription: project alpha\n---\nDo alpha.\n");
        put(&cwd.join(".thor/skills/b/SKILL.md"), "---\ndescription: no name given\n---\nB body\n");
        put(&cwd.join(".codex/skills/c/SKILL.md"), "---\nname: codex-one\ndescription: from codex\n---\nC\n");
        put(&t.join("home/.claude/skills/a2/SKILL.md"), "---\nname: alpha\ndescription: user alpha\n---\nshadowed\n");
        put(
            &t.join("cfg/skills/g/SKILL.md"),
            "---\nname: gamma\ndescription: user gamma\nallowed-tools: Read Bash(git log:*) WebFetch\n\
             metadata:\n  thor:\n    network: internet\n    shell: user\n---\nG\n",
        );
        std::fs::create_dir_all(t.join("cfg/skills/empty")).unwrap();

        let s = discover(&cwd, &dirs);
        let names: Vec<(&str, &str, bool)> = s.iter().map(|k| (k.name.as_str(), k.description.as_str(), k.project)).collect();
        assert_eq!(
            names,
            [("alpha", "project alpha", true), ("b", "no name given", true), ("codex-one", "from codex", true), ("gamma", "user gamma", false)]
        );
        let gamma = &s[3];
        assert_eq!(gamma.allowed, ["fs.read(*)", "shell.user(git log *)"]);
        assert_eq!((gamma.network, gamma.shell.as_deref()), (Network::Internet, Some("user")));
        assert_eq!(gamma.problems, ["allowed-tools: thor has no tool `WebFetch`"]);

        let mut r = Registry::new();
        for tool in tools(&s, false) {
            r.add(tool);
        }
        let listed: Vec<String> = r.specs().into_iter().map(|t| t.name).collect();
        assert_eq!(listed, ["skill_alpha", "skill_b", "skill_codex-one", "skill_gamma"], "one tool per skill; the loader is hidden");
        assert!(section(&s).contains("`skill_…` tool"));
        assert_eq!(section(&[]), "");

        let alpha = r.get("skill.alpha").unwrap();
        let o = call_tool(alpha.as_ref(), json!({}), &cwd).await;
        assert!(o.ok && o.text().contains("Do alpha.") && !o.text().contains("description:"), "{o:?}");
        assert!(o.text().contains(&cwd.join(".claude/skills/a").display().to_string()));
        assert_eq!(alpha.grant(), None);
        let g = r.get("skill_gamma").unwrap();
        let o = call_tool(g.as_ref(), json!({}), &cwd).await;
        assert!(o.text().contains("shell.user tool") && o.text().contains("fs.read(*), shell.user(git log *)"), "{}", o.text());
        let grant = g.grant().unwrap();
        assert_eq!((grant.skill.as_str(), grant.project), ("gamma", false));
        // Sessions from before skills were tools still load them by name.
        assert_eq!(r.resolve("skill", &json!({"name": "alpha"})).unwrap().meta().id, "skill.alpha");
        let unknown = r.resolve("skill", &json!({"name": "nope"})).unwrap();
        let o = call_tool(unknown.as_ref(), json!({"name": "nope"}), &cwd).await;
        assert!(!o.ok && o.text().contains("alpha, b, codex-one, gamma"), "{}", o.text());
        // Offline, a skill that needs the network says so.
        let off = tools(&s, true);
        assert_eq!(off[3].meta().state, State::Offline("no network".into()));
        assert_eq!(off[0].meta().state, State::Ready);
        std::fs::remove_dir_all(&t).ok();
    }

    #[test]
    fn many_skills_share_one_loader_tool() {
        let skills: Vec<Skill> = (0..TOOLS_MAX + 1)
            .map(|i| Skill {
                name: format!("s{i:02}"),
                description: format!("skill number {i}"),
                dir: PathBuf::from("/nowhere"),
                project: false,
                allowed: vec![],
                network: Network::None,
                shell: None,
                courier: None,
                license: None,
                compatibility: None,
                problems: vec![],
            })
            .collect();
        let mut r = Registry::new();
        for tool in tools(&skills, false) {
            r.add(tool);
        }
        let listed: Vec<String> = r.specs().into_iter().map(|t| t.name).collect();
        assert_eq!(listed, ["skill"]);
        assert!(section(&skills).contains("- s07: skill number 7\n") && section(&skills).contains("`skill` tool"));
        assert_eq!(r.resolve("skill", &json!({"name": "s07"})).unwrap().meta().id, "skill.s07");
        assert_eq!(tool_id("My Skill!"), "skill.My-Skill-");
    }
}
