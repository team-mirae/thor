//! `fs.read`, `fs.write`, `fs.edit`, `fs.glob`, `fs.grep`. Paths are
//! relative to the session's working directory. Reading is unconfined;
//! writes are limited to the working directory and temp dirs.

use crate::tool::{first_line, CallCx, Confined, Meta, Outcome, Source, Tool};
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const READ_DEFAULT_LINES: usize = 2000;
const LIST_MAX: usize = 500;
const GREP_MAX: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Read,
    Write,
    Edit,
    Glob,
    Grep,
}

pub struct Fs {
    meta: Meta,
    op: Op,
}

/// The five filesystem tools.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    let t = |id: &str, op: Op, description: &str, schema: Value| -> Arc<dyn Tool> {
        let sandbox = if matches!(op, Op::Write | Op::Edit) { Confined::Sandboxed } else { Confined::None };
        Arc::new(Fs { meta: Meta::new(id, description, schema, Source::System).sandbox(sandbox), op })
    };
    vec![
        t(
            "fs.read",
            Op::Read,
            "Read a text file. Returns numbered lines. Use offset/limit for large files.",
            json!({"type":"object","properties":{
                "path":{"type":"string","description":"File path, relative to the working directory or absolute"},
                "offset":{"type":"integer","description":"First line to return, from 1"},
                "limit":{"type":"integer","description":"Number of lines (default 2000)"}
            },"required":["path"]}),
        ),
        t(
            "fs.write",
            Op::Write,
            "Create or overwrite a file with the given content. Creates parent directories.",
            json!({"type":"object","properties":{
                "path":{"type":"string"},"content":{"type":"string"}
            },"required":["path","content"]}),
        ),
        t(
            "fs.edit",
            Op::Edit,
            "Replace old_string with new_string in a file. old_string must occur exactly once unless replace_all is true.",
            json!({"type":"object","properties":{
                "path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},
                "replace_all":{"type":"boolean"}
            },"required":["path","old_string","new_string"]}),
        ),
        t(
            "fs.glob",
            Op::Glob,
            "List files matching a glob such as src/**/*.rs. Respects .gitignore.",
            json!({"type":"object","properties":{
                "pattern":{"type":"string"},"path":{"type":"string","description":"Directory to search (default: working directory)"}
            },"required":["pattern"]}),
        ),
        t(
            "fs.grep",
            Op::Grep,
            "Search file contents with a regular expression. Returns path:line: text. Respects .gitignore.",
            json!({"type":"object","properties":{
                "pattern":{"type":"string","description":"Regular expression"},
                "path":{"type":"string","description":"File or directory (default: working directory)"},
                "glob":{"type":"string","description":"Only search files matching this glob, e.g. *.rs"}
            },"required":["pattern"]}),
        ),
    ]
}

impl Tool for Fs {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        let key = if matches!(self.op, Op::Glob | Op::Grep) { "pattern" } else { "path" };
        input[key].as_str().unwrap_or_default().to_owned()
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let cwd = cx.cwd;
            // `${secret:name}` in what is written becomes the value; the
            // call itself (events, transcript) keeps the reference.
            let mut input = input;
            let key = match self.op {
                Op::Write => Some("content"),
                Op::Edit => Some("new_string"),
                _ => None,
            };
            if let Some(key) = key
                && let Some(text) = input[key].as_str()
            {
                match cx.secrets.fill(cx.session, text, &self.meta.id) {
                    Ok(filled) => input[key] = Value::String(filled),
                    Err(e) => return Outcome::err(e.to_string()),
                }
            }
            let r = match self.op {
                Op::Read => read(&input, cwd).await,
                Op::Write => write(&input, cwd).await,
                Op::Edit => edit(&input, cwd).await,
                Op::Glob | Op::Grep => {
                    let (op, cwd) = (self.op, cwd.to_owned());
                    tokio::task::spawn_blocking(move || if op == Op::Glob { glob(&input, &cwd) } else { grep(&input, &cwd) })
                        .await
                        .unwrap_or_else(|e| Err(Outcome::err(e.to_string())))
                }
            };
            r.unwrap_or_else(|e| e)
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{call_tool, tmp_dir};

    async fn run(id: &str, input: Value, cwd: &Path) -> Outcome {
        let tool = tools().into_iter().find(|t| t.meta().id == id).unwrap();
        call_tool(tool.as_ref(), input, cwd).await
    }

    #[tokio::test]
    async fn write_read_edit_roundtrip() {
        let d = tmp_dir("fs");
        let w = run("fs.write", json!({"path":"src/a.rs","content":"fn a() {}\nfn b() {}\n"}), &d).await;
        assert!(w.ok, "{w:?}");
        let r = run("fs.read", json!({"path":"src/a.rs","offset":2}), &d).await;
        assert_eq!(r.text(), "     2\tfn b() {}\n… showing lines 2–2 of 2\n");
        let e = run("fs.edit", json!({"path":"src/a.rs","old_string":"fn","new_string":"pub fn"}), &d).await;
        assert!(!e.ok && e.text().contains("occurs 2 times"));
        let e = run("fs.edit", json!({"path":"src/a.rs","old_string":"fn","new_string":"pub fn","replace_all":true}), &d).await;
        assert_eq!(e.summary, "2 replacements");
        assert_eq!(std::fs::read_to_string(d.join("src/a.rs")).unwrap(), "pub fn a() {}\npub fn b() {}\n");
        std::fs::remove_dir_all(d).ok();
    }

    #[tokio::test]
    async fn glob_and_grep() {
        let d = tmp_dir("fs");
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/x.rs"), "// TODO one\nok\n").unwrap();
        std::fs::write(d.join("notes.md"), "TODO two\n").unwrap();
        let g = run("fs.glob", json!({"pattern":"**/*.rs"}), &d).await;
        assert_eq!(g.text(), "src/x.rs");
        let g = run("fs.grep", json!({"pattern":"TODO"}), &d).await;
        assert_eq!(g.summary, "2 matches in 2 files");
        let g = run("fs.grep", json!({"pattern":"TODO","glob":"*.rs"}), &d).await;
        assert_eq!(g.text(), "src/x.rs:1: // TODO one");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn subjects_are_paths_and_patterns() {
        let all = tools();
        let get = |id: &str| all.iter().find(|t| t.meta().id == id).unwrap();
        assert_eq!(get("fs.write").subject(&json!({"path": "a.rs", "content": "x"})), "a.rs");
        assert_eq!(get("fs.grep").subject(&json!({"pattern": "TODO", "path": "src"})), "TODO");
        assert_eq!(get("fs.write").always("src/main.rs"), "src/main.rs");
        assert_eq!(get("fs.write").always(""), "*");
        assert_eq!(get("fs.read").meta().name, "fs_read");
        assert_eq!(get("fs.write").meta().sandbox, Confined::Sandboxed);
    }
}
