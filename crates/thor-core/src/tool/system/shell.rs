//! `shell.sandboxed` and `shell.user`: run a command in the working
//! directory. The first runs inside the OS sandbox (Seatbelt / bubblewrap),
//! where writes are limited to the working directory and temp dirs; the
//! second runs as the user, unconfined. They are separate tools so the
//! trade-off shows in the permission prompt and each has its own rules.

use crate::tool::{CallCx, Confined, Meta, Outcome, Source, Tool};
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_MS: u64 = 120_000;
const MAX_MS: u64 = 600_000;

pub struct Shell {
    meta: Meta,
    /// Run as the user, outside the sandbox.
    user: bool,
}

pub fn tools() -> Vec<Arc<dyn Tool>> {
    let schema = json!({"type":"object","properties":{
        "command":{"type":"string"},
        "timeout_ms":{"type":"integer","description":"Default 120000, max 600000"},
        "secrets":{"type":"array","items":{"type":"string"},"description":"Names of session secrets to put in the command's environment: `name` arrives as $THOR_SECRET_NAME (upper case, - as _). Never write a secret's value in the command."}
    },"required":["command"]});
    let sandbox = crate::sandbox::active();
    let confined = if sandbox.backend != crate::sandbox::Backend::None {
        "It runs inside the OS sandbox: it can write only to the working directory and temp dirs."
    } else {
        "The OS sandbox is off on this machine, so it runs unrestricted."
    };
    vec![
        Arc::new(Shell {
            meta: Meta::new(
                "shell.sandboxed",
                format!("Run a shell command in the working directory and return its output and exit code. {confined}"),
                schema.clone(),
                Source::System,
            )
            .sandbox(Confined::Sandboxed),
            user: false,
        }),
        Arc::new(Shell {
            meta: Meta::new(
                "shell.user",
                "Run a shell command in the working directory as the user, outside the sandbox: it can touch anything \
                 the user can. Use it only when the sandboxed shell cannot do the job (package managers, docker, files \
                 outside the project). Returns output and exit code.",
                schema,
                Source::System,
            )
            .sandbox(Confined::User),
            user: true,
        }),
    ]
}

impl Tool for Shell {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        input["command"].as_str().unwrap_or_default().to_owned()
    }

    /// The command's first word: `cargo test -q` saves `cargo *`.
    fn always(&self, subject: &str) -> String {
        match subject.split_whitespace().next() {
            Some(w) if !w.contains(['*', '?', '[', '{', ')']) => format!("{w} *"),
            _ => "*".into(),
        }
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let names: Vec<String> =
                input["secrets"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_owned)).collect();
            let values = match cx.secrets.take(cx.session, &names, &self.meta.id) {
                Ok(v) => v,
                Err(e) => return Outcome::err(e.to_string()),
            };
            let env: Vec<(String, String)> =
                names.iter().map(|n| crate::tool::secret::env_name(n)).zip(values).collect();
            run(&input, cx.cwd, self.user, &env).await.unwrap_or_else(|e| e)
        })
    }
}

/// Run `input.command`. `env` is added to the command's environment.
pub async fn run(input: &Value, cwd: &Path, user: bool, env: &[(String, String)]) -> Result<Outcome, Outcome> {
    let command = input["command"].as_str().ok_or_else(|| Outcome::err("missing string argument `command`"))?;
    let ms = input["timeout_ms"].as_u64().unwrap_or(DEFAULT_MS).clamp(1, MAX_MS);
    let shell = if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
    let (program, args) = if user {
        (shell.to_owned(), vec!["-c".to_owned(), command.to_owned()])
    } else {
        crate::sandbox::active().wrap(shell, command, cwd)
    };
    let child = tokio::process::Command::new(&program)
        .args(&args)
        .envs(env.iter().map(|(k, v)| (k, v)))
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
    Ok(Outcome { ok: code == Some(0), summary, content: vec![crate::tool::Content::Text(body)] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{call_tool, tmp_dir};

    #[tokio::test]
    async fn reports_exit_and_timeout_in_both_shells() {
        let d = tmp_dir("shell");
        for tool in tools() {
            let b = call_tool(tool.as_ref(), json!({"command":"echo hi; echo oops >&2; exit 3"}), &d).await;
            assert!(!b.ok);
            assert_eq!(b.summary, "exit 3");
            assert_eq!(b.text(), "hi\noops\n\n(exit 3)");
            let b = call_tool(tool.as_ref(), json!({"command":"sleep 5","timeout_ms":100}), &d).await;
            assert!(b.summary.starts_with("timed out"), "{b:?}");
        }
        std::fs::remove_dir_all(d).ok();
    }

    #[tokio::test]
    async fn env_reaches_the_command_but_not_its_text() {
        let d = tmp_dir("shell");
        let env = [("THOR_SECRET_API_KEY".to_owned(), "s3cr3t-value".to_owned())];
        let o = run(&json!({"command": "printf %s \"$THOR_SECRET_API_KEY\" | wc -c"}), &d, true, &env).await.unwrap();
        assert!(o.text().trim_start().starts_with("12"), "{o:?}");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn always_allow_saves_the_first_word() {
        let all = tools();
        let (sandboxed, user) = (&all[0], &all[1]);
        assert_eq!(sandboxed.meta().id, "shell.sandboxed");
        assert_eq!((user.meta().id.as_str(), user.meta().sandbox), ("shell.user", Confined::User));
        assert_eq!(sandboxed.subject(&json!({"command": "cargo test -q"})), "cargo test -q");
        assert_eq!(sandboxed.always("cargo test -q"), "cargo *");
        assert_eq!(sandboxed.always(""), "*");
    }
}
