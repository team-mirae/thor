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
    /// A defense check's verdict.
    Defense {
        call_id: String,
        /// `tool_call`, `prompt` or `output`.
        check: String,
        /// SAFE, UNSAFE, MALICIOUS or UNCHECKED.
        level: String,
        reasons: Vec<String>,
        /// Typed-model answers: question id to each option's probability.
        answers: std::collections::BTreeMap<String, std::collections::BTreeMap<String, f64>>,
        provider: String,
        millis: u64,
        input_tokens: u64,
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
