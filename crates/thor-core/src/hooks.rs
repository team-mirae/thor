//! Hooks in the Claude Code `settings.json` format: shell commands run at
//! points in the agent loop, which can block what is about to happen.
//!
//! ```json
//! {"hooks": {"PreToolUse": [
//!   {"matcher": "Bash|Write", "hooks": [{"type": "command", "command": "./check.sh", "timeout": 30}]}
//! ]}}
//! ```
//!
//! Each command runs via `sh -c` in the working directory with a JSON object
//! on stdin (`session_id`, `cwd`, `hook_event_name`, plus `tool_name`,
//! `tool_input`, `tool_response`, `prompt` or `stop_hook_active` as the event
//! has them). Exit 0 continues; exit 2 blocks, with stderr as the reason; any
//! other exit code is logged and ignored. A JSON object on stdout with
//! `"decision": "block"` (or `hookSpecificOutput.permissionDecision: "deny"`)
//! also blocks, and `hookSpecificOutput.additionalContext` adds context.
//!
//! Tool names are matched both as thor names (`bash`) and as their Claude
//! Code names (`Bash`), so existing Claude hook configurations work; the
//! hook receives the Claude name in `tool_name`.

use crate::Dirs;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Timeout for a hook command that does not set one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Most bytes of hook output carried into the conversation.
const OUTPUT_MAX: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    Stop,
}

impl Event {
    pub fn name(self) -> &'static str {
        match self {
            Event::PreToolUse => "PreToolUse",
            Event::PostToolUse => "PostToolUse",
            Event::UserPromptSubmit => "UserPromptSubmit",
            Event::Stop => "Stop",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [Event::PreToolUse, Event::PostToolUse, Event::UserPromptSubmit, Event::Stop].into_iter().find(|e| e.name() == s)
    }

    fn has_tool(self) -> bool {
        matches!(self, Event::PreToolUse | Event::PostToolUse)
    }
}

/// The Claude Code name of a thor tool, for matchers and `tool_name`.
pub fn claude_tool_name(tool: &str) -> &str {
    match tool {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "glob" => "Glob",
        "grep" => "Grep",
        "bash" => "Bash",
        "skill" => "Skill",
        other => other,
    }
}

#[derive(Debug, Clone)]
enum Matcher {
    All,
    Regex(regex::Regex),
    Literal(String),
}

impl Matcher {
    fn new(m: &str) -> Self {
        let m = m.trim();
        if m.is_empty() || m == "*" {
            return Matcher::All;
        }
        match regex::Regex::new(&format!("^(?:{m})$")) {
            Ok(r) => Matcher::Regex(r),
            Err(_) => Matcher::Literal(m.to_owned()),
        }
    }

    fn matches(&self, tool: &str) -> bool {
        let names = [tool, claude_tool_name(tool)];
        match self {
            Matcher::All => true,
            Matcher::Regex(r) => names.iter().any(|n| r.is_match(n)),
            Matcher::Literal(l) => names.contains(&l.as_str()),
        }
    }
}

#[derive(Debug, Clone)]
struct Hook {
    event: Event,
    matcher: Matcher,
    /// The matcher as written, to drop duplicates across settings files.
    matcher_src: String,
    command: String,
    timeout: Duration,
}

/// The hooks configured for a working directory.
#[derive(Debug, Clone, Default)]
pub struct Hooks {
    hooks: Vec<Hook>,
}

/// What running the hooks for one event decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Set when a hook blocked; the reason goes to the model (or the user).
    pub blocked: Option<String>,
    /// Extra context from hooks (plain stdout of `UserPromptSubmit` hooks, or
    /// `additionalContext`).
    pub context: String,
}

/// Where a hook runs: the session and its working directory.
#[derive(Debug, Clone, Copy)]
pub struct Ctx<'a> {
    pub session_id: &'a str,
    pub cwd: &'a Path,
}

/// Settings files read for hooks, in order.
pub fn settings_files(cwd: &Path, dirs: &Dirs) -> Vec<PathBuf> {
    let mut f = vec![
        cwd.join(".claude/settings.json"),
        cwd.join(".claude/settings.local.json"),
        cwd.join(".thor/settings.json"),
    ];
    f.extend(dirs.home.as_ref().map(|h| h.join(".claude/settings.json")));
    f.extend(dirs.config.as_ref().map(|c| c.join("settings.json")));
    f
}

