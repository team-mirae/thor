//! Streaming clients for the two wire protocols an endpoint may speak:
//! Anthropic Messages and OpenAI Chat Completions. Both are normalised into
//! the same [`Message`] / [`Block`] history and [`TurnOutput`].

use crate::config::{Endpoint, Protocol};
use crate::sse::SseParser;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text { text: String },
    ToolUse { id: String, name: String, input: Value },
    ToolResult { tool_use_id: String, content: String, is_error: bool },
    /// An image a tool returned (base64), in the user message after the
    /// results. Sent only to endpoints that take images.
    Image { mime_type: String, data: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: vec![Block::Text { text: text.into() }] }
    }
}

/// A tool the model may call.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct TurnOutput {
    pub content: Vec<Block>,
    /// True when the model asked for tools and is waiting for results.
    pub wants_tools: bool,
    pub usage: Usage,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("no API key for {name}: run `thor auth` to save one, or set {env}")]
    NoKey { name: String, env: String },
    #[error("could not reach {url}: {err}")]
    Connect { url: String, err: String },
    #[error("{url} returned {status}: {body}")]
    Status { url: String, status: u16, body: String },
    #[error("bad stream from endpoint: {0}")]
    Stream(String),
    #[error("endpoint reported an error: {0}")]
    Remote(String),
}

/// Full request URL for an endpoint. Anthropic base URLs may or may not end in
/// `/v1`; OpenAI base URLs are expected to include their version path.
pub fn request_url(ep: &Endpoint) -> String {
    let base = ep.base_url.trim_end_matches('/');
    match ep.protocol {
        Protocol::Anthropic if base.ends_with("/v1") => format!("{base}/messages"),
        Protocol::Anthropic => format!("{base}/v1/messages"),
        Protocol::Openai => format!("{base}/chat/completions"),
    }
}

/// Add auth headers for the protocol.
pub fn authorize(req: reqwest::RequestBuilder, ep: &Endpoint, key: Option<&str>) -> reqwest::RequestBuilder {
    let mut req = match ep.protocol {
        Protocol::Anthropic if ep.fast_sent() => {
            req.header("anthropic-version", "2023-06-01").header("anthropic-beta", "fast-mode-2026-02-01")
        }
        Protocol::Anthropic => req.header("anthropic-version", "2023-06-01"),
        Protocol::Openai => req,
    };
    if let Some(key) = key {
        req = match ep.protocol {
            Protocol::Anthropic => req.header("x-api-key", key),
            Protocol::Openai => req.bearer_auth(key),
        };
    }
    for (k, v) in ep.resolved_headers() {
        req = req.header(k, v);
    }
    req
}

/// The key for a call: required unless the endpoint says otherwise.
pub fn call_key(ep: &Endpoint) -> Result<Option<String>, ProviderError> {
    match ep.api_key() {
        Some(k) => Ok(Some(k)),
        None if !ep.key_required => Ok(None),
        None => Err(ProviderError::NoKey { name: ep.name.clone(), env: ep.key_env().to_owned() }),
    }
}

/// URL listing the endpoint's models.
pub fn models_url(ep: &Endpoint) -> String {
    let base = ep.base_url.trim_end_matches('/');
    match ep.protocol {
        Protocol::Anthropic => format!("{base}/v1/models?limit=1000"),
        Protocol::Openai => format!("{base}/models"),
    }
}

/// Model ids the endpoint offers (`GET /models`), in the order it lists them.
pub async fn list_models(http: &reqwest::Client, ep: &Endpoint) -> Result<Vec<String>, ProviderError> {
    let key = call_key(ep)?;
    let url = models_url(ep);
    let resp = authorize(http.get(&url), ep, key.as_deref())
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| ProviderError::Connect { url: url.clone(), err: e.to_string() })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(ProviderError::Status { url, status: status.as_u16(), body: crate::truncate(&text, 2000) });
    }
    Ok(parse_models(&text))
}

