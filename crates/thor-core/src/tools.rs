//! The tools the agent can call: read, write, edit, glob, grep and bash.
//! Paths are relative to the session's working directory.

use crate::provider::ToolSpec;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a tool call produced. `output` goes back to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub summary: String,
    pub output: String,
}

impl Outcome {
    fn ok(summary: impl Into<String>, output: impl Into<String>) -> Self {
        Self { ok: true, summary: summary.into(), output: output.into() }
    }
    fn err(msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self { ok: false, summary: first_line(&msg), output: msg }
    }
}

fn first_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or_default();
    if l.chars().count() > 120 {
        format!("{}…", l.chars().take(119).collect::<String>())
    } else {
        l.to_owned()
    }
}

/// Most bytes of tool output sent back to the model.
pub const MODEL_OUTPUT_MAX: usize = 30_000;
const READ_DEFAULT_LINES: usize = 2000;
const LIST_MAX: usize = 500;
const GREP_MAX: usize = 200;
const BASH_DEFAULT_MS: u64 = 120_000;
const BASH_MAX_MS: u64 = 600_000;

pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read",
            description: "Read a text file. Returns numbered lines. Use offset/limit for large files.",
            schema: json!({"type":"object","properties":{
                "path":{"type":"string","description":"File path, relative to the working directory or absolute"},
                "offset":{"type":"integer","description":"First line to return, from 1"},
                "limit":{"type":"integer","description":"Number of lines (default 2000)"}
            },"required":["path"]}),
        },
        ToolSpec {
            name: "write",
            description: "Create or overwrite a file with the given content. Creates parent directories.",
            schema: json!({"type":"object","properties":{
                "path":{"type":"string"},"content":{"type":"string"}
            },"required":["path","content"]}),
        },
        ToolSpec {
            name: "edit",
            description: "Replace old_string with new_string in a file. old_string must occur exactly once unless replace_all is true.",
            schema: json!({"type":"object","properties":{
                "path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},
                "replace_all":{"type":"boolean"}
            },"required":["path","old_string","new_string"]}),
        },
        ToolSpec {
            name: "glob",
            description: "List files matching a glob such as src/**/*.rs. Respects .gitignore.",
            schema: json!({"type":"object","properties":{
                "pattern":{"type":"string"},"path":{"type":"string","description":"Directory to search (default: working directory)"}
            },"required":["pattern"]}),
        },
        ToolSpec {
            name: "grep",
            description: "Search file contents with a regular expression. Returns path:line: text. Respects .gitignore.",
            schema: json!({"type":"object","properties":{
                "pattern":{"type":"string","description":"Regular expression"},
                "path":{"type":"string","description":"File or directory (default: working directory)"},
                "glob":{"type":"string","description":"Only search files matching this glob, e.g. *.rs"}
            },"required":["pattern"]}),
        },
        ToolSpec {
            name: "bash",
            description: "Run a shell command in the working directory and return its output and exit code.",
            schema: json!({"type":"object","properties":{
                "command":{"type":"string"},
                "timeout_ms":{"type":"integer","description":"Default 120000, max 600000"}
            },"required":["command"]}),
        },
    ]
}

/// One-line description of a call, shown in tool rows.
pub fn call_summary(tool: &str, input: &Value) -> String {
    let s = crate::permissions::subject(tool, input);
    if s.is_empty() {
        tool.to_owned()
    } else {
        first_line(&s)
    }
}

