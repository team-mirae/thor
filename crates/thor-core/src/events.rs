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
}
