//! Test helpers: a fake OpenAI-compatible endpoint.

use crate::config::{Endpoint, Protocol};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const KEY_ENV: &str = "THOR_CORE_TEST_KEY";

/// What the fake endpoint answers to one request.
pub enum Reply {
    /// Stream these chat-completion chunks.
    Chunks(Vec<Value>),
    /// Answer with this HTTP status and no stream.
    Status(u16),
}

/// Chunks for a plain text answer, reporting `prompt_tokens` input tokens.
pub fn text(t: &str, prompt_tokens: u64) -> Reply {
    Reply::Chunks(vec![
        json!({"choices":[{"delta":{"content":t}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":3}}),
    ])
}

/// Chunks for tool calls `(id, name, input)`.
pub fn tool_calls(calls: &[(&str, &str, Value)]) -> Reply {
    let deltas: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (id, name, input))| json!({"index": i, "id": id, "function": {"name": name, "arguments": input.to_string()}}))
        .collect();
    Reply::Chunks(vec![
        json!({"choices":[{"delta":{"tool_calls":deltas}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}}),
    ])
}

/// Text of every message in a request body, joined.
pub fn all_text(body: &Value) -> String {
    body["messages"].as_array().into_iter().flatten().map(|m| m["content"].as_str().unwrap_or_default()).collect::<Vec<_>>().join("\n")
}

/// Tool names offered in a request body.
pub fn tool_names(body: &Value) -> Vec<String> {
    body["tools"].as_array().into_iter().flatten().filter_map(|t| t["function"]["name"].as_str().map(str::to_owned)).collect()
}

/// Start a fake endpoint. `handler` sees each request body and runs on a
/// blocking thread, so it may wait. Returns the endpoint and the bodies seen.
pub async fn fake_openai<F>(handler: F) -> (Endpoint, Arc<Mutex<Vec<Value>>>)
where
    F: Fn(&Value) -> Reply + Send + Sync + 'static,
{
    // SAFETY: every test sets the same value; nothing else reads it.
    unsafe { std::env::set_var(KEY_ENV, "test-key") };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let handler = handler.clone();
            let seen = seen2.clone();
            tokio::spawn(async move {
                let body = read_body(&mut sock).await;
                seen.lock().unwrap().push(body.clone());
                let reply = tokio::task::spawn_blocking(move || handler(&body)).await.unwrap();
                let (status, body) = match reply {
                    Reply::Chunks(chunks) => {
                        let mut b: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
                        b.push_str("data: [DONE]\n\n");
                        (200, b)
                    }
                    Reply::Status(s) => (s, "{\"error\":\"fake\"}".to_owned()),
                };
                let ctype = if status == 200 { "text/event-stream" } else { "application/json" };
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    let ep = Endpoint {
        model: Some("fake-model".into()),
        api_key_env: Some(KEY_ENV.into()),
        ..Endpoint::new("fake", base, Protocol::Openai)
    };
    (ep, seen)
}

async fn read_body(sock: &mut tokio::net::TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = sock.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return Value::Null;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                return serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap_or(Value::Null);
            }
        }
    }
}

/// A host that records events and asks, answering every ask with `decision`.
pub struct Rec {
    pub events: Vec<crate::events::EventKind>,
    pub asks: Vec<crate::agent::Ask>,
    pub decision: crate::events::Decision,
    /// Whether there is a screen only the user sees.
    pub screen: bool,
    /// Secrets shown on it: name and value.
    pub revealed: Vec<(String, String)>,
}

impl Rec {
    pub fn new(decision: crate::events::Decision) -> Self {
        Self { events: Vec::new(), asks: Vec::new(), decision, screen: false, revealed: Vec::new() }
    }
}

impl crate::agent::Host for Rec {
    fn emit(&mut self, ev: crate::events::EventKind) {
        self.events.push(ev);
    }

    fn ask(&mut self, ask: crate::agent::Ask) -> futures::future::BoxFuture<'_, crate::events::Decision> {
        self.asks.push(ask);
        let d = self.decision;
        Box::pin(async move { d })
    }

    fn reveal(&mut self, secret: crate::tool::secret::Reveal) -> futures::future::BoxFuture<'_, bool> {
        if self.screen {
            self.revealed.push((secret.name, secret.value));
        }
        let shown = self.screen;
        Box::pin(async move { shown })
    }
}

/// An agent on `ep` in the temp dir with the default rules.
pub fn agent(ep: Endpoint) -> crate::agent::Agent {
    let rules = crate::permissions::Rules::new(crate::permissions::default_rules(), None).unwrap();
    crate::agent::Agent::new(reqwest::Client::new(), ep, std::env::temp_dir(), rules)
}

/// A fresh directory under the temp dir, unique per call.
pub fn tmp_dir(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("thor-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap_or(d)
}

/// Call `tool` in `cwd` with a host that allows every question.
pub async fn call_tool(tool: &dyn crate::tool::Tool, input: Value, cwd: &std::path::Path) -> crate::tool::Outcome {
    let mut host = Rec::new(crate::events::Decision::AllowOnce);
    call_tool_with(tool, input, cwd, &mut host).await
}

/// [`call_tool`] with the caller's host.
pub async fn call_tool_with(
    tool: &dyn crate::tool::Tool,
    input: Value,
    cwd: &std::path::Path,
    host: &mut dyn crate::agent::Host,
) -> crate::tool::Outcome {
    call_tool_in(tool, input, cwd, &crate::tool::secret::Vault::memory(), host).await
}

/// [`call_tool_with`] with the caller's secrets (session `test`).
pub async fn call_tool_in(
    tool: &dyn crate::tool::Tool,
    input: Value,
    cwd: &std::path::Path,
    secrets: &crate::tool::secret::Vault,
    host: &mut dyn crate::agent::Host,
) -> crate::tool::Outcome {
    let (dirs, http) = (crate::Dirs::none(), reqwest::Client::new());
    let mut cx = crate::tool::CallCx { cwd, dirs: &dirs, session: "test", call_id: "c1", http: &http, secrets, host };
    tool.call(&mut cx, input).await
}
