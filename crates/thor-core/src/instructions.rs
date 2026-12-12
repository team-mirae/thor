//! Project instructions: `AGENTS.md` (or, failing that, `CLAUDE.md`) files
//! appended to the system prompt.
//!
//! Read, most general first: the user's `~/.config/thor/AGENTS.md`, then one
//! file per directory from the git root down to the working directory. When
//! the working directory is not inside a git repository only its own file is
//! read, so a stray `AGENTS.md` in `~` or `/` is never picked up by accident.

use crate::Dirs;
use std::path::{Path, PathBuf};

/// Most bytes of instructions added to the system prompt.
pub const MAX_BYTES: usize = 32 * 1024;

/// File names tried in each directory, in order of preference.
const NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// An instructions file and its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub path: PathBuf,
    pub text: String,
}

/// The nearest directory at or above `cwd` that contains `.git` (a directory,
/// or a file in a worktree or submodule).
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf)
}

fn read_first(dir: &Path, names: &[&str]) -> Option<File> {
    names.iter().find_map(|n| {
        let path = dir.join(n);
        let text = std::fs::read_to_string(&path).ok()?;
        (!text.trim().is_empty()).then_some(File { path, text })
    })
}

/// The instruction files that apply to `cwd`, most general first.
pub fn discover(cwd: &Path, dirs: &Dirs) -> Vec<File> {
    let mut out = Vec::new();
    if let Some(f) = dirs.config.as_deref().and_then(|c| read_first(c, &["AGENTS.md"])) {
        out.push(f);
    }
    let chain: Vec<&Path> = match git_root(cwd) {
        Some(root) => cwd.ancestors().take_while(|d| d.starts_with(&root)).collect(),
        None => vec![cwd],
    };
    out.extend(chain.into_iter().rev().filter_map(|d| read_first(d, &NAMES)));
    out
}

/// The system prompt section for `files`, at most about [`MAX_BYTES`] of
/// file contents; empty when there are none.
pub fn section(files: &[File]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\n\n# Project instructions\n\
         The user and the project provided these instructions. Follow them; \
         later (more specific) files take precedence over earlier ones.\n",
    );
    let mut left = MAX_BYTES;
    for (i, f) in files.iter().enumerate() {
        if left == 0 {
            let rest: Vec<String> = files[i..].iter().map(|f| f.path.display().to_string()).collect();
            s.push_str(&format!("\n(Instructions limit reached; not included: {}.)\n", rest.join(", ")));
            break;
        }
        let text = crate::truncate(f.text.trim_end(), left);
        left = left.saturating_sub(f.text.trim_end().len());
        s.push_str(&format!("\n<instructions path=\"{}\">\n{}\n</instructions>\n", f.path.display(), text));
    }
    s
}

/// [`discover`] then [`section`].
pub fn load(cwd: &Path, dirs: &Dirs) -> String {
    section(&discover(cwd, dirs))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fresh empty directory under the system temp dir.
    pub(crate) fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "thor-test-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn walks_to_git_root_preferring_agents_md() {
        let t = tmp("instr");
        let repo = t.join("repo");
        let sub = repo.join("a/b");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        put(&t.join("AGENTS.md"), "outside the repo");
        put(&repo.join("AGENTS.md"), "root agents");
        put(&repo.join("CLAUDE.md"), "root claude");
        put(&repo.join("a/CLAUDE.md"), "a claude");
        put(&t.join("cfg/AGENTS.md"), "user");
        let dirs = Dirs { home: Some(t.join("home")), config: Some(t.join("cfg")) };

        let texts: Vec<String> = discover(&sub, &dirs).into_iter().map(|f| f.text).collect();
        assert_eq!(texts, ["user", "root agents", "a claude"]);

        let s = load(&sub, &dirs);
        assert!(s.contains("# Project instructions") && s.contains("<instructions path="), "{s}");
        assert!(!s.contains("outside the repo") && !s.contains("root claude"));
        std::fs::remove_dir_all(&t).ok();
    }

    #[test]
    fn without_git_only_cwd() {
        let t = tmp("nogit");
        let sub = t.join("x");
        put(&t.join("AGENTS.md"), "parent");
        put(&sub.join("CLAUDE.md"), "here");
        let texts: Vec<String> = discover(&sub, &Dirs::none()).into_iter().map(|f| f.text).collect();
        assert_eq!(texts, ["here"]);
        assert_eq!(load(&t.join("missing"), &Dirs::none()), "");
        std::fs::remove_dir_all(&t).ok();
    }

    #[test]
    fn caps_total_size() {
        let big = "x".repeat(MAX_BYTES + 100);
        let files = vec![
            File { path: "/a/AGENTS.md".into(), text: big },
            File { path: "/b/AGENTS.md".into(), text: "small".into() },
        ];
        let s = section(&files);
        assert!(s.len() < MAX_BYTES + 1024, "{}", s.len());
        assert!(s.contains("truncated 100 bytes"));
        assert!(s.contains("not included: /b/AGENTS.md"));
    }
}