/// `data[].id` from a models list (OpenAI and Anthropic share the shape).
pub fn parse_models(text: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    v["data"]
        .as_array()
        .map(|a| a.iter().filter_map(|m| m["id"].as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

const MAX_TOKENS: u32 = 16_000;

/// Request body for one model call. `tools` is left out when empty (OpenAI
/// rejects an empty array), e.g. for the compaction summary call.
pub fn request_body(ep: &Endpoint, system: &str, history: &[Message], tools: &[ToolSpec]) -> Value {
    let mut body = match ep.protocol {
        Protocol::Anthropic => json!({
            "model": ep.model(),
            "max_tokens": MAX_TOKENS,
            "stream": true,
            "system": system,
            "tools": tools.iter().map(|t| json!({
                "name": t.name, "description": t.description, "input_schema": t.schema,
            })).collect::<Vec<_>>(),
            "messages": history.iter().map(|m| anthropic_message(m, ep.takes_images())).collect::<Vec<_>>(),
        }),
        Protocol::Openai => {
            let mut msgs = vec![json!({"role": "system", "content": system})];
            for m in history {
                openai_messages(m, ep.takes_images(), &mut msgs);
            }
            json!({
                "model": ep.model(),
                "stream": true,
                "stream_options": {"include_usage": true},
                "max_completion_tokens": MAX_TOKENS,
                "tools": tools.iter().map(|t| json!({
                    "type": "function",
                    "function": {"name": t.name, "description": t.description, "parameters": t.schema},
                })).collect::<Vec<_>>(),
                "messages": msgs,
            })
        }
    };
    let obj = body.as_object_mut().expect("body is an object");
    if tools.is_empty() {
        obj.remove("tools");
    }
    if let Some(e) = ep.effort_sent() {
        match ep.protocol {
            Protocol::Anthropic => obj.insert("output_config".into(), json!({"effort": e})),
            Protocol::Openai => obj.insert("reasoning_effort".into(), json!(e)),
        };
    }
    if ep.fast_sent() {
        match ep.protocol {
            Protocol::Anthropic => obj.insert("speed".into(), json!("fast")),
            Protocol::Openai => obj.insert("service_tier".into(), json!("fast")),
        };
    }
    body
}

fn anthropic_message(m: &Message, images: bool) -> Value {
    let content: Vec<Value> = m
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(json!({"type": "text", "text": text})),
            Block::ToolUse { id, name, input } => Some(json!({"type": "tool_use", "id": id, "name": name, "input": input})),
            Block::ToolResult { tool_use_id, content, is_error } => Some(json!({
                "type": "tool_result", "tool_use_id": tool_use_id, "content": content, "is_error": is_error,
            })),
            Block::Image { mime_type, data } if images => {
                Some(json!({"type": "image", "source": {"type": "base64", "media_type": mime_type, "data": data}}))
            }
            Block::Image { .. } => None,
        })
        .collect();
    json!({"role": m.role, "content": content})
}

fn openai_messages(m: &Message, images: bool, out: &mut Vec<Value>) {
    let text: String = m
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    match m.role {
        Role::Assistant => {
            let calls: Vec<Value> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, name, input } => Some(json!({
                        "id": id, "type": "function",
                        "function": {"name": name, "arguments": input.to_string()},
                    })),
                    _ => None,
                })
                .collect();
            let mut v = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { text.into() }});
            if !calls.is_empty() {
                v["tool_calls"] = calls.into();
            }
            out.push(v);
        }
        Role::User => {
            for b in &m.content {
                if let Block::ToolResult { tool_use_id, content, is_error } = b {
                    let content = if *is_error { format!("Error: {content}") } else { content.clone() };
                    out.push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": content}));
                }
            }
            let shown: Vec<Value> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::Image { mime_type, data } if images => {
                        Some(json!({"type": "image_url", "image_url": {"url": format!("data:{mime_type};base64,{data}")}}))
                    }
                    _ => None,
                })
                .collect();
            if !shown.is_empty() {
                // A tool message is text only: the images follow as a user message.
                let label = if text.is_empty() { "Images returned by the tool calls above.".to_owned() } else { text };
                let mut parts = vec![json!({"type": "text", "text": label})];
                parts.extend(shown);
                out.push(json!({"role": "user", "content": parts}));
            } else if !text.is_empty() {
                out.push(json!({"role": "user", "content": text}));
            }
        }
    }
}

