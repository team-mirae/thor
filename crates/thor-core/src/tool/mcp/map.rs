//! What MCP servers offer, as thor's tools: their own tools
//! (`mcp.<server>.<tool>`), their resources (`mcp.<server>.resource_list`
//! and `mcp.<server>.resource_read`) and the skills they serve
//! (`skill.<name>`). Also the bridge that puts a server's questions to the
//! user and reports its progress.

use super::wire::{Handler, METHOD_NOT_FOUND};
use super::McpClients;
use crate::agent::{Elicit, ElicitMode, Host};
use crate::events::{ElicitAction, EventKind};
use crate::tool::{first_line, CallCx, Confined, Content, Meta, Network, Outcome, Source, Tool};
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::Arc;

/// Most bytes of an image passed on to the model; larger ones are described
/// instead.
const IMAGE_MAX: usize = 5 * 1024 * 1024;

/// A tool as a server lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    /// The server's name for it.
    pub name: String,
    /// `mcp__<server>__<tool>`.
    pub exposed: String,
    pub description: String,
    pub schema: Value,
    pub output_schema: Option<Value>,
    /// Arguments the server wants mirrored into HTTP headers: the path of
    /// the argument and the `Mcp-Param-…` header name.
    pub param_headers: Vec<(Vec<String>, String)>,
}

