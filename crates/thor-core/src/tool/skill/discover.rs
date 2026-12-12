//! Where skills are found. Project folders (`.claude/skills`, `.thor/skills`,
//! `.codex/skills`, `.agents/skills`) come before the user's
//! (`~/.claude/skills`, `~/.config/thor/skills`, `~/.codex/skills`,
//! `~/.agents/skills`); when two skills share a name the earlier one wins.

use super::format;
use crate::tool::Network;
use crate::Dirs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The directory holding `SKILL.md`.
    pub dir: PathBuf,
    /// It came with the project (the working directory), not from the user's
    /// own folders. Its `allowed-tools` need the user's approval first.
    pub project: bool,
    /// `allowed-tools` as permission patterns; entries for tools thor does
    /// not have are left out.
    pub allowed: Vec<String>,
    pub network: Network,
    /// `sandboxed` or `user`, when the skill says which shell it needs.
    pub shell: Option<String>,
    /// The skill's courier manifest, when it brings routes.
    pub courier: Option<PathBuf>,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub problems: Vec<String>,
}

/// Directories searched for `*/SKILL.md`, highest precedence first, each
/// with whether it belongs to the project.
pub fn roots(cwd: &Path, dirs: &Dirs) -> Vec<(PathBuf, bool)> {
    let mut r: Vec<(PathBuf, bool)> =
        [".claude/skills", ".thor/skills", ".codex/skills", ".agents/skills"].iter().map(|d| (cwd.join(d), true)).collect();
    r.extend(dirs.home.as_ref().map(|h| (h.join(".claude/skills"), false)));
    r.extend(dirs.config.as_ref().map(|c| (c.join("skills"), false)));
    r.extend(dirs.home.as_ref().map(|h| (h.join(".codex/skills"), false)));
    r.extend(dirs.home.as_ref().map(|h| (h.join(".agents/skills"), false)));
    r
}

/// Read the skill in `dir`, if it holds a `SKILL.md`.
pub fn read(dir: &Path, project: bool) -> Option<Skill> {
    let text = std::fs::read_to_string(dir.join("SKILL.md")).ok()?;
    let (front, _) = format::parse(&text);
    let fallback = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut problems = front.problems.clone();
    let mut allowed = Vec::new();
    for entry in &front.allowed_tools {
        match format::allowed_pattern(entry, front.shell.as_deref()) {
            Some(p) => allowed.push(p),
            None => problems.push(format!("allowed-tools: thor has no tool `{entry}`")),
        }
    }
    Some(Skill {
        name: front.name.unwrap_or(fallback),
        description: front.description,
        dir: dir.to_owned(),
        project,
        allowed,
        network: front.network.unwrap_or(Network::None),
        shell: front.shell,
        courier: front.courier.map(|c| dir.join(c)),
        license: front.license,
        compatibility: front.compatibility,
        problems,
    })
}

/// All skills visible from `cwd`, sorted by name.
pub fn discover(cwd: &Path, dirs: &Dirs) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    for (root, project) in roots(cwd, dirs) {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        let mut found: Vec<Skill> = entries.flatten().filter_map(|e| read(&e.path(), project)).collect();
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