/// Call the endpoint and stream the reply. `on_text` gets each text delta.
pub async fn stream_turn(
    http: &reqwest::Client,
    ep: &Endpoint,
    system: &str,
    history: &[Message],
    tools: &[ToolSpec],
    mut on_text: impl FnMut(&str),
) -> Result<TurnOutput, ProviderError> {
    let key = call_key(ep)?;
    let url = request_url(ep);
    let body = request_body(ep, system, history, tools);
    let resp = authorize(http.post(&url), ep, key.as_deref())
        .json(&body)
        .send()
        .await
        .map_err(|e| ProviderError::Connect { url: url.clone(), err: e.to_string() })?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(ProviderError::Status { url, status: status.as_u16(), body: crate::truncate(&body, 2000) });
    }

    let mut acc = match ep.protocol {
        Protocol::Anthropic => Acc::Anthropic(AnthropicAcc::default()),
        Protocol::Openai => Acc::Openai(OpenaiAcc::default()),
    };
    let mut parser = SseParser::default();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ProviderError::Stream(e.to_string()))?;
        for ev in parser.push(&chunk) {
            if ev.data.is_empty() || ev.data == "[DONE]" {
                continue;
            }
            let v: Value = serde_json::from_str(&ev.data)
                .map_err(|e| ProviderError::Stream(format!("{e}: {}", crate::truncate(&ev.data, 200))))?;
            match &mut acc {
                Acc::Anthropic(a) => a.feed(&v, &mut on_text)?,
                Acc::Openai(a) => a.feed(&v, &mut on_text)?,
            }
        }
    }
    Ok(match acc {
        Acc::Anthropic(a) => a.finish(),
        Acc::Openai(a) => a.finish(),
    })
}

enum Acc {
    Anthropic(AnthropicAcc),
    Openai(OpenaiAcc),
}

/// Builds a turn from Anthropic Messages stream events.
#[derive(Default)]
pub struct AnthropicAcc {
    blocks: Vec<PartialBlock>,
    usage: Usage,
    stop_reason: Option<String>,
}

enum PartialBlock {
    Text(String),
    Tool { id: String, name: String, json: String },
    Other,
}

impl AnthropicAcc {
    pub fn feed(&mut self, v: &Value, on_text: &mut impl FnMut(&str)) -> Result<(), ProviderError> {
        match v["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let u = &v["message"]["usage"];
                self.usage.input_tokens = u["input_tokens"].as_u64().unwrap_or(0)
                    + u["cache_read_input_tokens"].as_u64().unwrap_or(0)
                    + u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                self.usage.output_tokens = u["output_tokens"].as_u64().unwrap_or(0);
            }
            "content_block_start" => {
                let b = &v["content_block"];
                self.blocks.push(match b["type"].as_str() {
                    Some("text") => PartialBlock::Text(b["text"].as_str().unwrap_or_default().to_owned()),
                    Some("tool_use") => PartialBlock::Tool {
                        id: b["id"].as_str().unwrap_or_default().to_owned(),
                        name: b["name"].as_str().unwrap_or_default().to_owned(),
                        json: String::new(),
                    },
                    _ => PartialBlock::Other,
                });
            }
            "content_block_delta" => {
                let d = &v["delta"];
                match (self.blocks.last_mut(), d["type"].as_str()) {
                    (Some(PartialBlock::Text(t)), Some("text_delta")) => {
                        let s = d["text"].as_str().unwrap_or_default();
                        t.push_str(s);
                        on_text(s);
                    }
                    (Some(PartialBlock::Tool { json, .. }), Some("input_json_delta")) => {
                        json.push_str(d["partial_json"].as_str().unwrap_or_default());
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(s) = v["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(s.to_owned());
                }
                if let Some(n) = v["usage"]["output_tokens"].as_u64() {
                    self.usage.output_tokens = n;
                }
            }
            "error" => {
                return Err(ProviderError::Remote(
                    v["error"]["message"].as_str().unwrap_or("unknown error").to_owned(),
                ))
            }
            _ => {}
        }
        Ok(())
    }

    pub fn finish(self) -> TurnOutput {
        let content = finish_blocks(self.blocks);
        let has_tools = content.iter().any(|b| matches!(b, Block::ToolUse { .. }));
        TurnOutput {
            wants_tools: has_tools && self.stop_reason.as_deref() != Some("max_tokens"),
            content,
            usage: self.usage,
        }
    }
}

fn finish_blocks(blocks: Vec<PartialBlock>) -> Vec<Block> {
    blocks
        .into_iter()
        .filter_map(|b| match b {
            PartialBlock::Text(t) if t.is_empty() => None,
            PartialBlock::Text(text) => Some(Block::Text { text }),
            PartialBlock::Tool { id, name, json } => {
                let input = if json.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&json).unwrap_or_else(|_| json!({ "_unparsed": json }))
                };
                Some(Block::ToolUse { id, name, input })
            }
            PartialBlock::Other => None,
        })
        .collect()
}

/// Builds a turn from OpenAI Chat Completions stream chunks.
#[derive(Default)]
pub struct OpenaiAcc {
    text: String,
    tools: Vec<(String, String, String)>,
    usage: Usage,
    finish: Option<String>,
}