impl Hooks {
    /// Hooks from every settings file that exists. Unreadable or invalid
    /// files are reported on stderr and skipped.
    pub fn load(cwd: &Path, dirs: &Dirs) -> Self {
        let mut out = Self::default();
        for path in settings_files(cwd, dirs) {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            match serde_json::from_str::<Value>(&text) {
                Ok(v) => out.extend(Self::from_settings(&v)),
                Err(e) => eprintln!("thor: ignoring hooks in {}: {e}", path.display()),
            }
        }
        out
    }

    /// Hooks from a parsed `settings.json`. Unknown events and hook types
    /// other than `command` are ignored.
    pub fn from_settings(settings: &Value) -> Self {
        let mut hooks = Vec::new();
        let Some(events) = settings["hooks"].as_object() else { return Self { hooks } };
        for (name, groups) in events {
            let Some(event) = Event::parse(name) else { continue };
            for g in groups.as_array().into_iter().flatten() {
                let matcher_src = if event.has_tool() { g["matcher"].as_str().unwrap_or_default() } else { "" };
                for h in g["hooks"].as_array().into_iter().flatten() {
                    let (Some("command"), Some(command)) = (h["type"].as_str(), h["command"].as_str()) else { continue };
                    let timeout = h["timeout"]
                        .as_f64()
                        .filter(|t| *t > 0.0)
                        .map_or(DEFAULT_TIMEOUT, |t| Duration::from_secs_f64(t.min(86_400.0)));
                    hooks.push(Hook {
                        event,
                        matcher: Matcher::new(matcher_src),
                        matcher_src: matcher_src.to_owned(),
                        command: command.to_owned(),
                        timeout,
                    });
                }
            }
        }
        Self { hooks }
    }