fn check_writable(cwd: &Path, full: &Path, shown: &str) -> Result<(), Outcome> {
    if crate::sandbox::active().may_write(cwd, full) {
        Ok(())
    } else {
        Err(Outcome::err(format!("{shown}: outside the sandbox; writes are limited to the working directory and temp")))
    }
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str, Outcome> {
    input[key].as_str().ok_or_else(|| Outcome::err(format!("missing string argument `{key}`")))
}

pub async fn run(tool: &str, input: &Value, cwd: &Path) -> Outcome {
    let r = match tool {
        "read" => read(input, cwd).await,
        "write" => write(input, cwd).await,
        "edit" => edit(input, cwd).await,
        "glob" | "grep" => {
            let (tool, input, cwd) = (tool.to_owned(), input.clone(), cwd.to_owned());
            tokio::task::spawn_blocking(move || if tool == "glob" { glob(&input, &cwd) } else { grep(&input, &cwd) })
                .await
                .unwrap_or_else(|e| Err(Outcome::err(e.to_string())))
        }
        "bash" => bash(input, cwd).await,
        _ => Err(Outcome::err(format!("unknown tool `{tool}`"))),
    };
    let mut o = r.unwrap_or_else(|e| e);
    o.output = crate::truncate(&o.output, MODEL_OUTPUT_MAX);
    o
}

async fn read(input: &Value, cwd: &Path) -> Result<Outcome, Outcome> {
    let path = str_arg(input, "path")?;
    let bytes = tokio::fs::read(resolve(cwd, path)).await.map_err(|e| Outcome::err(format!("{path}: {e}")))?;
    let text = String::from_utf8(bytes).map_err(|_| Outcome::err(format!("{path}: not a UTF-8 text file")))?;
    let offset = input["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = input["limit"].as_u64().map(|n| n as usize).unwrap_or(READ_DEFAULT_LINES);
    let total = text.lines().count();
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        out.push_str(&format!("{:>6}\t{line}\n", i + 1));
    }
    let shown = total.saturating_sub(offset - 1).min(limit);
    if shown < total {
        out.push_str(&format!("… showing lines {}–{} of {total}\n", offset, offset + shown.saturating_sub(1)));
    }
    Ok(Outcome::ok(format!("{shown} lines"), out))
}

async fn write(input: &Value, cwd: &Path) -> Result<Outcome, Outcome> {
    let path = str_arg(input, "path")?;
    let content = str_arg(input, "content")?;
    let full = resolve(cwd, path);
    check_writable(cwd, &full, path)?;
    if let Some(dir) = full.parent() {
        tokio::fs::create_dir_all(dir).await.map_err(|e| Outcome::err(format!("{path}: {e}")))?;
    }
    tokio::fs::write(&full, content).await.map_err(|e| Outcome::err(format!("{path}: {e}")))?;
    Ok(Outcome::ok(format!("wrote {} bytes", content.len()), format!("Wrote {path}")))
}

async fn edit(input: &Value, cwd: &Path) -> Result<Outcome, Outcome> {
    let path = str_arg(input, "path")?;
    let old = str_arg(input, "old_string")?;
    let new = str_arg(input, "new_string")?;
    let all = input["replace_all"].as_bool().unwrap_or(false);
    if old.is_empty() {
        return Err(Outcome::err("old_string must not be empty; use write to create a file"));
    }
    let full = resolve(cwd, path);
    check_writable(cwd, &full, path)?;
    let text = tokio::fs::read_to_string(&full).await.map_err(|e| Outcome::err(format!("{path}: {e}")))?;
    let n = text.matches(old).count();
    let updated = match (n, all) {
        (0, _) => return Err(Outcome::err(format!("{path}: old_string not found"))),
        (1, _) | (_, true) => text.replace(old, new),
        _ => {
            return Err(Outcome::err(format!(
                "{path}: old_string occurs {n} times; add context to make it unique or set replace_all"
            )))
        }
    };
    tokio::fs::write(&full, updated).await.map_err(|e| Outcome::err(format!("{path}: {e}")))?;
    let s = if n == 1 { "1 replacement".to_owned() } else { format!("{n} replacements") };
    Ok(Outcome::ok(s.clone(), format!("Edited {path}: {s}")))
}

fn walker(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root).hidden(false).filter_entry(|e| e.file_name() != ".git").build()
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned()
}

fn glob(input: &Value, cwd: &Path) -> Result<Outcome, Outcome> {
    let pattern = str_arg(input, "pattern")?;
    let root = input["path"].as_str().map(|p| resolve(cwd, p)).unwrap_or_else(|| cwd.to_owned());
    let m = globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| Outcome::err(format!("bad glob: {e}")))?
        .compile_matcher();
    let mut hits = Vec::new();
    for e in walker(&root).flatten() {
        if e.file_type().is_some_and(|t| t.is_file()) {
            let r = rel(&root, e.path());
            if m.is_match(&r) || (!pattern.contains('/') && m.is_match(e.file_name())) {
                hits.push(r);
            }
        }
    }
    hits.sort();
    let n = hits.len();
    hits.truncate(LIST_MAX);
    let mut out = hits.join("\n");
    if n > LIST_MAX {
        out.push_str(&format!("\n… {} more", n - LIST_MAX));
    }
    Ok(Outcome::ok(format!("{n} files"), if n == 0 { "No files matched".into() } else { out }))
}