impl OpenaiAcc {
    pub fn feed(&mut self, v: &Value, on_text: &mut impl FnMut(&str)) -> Result<(), ProviderError> {
        if let Some(e) = v.get("error") {
            return Err(ProviderError::Remote(e["message"].as_str().unwrap_or("unknown error").to_owned()));
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.usage.input_tokens = u["prompt_tokens"].as_u64().unwrap_or(0);
            self.usage.output_tokens = u["completion_tokens"].as_u64().unwrap_or(0);
        }
        let Some(choice) = v["choices"].get(0) else { return Ok(()) };
        let d = &choice["delta"];
        if let Some(s) = d["content"].as_str() {
            self.text.push_str(s);
            on_text(s);
        }
        if let Some(calls) = d["tool_calls"].as_array() {
            for c in calls {
                let i = c["index"].as_u64().unwrap_or(self.tools.len() as u64) as usize;
                while self.tools.len() <= i {
                    self.tools.push(Default::default());
                }
                let slot = &mut self.tools[i];
                if let Some(id) = c["id"].as_str() {
                    slot.0 = id.to_owned();
                }
                if let Some(n) = c["function"]["name"].as_str() {
                    slot.1.push_str(n);
                }
                if let Some(a) = c["function"]["arguments"].as_str() {
                    slot.2.push_str(a);
                }
            }
        }
        if let Some(f) = choice["finish_reason"].as_str() {
            self.finish = Some(f.to_owned());
        }
        Ok(())
    }

    pub fn finish(self) -> TurnOutput {
        let mut blocks = vec![PartialBlock::Text(self.text)];
        for (n, (id, name, json)) in self.tools.into_iter().enumerate() {
            let id = if id.is_empty() { format!("call_{n}") } else { id };
            blocks.push(PartialBlock::Tool { id, name, json });
        }
        let content = finish_blocks(blocks);
        let has_tools = content.iter().any(|b| matches!(b, Block::ToolUse { .. }));
        TurnOutput { wants_tools: has_tools && self.finish.as_deref() != Some("length"), content, usage: self.usage }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_go_only_to_endpoints_that_take_them() {
        let history = vec![
            Message { role: Role::Assistant, content: vec![Block::ToolUse { id: "c1".into(), name: "mcp__cam__shot".into(), input: json!({}) }] },
            Message {
                role: Role::User,
                content: vec![
                    Block::ToolResult { tool_use_id: "c1".into(), content: "[image: image/png, 3 bytes]".into(), is_error: false },
                    Block::Image { mime_type: "image/png".into(), data: "AAAA".into() },
                ],
            },
        ];
        let claude = Endpoint::new("a", "https://api.anthropic.com", Protocol::Anthropic);
        let body = request_body(&claude, "s", &history, &[]);
        let content = &body["messages"][1]["content"];
        assert_eq!(content[0]["type"], "tool_result");
        assert_eq!(content[1], json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}));