    fn extend(&mut self, other: Self) {
        for h in other.hooks {
            let dup = self.hooks.iter().any(|o| o.event == h.event && o.matcher_src == h.matcher_src && o.command == h.command);
            if !dup {
                self.hooks.push(h);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    fn matching(&self, event: Event, tool: Option<&str>) -> Vec<&Hook> {
        self.hooks
            .iter()
            .filter(|h| h.event == event && tool.is_none_or(|t| h.matcher.matches(t)))
            .collect()
    }

    /// Before the user's prompt is sent. `blocked` rejects the prompt;
    /// `context` is added to it.
    pub async fn user_prompt_submit(&self, ctx: Ctx<'_>, prompt: &str) -> Outcome {
        self.fire(Event::UserPromptSubmit, None, ctx, json!({"prompt": prompt})).await
    }

    /// Before a tool call (and before its permission check). `blocked`
    /// denies the call.
    pub async fn pre_tool_use(&self, ctx: Ctx<'_>, tool: &str, input: &Value) -> Outcome {
        let extra = json!({"tool_name": claude_tool_name(tool), "tool_input": tool_input(tool, input, ctx.cwd)});
        self.fire(Event::PreToolUse, Some(tool), ctx, extra).await
    }

    /// After a tool call ran. `blocked` is feedback for the model.
    pub async fn post_tool_use(&self, ctx: Ctx<'_>, tool: &str, input: &Value, ok: bool, output: &str) -> Outcome {
        let extra = json!({
            "tool_name": claude_tool_name(tool),
            "tool_input": tool_input(tool, input, ctx.cwd),
            "tool_response": {"success": ok, "output": output},
        });
        self.fire(Event::PostToolUse, Some(tool), ctx, extra).await
    }

    /// When the model has finished its turn. `blocked` means keep going,
    /// with the reason as the next user message.
    pub async fn stop(&self, ctx: Ctx<'_>, stop_hook_active: bool) -> Outcome {
        self.fire(Event::Stop, None, ctx, json!({"stop_hook_active": stop_hook_active})).await
    }

    async fn fire(&self, event: Event, tool: Option<&str>, ctx: Ctx<'_>, extra: Value) -> Outcome {
        let hooks = self.matching(event, tool);
        if hooks.is_empty() {
            return Outcome::default();
        }
        let mut input = Map::new();
        input.insert("session_id".into(), ctx.session_id.into());
        input.insert("cwd".into(), ctx.cwd.display().to_string().into());
        input.insert("hook_event_name".into(), event.name().into());
        if let Value::Object(m) = extra {
            input.extend(m);
        }
        let stdin = Value::Object(input).to_string();

        let mut out = Outcome::default();
        let mut reasons = Vec::new();
        let mut context = Vec::new();
        for h in hooks {
            let r = run_command(h, &stdin, ctx.cwd).await;
            match r {
                Ok((0, stdout, _)) => {
                    let stdout = stdout.trim();
                    match serde_json::from_str::<Value>(stdout).ok().filter(Value::is_object) {
                        Some(v) => {
                            let specific = &v["hookSpecificOutput"];
                            let deny = v["decision"] == "block"
                                || specific["permissionDecision"] == "deny"
                                || v["continue"] == false;
                            if deny {
                                let reason = [&v["reason"], &specific["permissionDecisionReason"], &v["stopReason"]]
                                    .into_iter()
                                    .find_map(|r| r.as_str())
                                    .unwrap_or("blocked by hook");
                                reasons.push(reason.to_owned());
                            }
                            if let Some(c) = specific["additionalContext"].as_str() {
                                context.push(c.to_owned());
                            }
                        }
                        None if event == Event::UserPromptSubmit && !stdout.is_empty() => context.push(stdout.to_owned()),
                        None => {}
                    }
                }
                Ok((2, _, stderr)) => {
                    let s = stderr.trim();
                    reasons.push(if s.is_empty() { format!("blocked by hook `{}`", h.command) } else { s.to_owned() });
                }
                Ok((code, _, stderr)) => {
                    eprintln!("thor: {} hook `{}` exited {code}: {}", event.name(), h.command, stderr.trim());
                }
                Err(e) => eprintln!("thor: {} hook `{}`: {e}", event.name(), h.command),
            }
        }
        if !reasons.is_empty() {
            out.blocked = Some(crate::truncate(&reasons.join("\n"), OUTPUT_MAX));
        }
        out.context = crate::truncate(&context.join("\n"), OUTPUT_MAX);
        out
    }
}

/// The tool input as hooks see it: thor's own fields, plus Claude Code's
/// `file_path` (absolute) where thor uses `path`.
fn tool_input(tool: &str, input: &Value, cwd: &Path) -> Value {
    let mut v = input.clone();
    if matches!(tool, "read" | "write" | "edit")
        && let (Some(m), Some(p)) = (v.as_object_mut(), input["path"].as_str())
    {
        m.insert("file_path".into(), cwd.join(p).display().to_string().into());
    }
    v
}

/// Run one hook command; returns its exit code (-1 if killed by a signal),
/// stdout and stderr.
async fn run_command(h: &Hook, stdin: &str, cwd: &Path) -> Result<(i32, String, String), String> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(&h.command)
        .current_dir(cwd)
        .env("CLAUDE_PROJECT_DIR", cwd)
        .env("THOR_PROJECT_DIR", cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut pipe) = child.stdin.take() {
        let data = stdin.as_bytes().to_vec();
        // A hook that never reads stdin must not stall us; ignore EPIPE.
        tokio::spawn(async move {
            let _ = pipe.write_all(&data).await;
        });
    }
    match tokio::time::timeout(h.timeout, child.wait_with_output()).await {
        Err(_) => Err(format!("timed out after {}s", h.timeout.as_secs_f64())),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(o)) => Ok((
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instructions::tests::tmp;

    fn hooks(event: &str, matcher: &str, command: &str) -> Hooks {
        Hooks::from_settings(&json!({"hooks": {event: [{"matcher": matcher, "hooks": [{"type":"command","command":command}]}]}}))
    }

    fn ctx(cwd: &Path) -> Ctx<'_> {
        Ctx { session_id: "s1", cwd }
    }

    #[test]
    fn matchers() {
        assert!(Matcher::new("").matches("bash") && Matcher::new("*").matches("x"));
        assert!(Matcher::new("Bash").matches("bash"));
        assert!(Matcher::new("bash").matches("bash"));
        assert!(Matcher::new("Edit|Write").matches("write"));
        assert!(!Matcher::new("Edit|Write").matches("bash"));
        assert!(!Matcher::new("Read").matches("thread"), "anchored");
        assert!(Matcher::new("mcp__.*").matches("mcp__git__status"));
        assert!(Matcher::new("(").matches("("), "invalid regex is literal");
    }

    #[test]
    fn loads_and_dedupes_settings_files() {
        let t = tmp("hooks-load");
        let cwd = t.join("proj");
        let dirs = Dirs { home: Some(t.join("home")), config: Some(t.join("cfg")) };
        let s = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"true"},{"type":"prompt","prompt":"x"}]}],
                     "Stop":[{"hooks":[{"type":"command","command":"true","timeout":5}]}],
                     "Unknown":[{"hooks":[{"type":"command","command":"true"}]}]}}"#;
        for p in [cwd.join(".claude/settings.json"), t.join("home/.claude/settings.json")] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, s).unwrap();
        }
        std::fs::create_dir_all(cwd.join(".thor")).unwrap();
        std::fs::write(cwd.join(".thor/settings.json"), "not json").unwrap();
        let h = Hooks::load(&cwd, &dirs);
        assert_eq!(h.hooks.len(), 2);
        assert_eq!(h.matching(Event::PreToolUse, Some("bash")).len(), 1);
        assert_eq!(h.matching(Event::PreToolUse, Some("read")).len(), 0);
        assert_eq!(h.hooks[1].timeout, Duration::from_secs(5));
        assert!(Hooks::load(&t.join("none"), &Dirs::none()).is_empty());
        std::fs::remove_dir_all(&t).ok();
    }

    #[tokio::test]
    async fn exit_codes_and_json() {
        let t = tmp("hooks-run");
        // Exit 2 blocks with stderr; the hook sees Claude names and file_path.
        let h = hooks("PreToolUse", "Write", r#"input=$(cat); case "$input" in *'"tool_name":"Write"'*) ;; *) exit 0;; esac; case "$input" in *'"file_path":"/'*) echo "no writes" >&2; exit 2;; esac"#);
        let o = h.pre_tool_use(ctx(&t), "write", &json!({"path":"a.txt","content":"x"})).await;
        assert_eq!(o.blocked.as_deref(), Some("no writes"));
        let o = h.pre_tool_use(ctx(&t), "bash", &json!({"command":"ls"})).await;
        assert_eq!(o, Outcome::default());

        // JSON decision on stdout.
        let h = hooks("PreToolUse", "", r#"echo '{"decision":"block","reason":"json says no"}'"#);
        let o = h.pre_tool_use(ctx(&t), "bash", &json!({"command":"ls"})).await;
        assert_eq!(o.blocked.as_deref(), Some("json says no"));
        let h = hooks("PreToolUse", "", r#"echo '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"nope"}}'"#);
        assert_eq!(h.pre_tool_use(ctx(&t), "bash", &json!({})).await.blocked.as_deref(), Some("nope"));

        // Other exit codes do not block.
        let h = hooks("PreToolUse", "", "echo oops >&2; exit 1");
        assert_eq!(h.pre_tool_use(ctx(&t), "bash", &json!({})).await.blocked, None);

        // UserPromptSubmit stdout is context; the prompt is on stdin.
        let h = hooks("UserPromptSubmit", "", r#"grep -q '"prompt":"hello"' && echo "it is Tuesday""#);
        let o = h.user_prompt_submit(ctx(&t), "hello").await;
        assert_eq!((o.blocked, o.context.as_str()), (None, "it is Tuesday"));

        // Stop sees stop_hook_active.
        let h = hooks("Stop", "", r#"grep -q '"stop_hook_active":false' && { echo "run the tests" >&2; exit 2; }; exit 0"#);
        assert_eq!(h.stop(ctx(&t), false).await.blocked.as_deref(), Some("run the tests"));
        assert_eq!(h.stop(ctx(&t), true).await.blocked, None);

        // Timeouts are logged, not blocking.
        let h = Hooks::from_settings(&json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":"sleep 5","timeout":0.2}]}]}}));
        assert_eq!(h.stop(ctx(&t), false).await, Outcome::default());
        std::fs::remove_dir_all(&t).ok();
    }
}
