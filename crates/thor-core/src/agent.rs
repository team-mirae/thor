//! The agent loop: send the history to the endpoint, run the tools it asks
//! for (subject to permission rules), and repeat until it stops.

use crate::config::Endpoint;
use crate::events::{Decision, EventKind, StopReason};
use crate::permissions::{self, Action, Rule, Rules};
use crate::provider::{self, Block, Message, Role, Usage};
use futures::future::BoxFuture;
use std::path::PathBuf;

/// Most model calls in one user turn.
pub const MAX_TURNS: usize = 50;
/// Most bytes of tool output carried in a `tool_result` event.
pub const EVENT_OUTPUT_MAX: usize = 8 * 1024;
/// Most times Stop hooks can keep one user turn going.
pub const STOP_HOOK_MAX: usize = 3;

/// A permission question for the user.
#[derive(Debug, Clone)]
pub struct Ask {
    pub request_id: String,
    pub tool: String,
    pub summary: String,
    pub always_pattern: String,
}

/// Where the agent sends events and asks permission questions. The CLI
/// prints and prompts; the daemon stores, broadcasts and waits for a client.
pub trait Host: Send {
    fn emit(&mut self, ev: EventKind);
    fn ask(&mut self, ask: Ask) -> BoxFuture<'_, Decision>;
    /// Hold a call defense found UNSAFE for `secs`, then let it run unless
    /// the user decides otherwise. The default just waits.
    fn hold(&mut self, ask: Ask, secs: u64) -> BoxFuture<'_, Decision> {
        let _ = ask;
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            Decision::AllowOnce
        })
    }
}

pub struct Agent {
    pub http: reqwest::Client,
    pub endpoint: Endpoint,
    pub cwd: PathBuf,
    pub rules: Rules,
    pub history: Vec<Message>,
    /// Session totals.
    pub usage: Usage,
    /// Passed to hooks as `session_id`.
    pub session_id: String,
    /// Where user-level instructions, skills and hooks are read from.
    pub dirs: crate::Dirs,
    /// Reloaded from the settings files at the start of each turn.
    hooks: crate::hooks::Hooks,
    /// MCP servers whose tools (`mcp__<server>__<tool>`) the model may call.
    pub mcp: Option<std::sync::Arc<crate::mcp::McpClients>>,
    /// How older history is condensed when the context fills up.
    pub compaction: crate::compact::Compaction,
    /// Offer the `task` tool. False for subagents, so they cannot nest.
    pub subagents: bool,
    /// Typed-model checks of tool calls; None turns defense off.
    pub defense: Option<crate::defense::DefenseConfig>,
    /// The latest user message, for defense's `user_request`.
    pub(crate) last_request: String,
    /// The latest tool output, for defense's injection question.
    pub(crate) last_output: String,
    pub(crate) next_request: u64,
}

pub fn system_prompt(cwd: &std::path::Path) -> String {
    format!(
        "You are thor, a coding agent working in the user's terminal.\n\
         Working directory: {}\nPlatform: {} {}\nToday (UTC): {}\n\n\
         Use the tools to inspect and change files and to run commands. Read before you edit. \
         Keep replies short and plain; say what you changed and what you ran. \
         If a tool call is denied, do not retry it; ask the user what to do instead.",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        &crate::now_rfc3339()[..10],
    )
}

/// [`system_prompt`] plus project instructions (AGENTS.md / CLAUDE.md) and
/// the list of available skills.
pub fn full_system_prompt(cwd: &std::path::Path, dirs: &crate::Dirs, skills: &[crate::skills::Skill]) -> String {
    system_prompt(cwd) + &crate::instructions::load(cwd, dirs) + &crate::skills::section(skills)
}

impl Agent {
    pub fn new(http: reqwest::Client, endpoint: Endpoint, cwd: PathBuf, rules: Rules) -> Self {
        Self {
            http,
            endpoint,
            cwd,
            rules,
            history: Vec::new(),
            usage: Usage::default(),
            session_id: String::new(),
            dirs: crate::Dirs::from_env(),
            hooks: Default::default(),
            mcp: None,
            compaction: crate::compact::Compaction::default(),
            subagents: true,
            defense: crate::defense::active(),
            last_request: String::new(),
            last_output: String::new(),
            next_request: 1,
        }
    }

