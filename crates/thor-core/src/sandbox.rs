//! OS-level sandbox for the `bash` tool, and a matching check for `write` and `edit`.
//!
//! Commands may read anything and use the network, but may only write inside the
//! session's working directory, the temp directories and any extra paths the
//! operator lists. Backends are swappable: Seatbelt (`sandbox-exec`) on macOS,
//! bubblewrap (`bwrap`) on Linux, or none.

use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// `[sandbox]` in the config file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(default)]
    pub mode: Mode,
    /// Extra directories commands may write to, e.g. `~/.cargo`.
    #[serde(default)]
    pub allow_write: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// The native backend if one is installed, else none.
    #[default]
    Auto,
    None,
    SandboxExec,
    Bwrap,
}

/// The backend in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    None,
    SandboxExec,
    Bwrap,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::None => "none",
            Backend::SandboxExec => "sandbox-exec",
            Backend::Bwrap => "bwrap",
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("sandbox backend `{0}` is not available on this machine")]
pub struct Unavailable(pub &'static str);

/// The active policy. Set once at startup with [`init`].
#[derive(Debug, Clone)]
pub struct Sandbox {
    pub backend: Backend,
    extra: Vec<PathBuf>,
}

static ACTIVE: OnceLock<Sandbox> = OnceLock::new();

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
        || Path::new("/usr/bin").join(bin).is_file()
}

fn native() -> Option<Backend> {
    if cfg!(target_os = "macos") && on_path("sandbox-exec") {
        Some(Backend::SandboxExec)
    } else if cfg!(target_os = "linux") && on_path("bwrap") {
        Some(Backend::Bwrap)
    } else {
        None
    }
}

impl Sandbox {
    pub fn from_config(c: &SandboxConfig) -> Result<Self, Unavailable> {
        let backend = match c.mode {
            Mode::None => Backend::None,
            Mode::Auto => native().unwrap_or(Backend::None),
            Mode::SandboxExec if native() == Some(Backend::SandboxExec) => Backend::SandboxExec,
            Mode::Bwrap if native() == Some(Backend::Bwrap) => Backend::Bwrap,
            Mode::SandboxExec => return Err(Unavailable("sandbox-exec")),
            Mode::Bwrap => return Err(Unavailable("bwrap")),
        };
        let extra = c.allow_write.iter().map(|p| expand(p)).collect();
        Ok(Self { backend, extra })
    }

    /// Directories a session in `cwd` may write to, canonicalised where they exist.
    pub fn writable(&self, cwd: &Path) -> Vec<PathBuf> {
        let mut v = vec![cwd.to_path_buf(), std::env::temp_dir(), "/tmp".into()];
        if cfg!(target_os = "macos") {
            v.push("/private/var/folders".into());
        }
        v.extend(self.extra.iter().cloned());
        let mut out: Vec<PathBuf> = v.into_iter().map(|p| p.canonicalize().unwrap_or(p)).collect();
        out.sort();
        out.dedup();
        out
    }

    /// Whether the `write` and `edit` tools may touch `path`.
    pub fn may_write(&self, cwd: &Path, path: &Path) -> bool {
        if self.backend == Backend::None {
            return true;
        }
        let full = canonical_prefix(path);
        self.writable(cwd).iter().any(|w| full.starts_with(w))
    }

    /// The program and arguments that run `command` with `shell` under this sandbox.
    pub fn wrap(&self, shell: &str, command: &str, cwd: &Path) -> (String, Vec<String>) {
        let plain = || (shell.to_owned(), vec!["-c".to_owned(), command.to_owned()]);
        match self.backend {
            Backend::None => plain(),
            Backend::SandboxExec => {
                let dirs = self.writable(cwd);
                let mut args = Vec::new();
                let mut rules = String::new();
                for (i, d) in dirs.iter().enumerate() {
                    args.push("-D".to_owned());
                    args.push(format!("W{i}={}", d.display()));
                    rules.push_str(&format!(" (subpath (param \"W{i}\"))"));
                }
                let profile = format!(
                    "(version 1)\n(allow default)\n(deny file-write*)\n\
                     (allow file-write*{rules}\n  (literal \"/dev/null\") (literal \"/dev/zero\")\n  \
                     (regex #\"^/dev/(tty|ptmx|fd/|dtrace)\"))\n"
                );
                args.push("-p".to_owned());
                args.push(profile);
                args.extend([shell.to_owned(), "-c".to_owned(), command.to_owned()]);
                ("sandbox-exec".to_owned(), args)
            }
            Backend::Bwrap => {
                let mut args: Vec<String> =
                    ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--die-with-parent"]
                        .map(str::to_owned)
                        .into();
                for d in self.writable(cwd).iter().filter(|d| d.exists()) {
                    let d = d.display().to_string();
                    args.extend(["--bind".to_owned(), d.clone(), d]);
                }
                args.extend(["--chdir".to_owned(), cwd.display().to_string()]);
                args.extend([shell.to_owned(), "-c".to_owned(), command.to_owned()]);
                ("bwrap".to_owned(), args)
            }
        }
    }
}