fn is_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The `x-mcp-header` annotations in a tool's input schema, as (argument
/// path, header name). `Err` says why the tool definition is invalid.
pub fn param_headers(schema: &Value) -> Result<Vec<(Vec<String>, String)>, String> {
    fn walk(schema: &Value, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, String)>) -> Result<(), String> {
        let Some(props) = schema["properties"].as_object() else { return Ok(()) };
        for (key, prop) in props {
            path.push(key.clone());
            if let Some(h) = prop.get("x-mcp-header") {
                let name = h.as_str().unwrap_or_default();
                if !is_token(name) {
                    return Err(format!("x-mcp-header on `{}` is not a valid header name", path.join(".")));
                }
                let primitive = matches!(prop["type"].as_str(), Some("string" | "integer" | "boolean" | "number"));
                if !primitive {
                    return Err(format!("x-mcp-header on `{}`, which is not a string, integer or boolean", path.join(".")));
                }
                if out.iter().any(|(_, n)| n.eq_ignore_ascii_case(&format!("Mcp-Param-{name}"))) {
                    return Err(format!("x-mcp-header `{name}` is used twice"));
                }
                out.push((path.clone(), format!("Mcp-Param-{name}")));
            }
            walk(prop, path, out)?;
            path.pop();
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(schema, &mut Vec::new(), &mut out)?;
    Ok(out)
}

/// The headers for one call: each annotated argument that has a value.
pub fn headers_for(def: &ToolDef, args: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (path, header) in &def.param_headers {
        let mut v = args;
        for key in path {
            v = &v[key.as_str()];
        }
        let text = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        out.push((header.clone(), super::transport::header_value(&text)));
    }
    out
}

/// Compact JSON of a call's arguments for tool rows; empty for `{}`.
pub fn args_summary(input: &Value) -> String {
    match input {
        Value::Object(m) if m.is_empty() => String::new(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

/// A `tools/call` result (or the contents of a resource) as an [`Outcome`].
/// Text, images, audio and resource links are kept as they are; an embedded
/// text resource keeps its text; structured output is kept when there is no
/// other content.
pub fn outcome_of(r: &Value) -> Outcome {
    let mut content: Vec<Content> = Vec::new();
    for c in r["content"].as_array().into_iter().flatten() {
        let s = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
        match c["type"].as_str().unwrap_or_default() {
            "text" => content.push(Content::Text(s("text"))),
            "image" if s("data").len() <= IMAGE_MAX / 3 * 4 => content.push(Content::Image { mime_type: s("mimeType"), data: s("data") }),
            "image" => content.push(Content::Text(format!("[image: {}, {} bytes, too large to show]", s("mimeType"), s("data").len() / 4 * 3))),
            "audio" => content.push(Content::Audio { mime_type: s("mimeType"), data: s("data") }),
            "resource" => content.push(Content::Text(resource_text(&c["resource"]))),
            "resource_link" => content.push(Content::ResourceLink { uri: s("uri"), name: s("name") }),
            other => content.push(Content::Text(format!("[{} content not shown]", if other.is_empty() { "unknown" } else { other }))),
        }
    }
    if content.is_empty()
        && let Some(sc) = r.get("structuredContent")
    {
        content.push(Content::Json(sc.clone()));
    }
    let ok = r["isError"].as_bool() != Some(true);
    let mut o = Outcome { ok, summary: String::new(), content };
    o.summary = match (ok, first_line(&o.text())) {
        (true, l) if l.is_empty() => "(no output)".to_owned(),
        (false, l) if l.is_empty() => "error".to_owned(),
        (_, l) => l,
    };
    o
}

/// One resource's contents as text for the model.
fn resource_text(res: &Value) -> String {
    let uri = res["uri"].as_str().unwrap_or("?");
    match res["text"].as_str() {
        Some(t) => format!("[resource: {uri}]\n{t}"),
        None => format!("[resource: {uri}, {} not shown]", res["mimeType"].as_str().unwrap_or("binary")),
    }
}

/// A `resources/read` result as an [`Outcome`]: text contents as text,
/// images as images, other binary contents described.
pub fn resource_outcome(uri: &str, r: &Value) -> Outcome {
    let mut content = Vec::new();
    for res in r["contents"].as_array().into_iter().flatten() {
        let mime = res["mimeType"].as_str().unwrap_or_default();
        match (res["text"].as_str(), res["blob"].as_str()) {
            (Some(t), _) => content.push(Content::Text(t.to_owned())),
            (None, Some(b)) if mime.starts_with("image/") && b.len() <= IMAGE_MAX / 3 * 4 => {
                content.push(Content::Image { mime_type: mime.to_owned(), data: b.to_owned() })
            }
            _ => content.push(Content::Text(resource_text(res))),
        }
    }
    if content.is_empty() {
        return Outcome::failed("empty", format!("{uri}: the server returned no contents"));
    }
    let mut o = Outcome { ok: true, summary: String::new(), content };
    o.summary = format!("{} bytes", o.text().len());
    o
}

/// Puts a server's questions to the user through the host and reports its
/// progress there.
pub struct HostHandler<'a> {
    pub host: &'a mut dyn Host,
    /// Who asks, e.g. `mcp github`.
    pub source: String,
    pub call_id: &'a str,
    asked: u32,
}

impl<'a> HostHandler<'a> {
    pub fn new(host: &'a mut dyn Host, server: &str, call_id: &'a str) -> Self {
        Self { host, source: format!("mcp {server}"), call_id, asked: 0 }
    }
}

impl Handler for HostHandler<'_> {
    fn request<'a>(&'a mut self, method: &'a str, params: &'a Value) -> BoxFuture<'a, Result<Value, (i64, String)>> {
        Box::pin(async move {
            if method != "elicitation/create" {
                return Err((METHOD_NOT_FOUND, format!("method not found: {method}")));
            }
            self.asked += 1;
            let request_id = format!("e-{}-{}", self.call_id, self.asked);
            let message = params["message"].as_str().unwrap_or_default().to_owned();
            let mode = match (params["mode"].as_str(), params["url"].as_str()) {
                (Some("url"), Some(url)) => ElicitMode::Url { url: url.to_owned() },
                (Some("url"), None) => return Err((-32602, "a url elicitation needs a `url`".into())),
                _ => ElicitMode::Form { schema: params.get("requestedSchema").cloned().unwrap_or_else(|| json!({"type": "object"})) },
            };
            let (kind, schema, url) = match &mode {
                ElicitMode::Form { schema } => ("form", Some(schema.clone()), None),
                ElicitMode::Url { url } => ("url", None, Some(url.clone())),
            };
            self.host.emit(EventKind::Elicitation {
                request_id: request_id.clone(),
                call_id: self.call_id.to_owned(),
                source: self.source.clone(),
                message: message.clone(),
                mode: kind.into(),
                schema,
                url,
            });
            let question = Elicit { request_id: request_id.clone(), call_id: self.call_id.to_owned(), source: self.source.clone(), message, mode };
            let got = self.host.elicit(question).await;
            self.host.emit(EventKind::ElicitationResult { request_id, action: got.action });
            let action = match got.action {
                ElicitAction::Accept => "accept",
                ElicitAction::Decline => "decline",
                ElicitAction::Cancel => "cancel",
            };
            Ok(match got.content {
                Some(content) if got.action == ElicitAction::Accept => json!({"action": action, "content": content}),
                _ => json!({"action": action}),
            })
        })
    }

    fn notification(&mut self, method: &str, params: &Value) {
        if method != "notifications/progress" {
            return;
        }
        let amount = match (params["progress"].as_f64(), params["total"].as_f64()) {
            (Some(p), Some(t)) if t > 0.0 => format!("{:.0}%", p / t * 100.0),
            (Some(p), _) => format!("{p}"),
            _ => String::new(),
        };
        let note = match params["message"].as_str() {
            Some(m) if amount.is_empty() => m.to_owned(),
            Some(m) => format!("{amount} · {m}"),
            None => amount,
        };
        if !note.is_empty() {
            self.host.progress(self.call_id, &note);
        }
    }
}

