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
}

pub struct Agent {
    pub http: reqwest::Client,
    pub endpoint: Endpoint,
    pub cwd: PathBuf,
    pub rules: Rules,
    pub history: Vec<Message>,
    /// Session totals.
    pub usage: Usage,
    /// MCP servers whose tools (`mcp__<server>__<tool>`) the model may call.
    pub mcp: Option<std::sync::Arc<crate::mcp::McpClients>>,
    next_request: u64,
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

impl Agent {
    pub fn new(http: reqwest::Client, endpoint: Endpoint, cwd: PathBuf, rules: Rules) -> Self {
        Self { http, endpoint, cwd, rules, history: Vec::new(), usage: Usage::default(), mcp: None, next_request: 1 }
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
        host.emit(EventKind::UserMessage { text: text.to_owned() });
        self.push_user(vec![Block::Text { text: text.to_owned() }]);
        let mut specs = crate::tools::specs();
        if let Some(m) = &self.mcp {
            specs.extend(m.specs());
        }
        let system = system_prompt(&self.cwd);

        for _ in 0..MAX_TURNS {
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
                return Ok(StopReason::EndTurn);
            }

            let mut results = Vec::new();
            for (id, tool, input) in calls {
                let r = self.call(&id, &tool, &input, host).await;
                results.push(Block::ToolResult { tool_use_id: id, content: r.output, is_error: !r.ok });
            }
            self.push_user(results);
        }
        Ok(StopReason::MaxTurns)
    }

    async fn call(&mut self, id: &str, tool: &str, input: &serde_json::Value, host: &mut dyn Host) -> crate::tools::Outcome {
        let summary = crate::tools::call_summary(tool, input);
        host.emit(EventKind::ToolCall {
            call_id: id.to_owned(),
            tool: tool.to_owned(),
            summary: summary.clone(),
            input: input.clone(),
        });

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

        let outcome = match refused {
            Some(msg) => crate::tools::Outcome { ok: false, summary: "denied".into(), output: msg },
            None if tool.starts_with(crate::mcp::PREFIX) => crate::mcp::run(self.mcp.as_deref(), tool, input).await,
            None => crate::tools::run(tool, input, &self.cwd).await,
        };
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
        let ep = Endpoint { name: "x".into(), base_url: "http://127.0.0.1:9".into(), protocol: Protocol::Anthropic, model: None, api_key_env: Some("THOR_TEST_NO_SUCH_KEY".into()) };
        Agent::new(reqwest::Client::new(), ep, std::env::temp_dir(), Rules::new(permissions::default_rules(), None).unwrap())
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
}
