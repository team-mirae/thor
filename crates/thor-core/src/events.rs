//! Session events, as stored on disk and sent over SSE. See `docs/api.md`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub seq: u64,
    pub at: String,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    AllowOnce,
    AllowAlways,
    Deny,
}

/// What the user did with a question from a tool.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ElicitAction {
    /// Answered (a form) or agreed to open the link (a URL).
    Accept,
    Decline,
    /// Dismissed without choosing.
    Cancel,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    Stopped,
    MaxTurns,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    UserMessage {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ToolCall {
        call_id: String,
        tool: String,
        summary: String,
        input: serde_json::Value,
    },
    ToolResult {
        call_id: String,
        ok: bool,
        summary: String,
        output: String,
    },
    PermissionRequest {
        request_id: String,
        call_id: String,
        tool: String,
        summary: String,
        rule: Option<String>,
        always_pattern: String,
    },
    PermissionDecision {
        request_id: String,
        decision: Decision,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    EndpointChanged {
        endpoint: String,
    },
    TurnDone {
        stop_reason: StopReason,
    },
    Error {
        message: String,
    },
    /// Older history was replaced by a summary (or dropped) to free context.
    Compacted {
        /// Input tokens of the last model call before compacting.
        before_tokens: u64,
        /// Messages in the history afterwards.
        after_messages: usize,
        /// `summary` or `truncate`.
        strategy: String,
    },
    /// A tool (an MCP server, say) has a question for the user while the
    /// call `call_id` runs. `mode` is `form` (answer the fields of `schema`,
    /// a flat JSON Schema) or `url` (open `url`; thor never opens it itself).
    Elicitation {
        request_id: String,
        call_id: String,
        /// Who asks, e.g. `mcp github`.
        source: String,
        message: String,
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// The question was answered. The answer itself is not recorded.
    ElicitationResult {
        request_id: String,
        action: ElicitAction,
    },
    /// The value of the secret `name` was shown to the user on their screen
    /// (`secret.show_user`). The value is never part of an event; the
    /// session's holder fetches it separately.
    SecretShown {
        call_id: String,
        name: String,
    },
    /// Something the user should know that is not part of the conversation,
    /// e.g. `1 secret removed from your message`.
    Notice {
        text: String,
    },
    /// Activity of the subagent started by the `task` tool call `call_id`.
    /// `event` is the subagent's own `tool_call`, `tool_result`, `error` or
    /// `compacted` event; its call ids are local to that subagent.
    Subagent {
        call_id: String,
        event: Box<EventKind>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialises_flat_with_type_tag() {
        let e = Event {
            seq: 3,
            at: "2026-12-12T05:04:00Z".into(),
            kind: EventKind::PermissionDecision { request_id: "r1".into(), decision: Decision::AllowAlways },
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"seq":3,"at":"2026-12-12T05:04:00Z","type":"permission_decision","request_id":"r1","decision":"allow_always"})
        );
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn nested_subagent_event() {
        let e = EventKind::Subagent {
            call_id: "t1".into(),
            event: Box::new(EventKind::ToolResult { call_id: "c1".into(), ok: true, summary: "ok".into(), output: "x".into() }),
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type":"subagent","call_id":"t1","event":{"type":"tool_result","call_id":"c1","ok":true,"summary":"ok","output":"x"}})
        );
        assert_eq!(serde_json::from_value::<EventKind>(v).unwrap(), e);
        let c = serde_json::to_value(EventKind::Compacted { before_tokens: 9, after_messages: 3, strategy: "summary".into() }).unwrap();
        assert_eq!(c, serde_json::json!({"type":"compacted","before_tokens":9,"after_messages":3,"strategy":"summary"}));
    }
}