/// Whether a server is a local process, on the local network or on the
/// internet, and what that means for confinement.
pub fn reach(transport: &str, target: &str) -> (Network, Confined) {
    match transport {
        "stdio" => (Network::None, Confined::User),
        _ if is_local(target) => (Network::Lan, Confined::Remote),
        _ => (Network::Internet, Confined::Remote),
    }
}

/// True for a URL on this machine or a private network.
pub fn is_local(url: &str) -> bool {
    let host = url.split_once("://").map_or(url, |(_, r)| r);
    let host = host.split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split(']').next().unwrap_or(host).trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or(host)
    };
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".local") || host.ends_with(".lan") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => false,
    }
}

/// One of a server's own tools.
pub struct McpTool {
    pub meta: Meta,
    pub clients: Arc<McpClients>,
    pub server: usize,
    pub def: ToolDef,
}

impl Tool for McpTool {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        args_summary(input)
    }

    /// Always-allow covers the tool, whatever its arguments.
    fn always(&self, _: &str) -> String {
        "*".into()
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let name = self.clients.server_name(self.server).to_owned();
            // `${secret:name}` in the arguments becomes the value on the wire.
            let input = match cx.secrets.fill_json(cx.session, &input, &self.meta.id) {
                Ok(v) => v,
                Err(e) => return Outcome::err(e.to_string()),
            };
            let mut handler = HostHandler::new(&mut *cx.host, &name, cx.call_id);
            self.clients.call_tool(self.server, &self.def, &input, &mut handler).await
        })
    }
}

/// `mcp.<server>.resource_list` and `mcp.<server>.resource_read`.
pub struct ResourceTool {
    pub meta: Meta,
    pub clients: Arc<McpClients>,
    pub server: usize,
    pub read: bool,
}

impl ResourceTool {
    pub fn schema(read: bool) -> Value {
        if read {
            json!({"type": "object", "properties": {
                "uri": {"type": "string", "description": "The resource's URI, from the listing or a resource link"}
            }, "required": ["uri"]})
        } else {
            json!({"type": "object", "properties": {
                "cursor": {"type": "string", "description": "For the next page: the cursor the last page ended with"}
            }})
        }
    }
}

impl Tool for ResourceTool {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        input["uri"].as_str().unwrap_or_default().to_owned()
    }

    fn always(&self, _: &str) -> String {
        "*".into()
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let name = self.clients.server_name(self.server).to_owned();
            let mut handler = HostHandler::new(&mut *cx.host, &name, cx.call_id);
            if self.read {
                match input["uri"].as_str() {
                    Some(uri) => self.clients.read_resource(self.server, uri, &mut handler).await,
                    None => Outcome::err("missing string argument `uri`"),
                }
            } else {
                self.clients.list_resources(self.server, input["cursor"].as_str()).await
            }
        })
    }
}

/// A skill a server serves (the Skills extension): calling it reads the
/// skill's `SKILL.md` from the server.
pub struct RemoteSkill {
    pub meta: Meta,
    pub clients: Arc<McpClients>,
    pub server: usize,
    pub uri: String,
    pub name: String,
}

impl Tool for RemoteSkill {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn summary(&self, _: &Value) -> String {
        self.name.clone()
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, _: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let server = self.clients.server_name(self.server).to_owned();
            let mut handler = HostHandler::new(&mut *cx.host, &server, cx.call_id);
            let o = self.clients.read_resource(self.server, &self.uri, &mut handler).await;
            if !o.ok {
                return o;
            }
            let text = o.text();
            let (_, body) = crate::skills::format::parse(&text);
            let read = super::tool_id(&server, "resource_read");
            let dir = self.uri.rsplit_once('/').map_or(self.uri.as_str(), |(d, _)| d);
            Outcome::ok(
                format!("loaded skill {}", self.name),
                format!(
                    "Skill served by MCP server `{server}` at {}\nIts other files are resources under {dir}/; read them with the {read} tool.\n\n{}",
                    self.uri,
                    body.trim()
                ),
            )
        })
    }
}