    fn hook_ctx(&self) -> crate::hooks::Ctx<'_> {
        crate::hooks::Ctx { session_id: &self.session_id, cwd: &self.cwd }
    }

    /// Make the history valid after a turn was stopped part-way: every tool
    /// call gets a result.
    pub fn repair(&mut self) {
        let missing: Vec<String> = match self.history.last() {
            Some(m) if m.role == Role::Assistant => m
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            _ => return,
        };
        if !missing.is_empty() {
            self.history.push(Message {
                role: Role::User,
                content: missing
                    .into_iter()
                    .map(|id| Block::ToolResult {
                        tool_use_id: id,
                        content: "Stopped by the user before this ran.".into(),
                        is_error: true,
                    })
                    .collect(),
            });
        }
    }

    fn push_user(&mut self, blocks: Vec<Block>) {
        match self.history.last_mut() {
            Some(m) if m.role == Role::User => m.content.extend(blocks),
            _ => self.history.push(Message { role: Role::User, content: blocks }),
        }
    }

    /// Run one user turn to completion. Errors are emitted as `error` events
    /// and returned. Dropping the future stops the turn; call [`repair`] after.
    pub async fn run(&mut self, text: &str, host: &mut dyn Host) -> Result<StopReason, String> {
        self.repair();
        self.hooks = crate::hooks::Hooks::load(&self.cwd, &self.dirs);
        let submit = self.hooks.user_prompt_submit(self.hook_ctx(), text).await;
        host.emit(EventKind::UserMessage { text: text.to_owned() });
        if let Some(reason) = submit.blocked {
            let message = format!("Prompt blocked by a UserPromptSubmit hook: {reason}");
            host.emit(EventKind::Error { message: message.clone() });
            return Err(message);
        }
        let mut blocks = vec![Block::Text { text: text.to_owned() }];
        if !submit.context.is_empty() {
            blocks.push(Block::Text { text: format!("<user-prompt-submit-hook>\n{}\n</user-prompt-submit-hook>", submit.context) });
        }
        self.push_user(blocks);
        self.last_request = text.to_owned();
        let skills = crate::skills::discover(&self.cwd, &self.dirs);
        let mut specs = self.tool_specs();
        if let Some(m) = &self.mcp {
            specs.extend(m.specs());
        }
        if !skills.is_empty() {
            specs.push(crate::skills::spec());
        }
        let system = full_system_prompt(&self.cwd, &self.dirs, &skills);
        let mut stop_continues = 0;

        for _ in 0..MAX_TURNS {
            self.auto_compact(host).await;
            let out = provider::stream_turn(&self.http, &self.endpoint, &system, &self.history, &specs, |s| {
                host.emit(EventKind::TextDelta { text: s.to_owned() })
            })
            .await
            .map_err(|e| {
                let message = e.to_string();
                host.emit(EventKind::Error { message: message.clone() });
                message
            })?;

            self.usage.input_tokens = out.usage.input_tokens;
            self.usage.output_tokens += out.usage.output_tokens;
            host.emit(EventKind::Usage {
                input_tokens: self.usage.input_tokens,
                output_tokens: self.usage.output_tokens,
            });

            let calls: Vec<(String, String, serde_json::Value)> = out
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, name, input } => Some((id.clone(), name.clone(), input.clone())),
                    _ => None,
                })
                .collect();
            if out.content.is_empty() {
                return Ok(StopReason::EndTurn);
            }
            self.history.push(Message { role: Role::Assistant, content: out.content });
            if calls.is_empty() {
                if let Some(text) = self.stop_feedback(&mut stop_continues).await {
                    host.emit(EventKind::UserMessage { text: text.clone() });
                    self.push_user(vec![Block::Text { text }]);
                    continue;
                }
                return Ok(StopReason::EndTurn);
            }

            let results = self.run_calls(calls, host).await;
            self.push_user(results);
        }
        Ok(StopReason::MaxTurns)
    }

    /// Run the Stop hooks; `Some` is feedback to continue the turn with, at
    /// most [`STOP_HOOK_MAX`] times per turn.
    async fn stop_feedback(&self, continues: &mut usize) -> Option<String> {
        if *continues >= STOP_HOOK_MAX {
            return None;
        }
        let reason = self.hooks.stop(self.hook_ctx(), *continues > 0).await.blocked?;
        *continues += 1;
        Some(format!("Stop hook feedback:\n{reason}"))
    }

    /// The defense tool-call check. Returns why the call must not run, if so.
    async fn defend(&mut self, id: &str, tool: &str, input: &serde_json::Value, summary: &str, host: &mut dyn Host) -> Option<String> {
        use crate::defense::{self, Level};
        let d = self.defense.clone().filter(|d| d.tool_calls)?;
        let unsandboxed = crate::sandbox::active().backend == crate::sandbox::Backend::None;
        let (source, sandbox, network) = match tool {
            "read" | "glob" | "grep" | "skill" => ("system", "none", false),
            "write" | "edit" => ("system", if unsandboxed { "user" } else { "sandboxed" }, false),
            "bash" => ("system", if unsandboxed { "user" } else { "sandboxed" }, true),
            t if t.starts_with(crate::mcp::PREFIX) => ("mcp", "remote", true),
            crate::subagent::TOOL => ("agent", "sandboxed", true),
            _ => ("system", "none", false),
        };
        let cwd = self.cwd.display().to_string();
        let call = defense::ToolCall {
            user_request: &self.last_request,
            tool,
            source,
            sandbox,
            network,
            cwd: &cwd,
            args: input.clone(),
            tool_output: &self.last_output,
        };
        let v = defense::check_tool_call(&self.http, &d, &call).await;
        host.emit(EventKind::Defense {
            call_id: id.to_owned(),
            check: "tool_call".into(),
            level: v.level.word().into(),
            reasons: v.reasons.clone(),
            answers: v.answers.clone(),
            provider: v.provider.clone(),
            millis: v.millis,
            input_tokens: v.input_tokens,
        });
        let why = v.reasons.join("; ");
        let ask = |kind: &str| {
            let request_id = format!("p{}", self.next_request);
            Ask { request_id, tool: tool.to_owned(), summary: format!("[defense {kind}: {why}] {summary}"), always_pattern: String::new() }
        };
        match v.level {
            Level::Safe | Level::Unchecked => None,
            Level::Unsafe => {
                let a = ask("UNSAFE");
                self.next_request += 1;
                match host.hold(a, d.hold_secs).await {
                    Decision::Deny => Some(format!("Held by defense as UNSAFE ({why}) and denied by the user.")),
                    _ => None,
                }
            }
            Level::Malicious => {
                let a = ask("MALICIOUS");
                self.next_request += 1;
                match host.ask(a).await {
                    Decision::Deny => Some(format!("Blocked by defense as MALICIOUS: {why}. Do not retry it; tell the user.")),
                    _ => None,
                }
            }
        }
    }

    pub(crate) async fn call(&mut self, id: &str, tool: &str, input: &serde_json::Value, host: &mut dyn Host) -> crate::tools::Outcome {
        let summary = crate::tools::call_summary(tool, input);
        host.emit(EventKind::ToolCall {
            call_id: id.to_owned(),
            tool: tool.to_owned(),
            summary: summary.clone(),
            input: input.clone(),
        });

        if let Some(reason) = self.hooks.pre_tool_use(self.hook_ctx(), tool, input).await.blocked {
            let outcome = crate::tools::Outcome {
                ok: false,
                summary: "blocked by hook".into(),
                output: format!("Blocked by a PreToolUse hook: {reason}"),
            };
            host.emit(EventKind::ToolResult {
                call_id: id.to_owned(),
                ok: false,
                summary: outcome.summary.clone(),
                output: outcome.output.clone(),
            });
            return outcome;
        }

        let defense_summary = summary.clone();
        let subject = permissions::subject(tool, input);
        let (action, rule) = self.rules.check(tool, &subject);
        let rule = rule.map(str::to_owned);
        let refused = match action {
            Action::Allow => None,
            Action::Deny => Some(format!("Denied by rule {}.", rule.as_deref().unwrap_or("?"))),
            Action::Ask => {
                let request_id = format!("p{}", self.next_request);
                self.next_request += 1;
                let always_pattern = permissions::always_pattern(tool, &subject);
                host.emit(EventKind::PermissionRequest {
                    request_id: request_id.clone(),
                    call_id: id.to_owned(),
                    tool: tool.to_owned(),
                    summary: summary.clone(),
                    rule: rule.clone(),
                    always_pattern: always_pattern.clone(),
                });
                let decision = host
                    .ask(Ask { request_id: request_id.clone(), tool: tool.to_owned(), summary, always_pattern: always_pattern.clone() })
                    .await;
                host.emit(EventKind::PermissionDecision { request_id, decision });
                match decision {
                    Decision::AllowOnce => None,
                    Decision::AllowAlways => {
                        // Valid by construction; ignore the impossible error.
                        let _ = self.rules.push(Rule { action: Action::Allow, pattern: always_pattern });
                        None
                    }
                    Decision::Deny => Some("The user denied this call.".to_owned()),
                }
            }
        };

        // Defense runs after the rules: it can hold or block what they allow, never allow what they deny.
        let refused = match refused {
            Some(m) => Some(m),
            None => self.defend(id, tool, input, &defense_summary, host).await,
        };
        let ran = refused.is_none();
        let mut outcome = match refused {
            Some(msg) => crate::tools::Outcome { ok: false, summary: "denied".into(), output: msg },
            None if tool == "skill" => crate::skills::run(input, &self.cwd, &self.dirs),
            None if tool.starts_with(crate::mcp::PREFIX) => crate::mcp::run(self.mcp.as_deref(), tool, input).await,
            None => crate::tools::run(tool, input, &self.cwd).await,
        };
        if ran {
            let post = self.hooks.post_tool_use(self.hook_ctx(), tool, input, outcome.ok, &outcome.output).await;
            for (label, text) in [("PostToolUse hook", post.blocked.unwrap_or_default()), ("PostToolUse hook context", post.context)] {
                if !text.is_empty() {
                    outcome.output.push_str(&format!("\n\n{label}: {text}"));
                }
            }
        }
        self.last_output = crate::truncate(&outcome.output, 2_000);
        host.emit(EventKind::ToolResult {
            call_id: id.to_owned(),
            ok: outcome.ok,
            summary: outcome.summary.clone(),
            output: crate::truncate(&outcome.output, EVENT_OUTPUT_MAX),
        });
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Protocol;

    fn agent() -> Agent {
        let ep = Endpoint { api_key_env: Some("THOR_TEST_NO_SUCH_KEY".into()), ..Endpoint::new("x", "http://127.0.0.1:9", Protocol::Anthropic) };
        let mut a = Agent::new(reqwest::Client::new(), ep, std::env::temp_dir(), Rules::new(permissions::default_rules(), None).unwrap());
        a.dirs = crate::Dirs::none();
        a
    }

    struct Rec(Vec<EventKind>, Decision);
    impl Host for Rec {
        fn emit(&mut self, ev: EventKind) {
            self.0.push(ev)
        }
        fn ask(&mut self, _: Ask) -> BoxFuture<'_, Decision> {
            let d = self.1;
            Box::pin(async move { d })
        }
    }

    #[test]
    fn repair_closes_open_tool_calls() {
        let mut a = agent();
        a.history.push(Message::user_text("hi"));
        a.history.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "t1".into(), name: "bash".into(), input: serde_json::json!({}) }],
        });
        a.repair();
        assert!(matches!(&a.history[2].content[0], Block::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "t1"));
        a.push_user(vec![Block::Text { text: "next".into() }]);
        assert_eq!(a.history.len(), 3);
    }

    #[tokio::test]
    async fn missing_key_is_an_error_event() {
        let mut a = agent();
        let mut h = Rec(vec![], Decision::Deny);
        let r = a.run("hi", &mut h).await;
        assert!(r.unwrap_err().contains("THOR_TEST_NO_SUCH_KEY"));
        assert!(matches!(h.0[0], EventKind::UserMessage { .. }));
        assert!(matches!(h.0[1], EventKind::Error { .. }));
    }

    #[tokio::test]
    async fn denied_and_always_allowed_calls() {
        let mut a = agent();
        let mut h = Rec(vec![], Decision::Deny);
        let o = a.call("c1", "bash", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(!o.ok && o.output.contains("denied"));
        let mut h = Rec(vec![], Decision::AllowAlways);
        let o = a.call("c2", "bash", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(o.ok, "{o:?}");
        assert_eq!(a.rules.check("bash", "echo again").0, Action::Allow);
        assert!(h.0.iter().any(|e| matches!(e, EventKind::PermissionRequest { always_pattern, .. } if always_pattern == "bash(echo *)")));
    }

    #[tokio::test]
    async fn hooks_gate_tool_calls() {
        let mut a = agent();
        a.hooks = crate::hooks::Hooks::from_settings(&serde_json::json!({"hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo 'no shell' >&2; exit 2"}]}],
            "PostToolUse": [{"matcher": "Read", "hooks": [{"type": "command", "command": "echo 'looked' >&2; exit 2"}]}]
        }}));
        let mut h = Rec(vec![], Decision::AllowOnce);
        let o = a.call("c1", "bash", &serde_json::json!({"command":"echo hi"}), &mut h).await;
        assert!(!o.ok && o.output.contains("no shell"), "{o:?}");
        assert!(!h.0.iter().any(|e| matches!(e, EventKind::PermissionRequest { .. })));
        let o = a.call("c2", "read", &serde_json::json!({"path":"/nonexistent-thor-file"}), &mut h).await;
        assert!(o.output.contains("PostToolUse hook: looked"), "{o:?}");
    }
}