        let openai = Endpoint::new("o", "https://api.openai.com/v1", Protocol::Openai);
        let body = request_body(&openai, "s", &history, &[]);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[3]["content"][1]["image_url"]["url"], "data:image/png;base64,AAAA");

        // A local text model gets the description only.
        let local = Endpoint::new("l", "http://127.0.0.1:11434/v1", Protocol::Openai);
        assert!(!local.takes_images());
        let body = request_body(&local, "s", &history, &[]);
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert!(!body.to_string().contains("AAAA"));
        let told = Endpoint { images: Some(true), ..local };
        assert!(request_body(&told, "s", &history, &[]).to_string().contains("AAAA"));
    }

    #[test]
    fn models_url_and_parse() {
        assert_eq!(models_url(&ep(Protocol::Anthropic, "https://api.anthropic.com/")), "https://api.anthropic.com/v1/models?limit=1000");
        assert_eq!(models_url(&ep(Protocol::Openai, "http://h/v1")), "http://h/v1/models");
        assert_eq!(parse_models(r#"{"data":[{"id":"a"},{"id":"b"},{"x":1}]}"#), ["a", "b"]);
        assert!(parse_models("nope").is_empty());
    }

    #[test]
    fn keyless_endpoint_needs_no_key() {
        let mut e = ep(Protocol::Openai, "http://h/v1");
        e.api_key_env = Some("THOR_TEST_NO_SUCH_KEY".into());
        assert!(call_key(&e).is_err());
        e.key_required = false;
        assert_eq!(call_key(&e).unwrap(), None);
    }

    fn ep(protocol: Protocol, base: &str) -> Endpoint {
        Endpoint::new("x", base, protocol)
    }

    #[test]
    fn effort_and_fast_only_where_supported() {
        let mut a = ep(Protocol::Anthropic, "https://api.anthropic.com");
        a.model = Some("claude-opus-5-5".into());
        a.effort = Some("high".into());
        a.fast = true;
        let b = request_body(&a, "s", &[], &[]);
        assert_eq!(b["output_config"]["effort"], "high");
        assert_eq!(b["speed"], "fast");
        a.model = Some("claude-sonnet-5-5".into());
        let b = request_body(&a, "s", &[], &[]);
        assert!(b.get("speed").is_none());
        let mut o = ep(Protocol::Openai, "https://api.openai.com/v1");
        o.effort = Some("low".into());
        o.fast = true;
        let b = request_body(&o, "s", &[], &[]);
        assert_eq!(b["reasoning_effort"], "low");
        assert_eq!(b["service_tier"], "fast");
        let mut l = ep(Protocol::Openai, "http://127.0.0.1:11434/v1");
        l.effort = Some("low".into());
        l.fast = true;
        let b = request_body(&l, "s", &[], &[]);
        assert!(b.get("reasoning_effort").is_none() && b.get("service_tier").is_none());
        assert!(l.effort_levels().is_empty() && !l.fast_supported());
    }

    #[test]
    fn builds_urls() {
        assert_eq!(request_url(&ep(Protocol::Anthropic, "https://api.anthropic.com")), "https://api.anthropic.com/v1/messages");
        assert_eq!(request_url(&ep(Protocol::Anthropic, "https://p.example.com/v1/")), "https://p.example.com/v1/messages");
        assert_eq!(request_url(&ep(Protocol::Openai, "http://127.0.0.1:8787/v1")), "http://127.0.0.1:8787/v1/chat/completions");
    }

    #[test]
    fn accumulates_anthropic_stream() {
        let mut a = AnthropicAcc::default();
        let mut seen = String::new();
        let mut on = |s: &str| seen.push_str(s);
        for v in [
            json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi "}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"there"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu1","name":"read","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"a.rs\"}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}),
        ] {
            a.feed(&v, &mut on).unwrap();
        }
        let out = a.finish();
        assert_eq!(seen, "Hi there");
        assert!(out.wants_tools);
        assert_eq!(out.usage, Usage { input_tokens: 10, output_tokens: 20 });
        assert_eq!(
            out.content,
            vec![
                Block::Text { text: "Hi there".into() },
                Block::ToolUse { id: "tu1".into(), name: "read".into(), input: json!({"path":"a.rs"}) },
            ]
        );
    }

    #[test]
    fn accumulates_openai_stream() {
        let mut a = OpenaiAcc::default();
        let mut on = |_: &str| {};
        for v in [
            json!({"choices":[{"delta":{"content":"ok"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash","arguments":"{\"comm"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":7}}),
        ] {
            a.feed(&v, &mut on).unwrap();
        }
        let out = a.finish();
        assert!(out.wants_tools);
        assert_eq!(out.usage, Usage { input_tokens: 5, output_tokens: 7 });
        assert_eq!(out.content[1], Block::ToolUse { id: "c1".into(), name: "bash".into(), input: json!({"command":"ls"}) });
    }

    #[test]
    fn openai_history_maps_tool_results() {
        let e = ep(Protocol::Openai, "http://x/v1");
        let h = vec![
            Message::user_text("hi"),
            Message { role: Role::Assistant, content: vec![Block::ToolUse { id: "c1".into(), name: "bash".into(), input: json!({"command":"ls"}) }] },
            Message { role: Role::User, content: vec![Block::ToolResult { tool_use_id: "c1".into(), content: "a".into(), is_error: false }] },
        ];
        let b = request_body(&e, "sys", &h, &[]);
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m.len(), 4);
        assert_eq!(m[2]["tool_calls"][0]["function"]["arguments"], "{\"command\":\"ls\"}");
        assert_eq!(m[3], json!({"role":"tool","tool_call_id":"c1","content":"a"}));
    }

    #[test]
    fn empty_tools_are_left_out() {
        for p in [Protocol::Openai, Protocol::Anthropic] {
            let e = ep(p, "http://x/v1");
            assert!(request_body(&e, "s", &[Message::user_text("hi")], &[]).get("tools").is_none());
            let spec = ToolSpec { name: "t".into(), description: "d".into(), schema: json!({"type":"object"}) };
            assert_eq!(request_body(&e, "s", &[], &[spec])["tools"].as_array().unwrap().len(), 1);
        }
    }
}