fn grep(input: &Value, cwd: &Path) -> Result<Outcome, Outcome> {
    let pattern = str_arg(input, "pattern")?;
    let re = regex::Regex::new(pattern).map_err(|e| Outcome::err(format!("bad regex: {e}")))?;
    let root = input["path"].as_str().map(|p| resolve(cwd, p)).unwrap_or_else(|| cwd.to_owned());
    let filter = match input["glob"].as_str() {
        Some(g) => Some(globset::Glob::new(g).map_err(|e| Outcome::err(format!("bad glob: {e}")))?.compile_matcher()),
        None => None,
    };
    let base = if root.is_file() { root.parent().unwrap_or(cwd).to_owned() } else { root.clone() };
    let (mut lines, mut files, mut total) = (Vec::new(), 0usize, 0usize);
    for e in walker(&root).flatten() {
        if !e.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Some(f) = &filter {
            if !f.is_match(e.file_name()) && !f.is_match(rel(&base, e.path())) {
                continue;
            }
        }
        let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
        let mut hit = false;
        for (i, l) in text.lines().enumerate() {
            if re.is_match(l) {
                hit = true;
                total += 1;
                if lines.len() < GREP_MAX {
                    lines.push(format!("{}:{}: {}", rel(&base, e.path()), i + 1, first_line(l.trim_end())));
                }
            }
        }
        files += hit as usize;
    }
    let mut out = lines.join("\n");
    if total > GREP_MAX {
        out.push_str(&format!("\n… {} more matches", total - GREP_MAX));
    }
    Ok(Outcome::ok(
        format!("{total} matches in {files} files"),
        if total == 0 { "No matches".into() } else { out },
    ))
}

async fn bash(input: &Value, cwd: &Path) -> Result<Outcome, Outcome> {
    let command = str_arg(input, "command")?;
    let ms = input["timeout_ms"].as_u64().unwrap_or(BASH_DEFAULT_MS).clamp(1, BASH_MAX_MS);
    let shell = if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
    let (program, args) = crate::sandbox::active().wrap(shell, command, cwd);
    let child = tokio::process::Command::new(&program)
        .args(&args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(Duration::from_millis(ms), child).await {
        Err(_) => return Err(Outcome::err(format!("timed out after {} s", ms / 1000))),
        Ok(Err(e)) => return Err(Outcome::err(format!("could not start {program}: {e}"))),
        Ok(Ok(o)) => o,
    };
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err);
    }
    let code = out.status.code();
    let summary = match code {
        Some(c) => format!("exit {c}"),
        None => "killed by signal".into(),
    };
    let body = if text.is_empty() { format!("({summary}, no output)") } else { format!("{text}\n({summary})") };
    Ok(Outcome { ok: code == Some(0), summary, output: body })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("thor-tools-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(d.join("src")).unwrap();
        d
    }

    /// Unique per call: macOS clocks tick in microseconds, so a timestamp
    /// alone collides between tests running in parallel.
    fn rand_suffix() -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        format!("{nanos}-{}", N.fetch_add(1, Ordering::Relaxed))
    }

    #[tokio::test]
    async fn write_read_edit_roundtrip() {
        let d = tmp();
        let w = run("write", &json!({"path":"src/a.rs","content":"fn a() {}\nfn b() {}\n"}), &d).await;
        assert!(w.ok, "{w:?}");
        let r = run("read", &json!({"path":"src/a.rs","offset":2}), &d).await;
        assert_eq!(r.output, "     2\tfn b() {}\n… showing lines 2–2 of 2\n");
        let e = run("edit", &json!({"path":"src/a.rs","old_string":"fn","new_string":"pub fn"}), &d).await;
        assert!(!e.ok && e.output.contains("occurs 2 times"));
        let e = run("edit", &json!({"path":"src/a.rs","old_string":"fn","new_string":"pub fn","replace_all":true}), &d).await;
        assert_eq!(e.summary, "2 replacements");
        assert_eq!(std::fs::read_to_string(d.join("src/a.rs")).unwrap(), "pub fn a() {}\npub fn b() {}\n");
        std::fs::remove_dir_all(d).ok();
    }

    #[tokio::test]
    async fn glob_and_grep() {
        let d = tmp();
        std::fs::write(d.join("src/x.rs"), "// TODO one\nok\n").unwrap();
        std::fs::write(d.join("notes.md"), "TODO two\n").unwrap();
        let g = run("glob", &json!({"pattern":"**/*.rs"}), &d).await;
        assert_eq!(g.output, "src/x.rs");
        let g = run("grep", &json!({"pattern":"TODO"}), &d).await;
        assert_eq!(g.summary, "2 matches in 2 files");
        let g = run("grep", &json!({"pattern":"TODO","glob":"*.rs"}), &d).await;
        assert_eq!(g.output, "src/x.rs:1: // TODO one");
        std::fs::remove_dir_all(d).ok();
    }

    #[tokio::test]
    async fn bash_reports_exit_and_timeout() {
        let d = tmp();
        let b = run("bash", &json!({"command":"echo hi; echo oops >&2; exit 3"}), &d).await;
        assert!(!b.ok);
        assert_eq!(b.summary, "exit 3");
        assert_eq!(b.output, "hi\noops\n\n(exit 3)");
        let b = run("bash", &json!({"command":"sleep 5","timeout_ms":100}), &d).await;
        assert!(b.summary.starts_with("timed out"));
        std::fs::remove_dir_all(d).ok();
    }
}