/// Canonicalise the longest existing ancestor of `p` and re-append the rest,
/// so a file that does not exist yet still resolves symlinks above it.
fn canonical_prefix(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(c) = cur.canonicalize() {
            return rest.into_iter().rev().fold(c, |acc, part| acc.join(part));
        }
        match (cur.file_name().map(|s| s.to_owned()), cur.parent()) {
            (Some(name), Some(parent)) => {
                if name == ".." {
                    return p.to_path_buf();
                }
                rest.push(name);
                cur = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

fn expand(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), crate::home_dir()) {
        (Some(rest), Some(h)) => h.join(rest),
        _ => p.into(),
    }
}

/// Set the sandbox for this process. Later calls are ignored.
pub fn init(s: Sandbox) -> &'static Sandbox {
    let _ = ACTIVE.set(s);
    active()
}

/// The active sandbox; `auto` with no extra paths if [`init`] was never called.
pub fn active() -> &'static Sandbox {
    ACTIVE.get_or_init(|| Sandbox::from_config(&SandboxConfig::default()).expect("auto never fails"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb(backend: Backend) -> Sandbox {
        Sandbox { backend, extra: vec![] }
    }

    #[test]
    fn parses_modes() {
        let c: SandboxConfig = toml::from_str("mode = \"sandbox-exec\"\nallow_write = [\"~/.cargo\"]").unwrap();
        assert_eq!(c.mode, Mode::SandboxExec);
        assert_eq!(SandboxConfig::default().mode, Mode::Auto);
        assert!(toml::from_str::<SandboxConfig>("mode = \"docker\"").is_err());
    }

    #[test]
    fn none_wraps_plainly_and_allows_writes() {
        let s = sb(Backend::None);
        assert_eq!(s.wrap("/bin/sh", "ls", Path::new("/x")), ("/bin/sh".into(), vec!["-c".into(), "ls".into()]));
        assert!(s.may_write(Path::new("/x"), Path::new("/etc/passwd")));
    }

    #[test]
    fn write_check_stays_inside_cwd() {
        let d = std::env::temp_dir().join(format!("thor-sb-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let s = sb(Backend::SandboxExec);
        assert!(s.may_write(&d, &d.join("new/file.rs")));
        assert!(!s.may_write(&d, Path::new("/etc/hosts")));
        assert!(!s.may_write(&d, &d.join("../".repeat(20)).join("etc/hosts")));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn bwrap_binds_cwd() {
        let (prog, args) = sb(Backend::Bwrap).wrap("/bin/sh", "ls", Path::new("/"));
        assert_eq!(prog, "bwrap");
        assert!(args.windows(3).any(|w| w == ["--bind", "/", "/"]));
        assert_eq!(&args[args.len() - 3..], ["/bin/sh", "-c", "ls"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_blocks_writes_outside() {
        let d = std::env::temp_dir().join(format!("thor-sbx-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        let s = sb(Backend::SandboxExec);
        let run = |cmd: &str| {
            let (p, a) = s.wrap("/bin/sh", cmd, &d);
            std::process::Command::new(p).args(a).current_dir(&d).status().unwrap().success()
        };
        assert!(run("echo ok > inside.txt"));
        let home = crate::home_dir().unwrap().join(format!(".thor-sandbox-probe-{}", std::process::id()));
        assert!(!run(&format!("echo no > '{}'", home.display())));
        assert!(!home.exists());
        std::fs::remove_dir_all(d).ok();
    }
}