/// The metadata of a remote skill's tool.
pub fn remote_skill_meta(server: &str, uri: &str, name: &str, description: &str, network: Network) -> Meta {
    let description = if description.trim().is_empty() {
        format!("Load the `{name}` skill: packaged instructions for a task.")
    } else {
        format!("Skill: {} Call this before starting such a task; it returns the instructions to follow.", description.trim())
    };
    Meta::new(crate::skills::tool_id(name), description, json!({"type": "object", "properties": {}}), Source::Skill)
        .network(network)
        .sandbox(Confined::Remote)
        .provenance(format!("MCP server `{server}`: {uri}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_checks_header_annotations() {
        let schema = json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "query": {"type": "string"},
            "opts": {"type": "object", "properties": {"tenant": {"type": "integer", "x-mcp-header": "Tenant"}}}
        }});
        let headers = param_headers(&schema).unwrap();
        assert_eq!(
            headers,
            [(vec!["opts".to_owned(), "tenant".to_owned()], "Mcp-Param-Tenant".to_owned()), (vec!["region".to_owned()], "Mcp-Param-Region".to_owned())]
        );
        let def = ToolDef { name: "t".into(), exposed: "mcp__s__t".into(), description: String::new(), schema, output_schema: None, param_headers: headers };
        assert_eq!(
            headers_for(&def, &json!({"region": "us-west1", "query": "x", "opts": {"tenant": 42}})),
            [("Mcp-Param-Tenant".to_owned(), "42".to_owned()), ("Mcp-Param-Region".to_owned(), "us-west1".to_owned())]
        );
        // A missing or null argument sends no header; a value that is not plain ASCII is encoded.
        assert_eq!(headers_for(&def, &json!({"region": null})), []);
        assert_eq!(headers_for(&def, &json!({"region": "Hello, 世界"}))[0].1, "=?base64?SGVsbG8sIOS4lueVjA==?=");
        // Invalid annotations reject the tool.
        for bad in [
            json!({"properties": {"a": {"type": "string", "x-mcp-header": ""}}}),
            json!({"properties": {"a": {"type": "string", "x-mcp-header": "has space"}}}),
            json!({"properties": {"a": {"type": "object", "x-mcp-header": "A"}}}),
            json!({"properties": {"a": {"type": "string", "x-mcp-header": "Dup"}, "b": {"type": "string", "x-mcp-header": "dup"}}}),
        ] {
            assert!(param_headers(&bad).is_err(), "{bad}");
        }
        assert_eq!(param_headers(&json!({"type": "object"})).unwrap(), []);
    }

    #[test]
    fn tells_local_servers_from_remote_ones() {
        for local in ["http://127.0.0.1:8080/mcp", "http://localhost/mcp", "http://192.168.1.4/x", "http://[::1]:9/mcp", "http://nas.local/mcp", "http://10.0.0.2"] {
            assert!(is_local(local), "{local}");
        }
        for remote in ["https://api.example.com/mcp", "https://user@example.com/x", "http://8.8.8.8/mcp"] {
            assert!(!is_local(remote), "{remote}");
        }
        assert_eq!(reach("stdio", "npx server"), (Network::None, Confined::User));
        assert_eq!(reach("http", "https://example.com/mcp"), (Network::Internet, Confined::Remote));
        assert_eq!(reach("http", "http://127.0.0.1:1/mcp"), (Network::Lan, Confined::Remote));
    }

    #[test]
    fn keeps_images_and_structured_output() {
        let o = outcome_of(&json!({"content": [
            {"type": "text", "text": "here"},
            {"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "resource_link", "uri": "file:///a", "name": "a"},
        ]}));
        assert_eq!(o.images(), [("image/png".to_owned(), "AAAA".to_owned())]);
        assert_eq!(o.text(), "here\n[image: image/png, 3 bytes]\n[resource link: a file:///a]");
        let o = outcome_of(&json!({"content": [], "structuredContent": {"temp": 21}}));
        assert_eq!(o.content, [Content::Json(json!({"temp": 21}))]);
        let o = outcome_of(&json!({"content": [{"type": "text", "text": "boom"}], "isError": true}));
        assert!(!o.ok && o.summary == "boom");
        let r = resource_outcome("file:///x", &json!({"contents": [
            {"uri": "file:///x", "text": "hello"},
            {"uri": "file:///y.png", "mimeType": "image/png", "blob": "AAAA"},
            {"uri": "file:///z.zip", "mimeType": "application/zip", "blob": "AAAA"},
        ]}));
        assert_eq!(r.images().len(), 1);
        assert!(r.text().starts_with("hello\n") && r.text().contains("file:///z.zip, application/zip not shown"));
        assert!(!resource_outcome("file:///x", &json!({"contents": []})).ok);
    }
}
