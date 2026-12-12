//! The `courier` source: HTTP out and in, without a shell, with every
//! request and every port declared up front (see [`manifest`]).
//!
//! Outbound, each declared route is a tool (`courier.github.issues.create`)
//! and `courier.request` reaches the hosts the user listed, nothing else.
//! Keys come from the key store by reference (`${key:NAME}` in the
//! manifest) and session secrets by `${secret:NAME}` in the call; neither
//! is shown to the model, and both are removed from what comes back.
//! Redirects are not followed: a `Location` is reported, so a key is never
//! carried to a host the user did not name.
//!
//! Inbound, see [`inbound`]: listeners for webhooks and callbacks.

pub mod inbound;
pub mod manifest;
pub mod openapi;

pub use manifest::{Loaded, Manifest};

use crate::tool::{first_line, CallCx, Confined, Content, Meta, Network, Outcome, Source, Tool};
use futures::future::BoxFuture;
use manifest::{Route, Service};
use serde_json::{json, Map, Value};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How long a request may take.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Most bytes of a response body read.
const BODY_MAX: usize = 256 * 1024;
/// Key values shorter than this are not removed from responses (too short
/// to replace safely).
const KEY_MIN: usize = 8;

/// Looks up `${key:NAME}`: a key saved with `thor auth set NAME`, else the
/// environment variable `NAME`.
#[derive(Clone)]
pub struct Keys(Arc<Lookup>);

type Lookup = dyn Fn(&str) -> Option<String> + Send + Sync;

impl Default for Keys {
    fn default() -> Self {
        Keys(Arc::new(|name| crate::auth::get(name).or_else(|| std::env::var(name).ok().filter(|v| !v.is_empty()))))
    }
}

impl Keys {
    pub fn new(f: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        Keys(Arc::new(f))
    }

    /// `text` with every `${key:NAME}` replaced. `used` collects what was
    /// put in, to take it out of the response again.
    pub fn expand(&self, text: &str, used: &mut Vec<(String, String)>) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = text;
        while let Some(i) = rest.find("${key:") {
            let after = &rest[i + 6..];
            let Some(end) = after.find('}') else { break };
            let name = &after[..end];
            let value = (self.0)(name).ok_or_else(|| format!("no key named `{name}`: save it with `thor auth set {name}`"))?;
            out.push_str(&rest[..i]);
            out.push_str(&value);
            used.push((name.to_owned(), value));
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }
}

/// A client that never follows redirects.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(concat!("thor/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("TLS backend available")
    })
}

/// Percent-encode one path segment or query value.
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A JSON value as the text of a path segment, query value or header.
fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn query_string(q: &Value) -> String {
    let mut parts = Vec::new();
    for (k, v) in q.as_object().into_iter().flatten() {
        match v {
            Value::Null => {}
            Value::Array(items) => parts.extend(items.iter().map(|i| format!("{}={}", enc(k), enc(&plain(i))))),
            v => parts.push(format!("{}={}", enc(k), enc(&plain(v)))),
        }
    }
    parts.join("&")
}

/// One request, ready to send.
struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Value>,
    /// Key values put in, to remove from the response.
    keys: Vec<(String, String)>,
}

async fn send(r: Request) -> Outcome {
    let method = match reqwest::Method::from_bytes(r.method.to_ascii_uppercase().as_bytes()) {
        Ok(m) => m,
        Err(_) => return Outcome::err(format!("`{}` is not an HTTP method", r.method)),
    };
    let mut req = client().request(method, &r.url).timeout(TIMEOUT);
    let mut typed = false;
    for (k, v) in &r.headers {
        typed |= k.eq_ignore_ascii_case("content-type");
        req = req.header(k.as_str(), v.as_str());
    }
    req = match &r.body {
        None | Some(Value::Null) => req,
        // A string body goes as it is; anything else as JSON.
        Some(Value::String(s)) => req.body(s.clone()),
        Some(v) if typed => req.body(v.to_string()),
        Some(v) => req.header("content-type", "application/json").body(v.to_string()),
    };
    let scrub = |text: String| {
        let mut text = text;
        for (name, value) in &r.keys {
            if value.len() >= KEY_MIN {
                text = text.replace(value.as_str(), &format!("[key:{name}]"));
            }
        }
        text
    };
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) => return Outcome::err(scrub(format!("{}: {e}", r.url))),
    };
    let status = resp.status();
    let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let (ctype, location) = (header("content-type"), header("location"));
    let mut bytes = Vec::new();
    let mut stream = resp;
    let mut cut = false;
    while let Ok(Some(chunk)) = stream.chunk().await {
        if bytes.len() + chunk.len() > BODY_MAX {
            bytes.extend_from_slice(&chunk[..BODY_MAX - bytes.len()]);
            cut = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    let ctype = ctype.unwrap_or_default();
    let textual = ctype.is_empty() || ["text/", "json", "xml", "javascript", "x-www-form-urlencoded"].iter().any(|t| ctype.contains(t));
    let mut text = format!("HTTP {}", status.as_u16());
    if let Some(reason) = status.canonical_reason() {
        text.push_str(&format!(" {reason}"));
    }
    if !ctype.is_empty() {
        text.push_str(&format!("\ncontent-type: {ctype}"));
    }
    if let Some(l) = location {
        text.push_str(&format!("\nlocation: {l} (not followed)"));
    }
    if !bytes.is_empty() {
        text.push_str("\n\n");
        if textual {
            text.push_str(&String::from_utf8_lossy(&bytes));
        } else {
            text.push_str(&format!("[{} bytes of {ctype} not shown]", bytes.len()));
        }
        if cut {
            text.push_str(&format!("\n… the body was cut at {BODY_MAX} bytes"));
        }
    }
    let text = scrub(text);
    Outcome { ok: status.is_success(), summary: first_line(&text), content: vec![Content::Text(text)] }
}

fn reach(urls: &[&str]) -> Network {
    if urls.iter().all(|u| crate::mcp::map::is_local(u)) { Network::Lan } else { Network::Internet }
}

/// One declared route.
struct RouteTool {
    meta: Meta,
    service: Service,
    route: Route,
    keys: Keys,
}

impl RouteTool {
    fn new(name: &str, service: &Service, route: &Route, origin: &str, keys: Keys) -> Self {
        let params = manifest::path_params(&route.path);
        let mut props = Map::new();
        for p in &params {
            props.insert(p.clone(), json!({"type": "string", "description": format!("Goes into the path as {{{p}}}")}));
        }
        let method = route.method.to_ascii_uppercase();
        props.insert(
            "query".into(),
            route.query_schema.clone().unwrap_or_else(|| json!({"type": "object", "description": "Query parameters, if any"})),
        );
        let has_body = route.body_schema.is_some() || matches!(method.as_str(), "POST" | "PUT" | "PATCH");
        if has_body {
            props.insert("body".into(), route.body_schema.clone().unwrap_or_else(|| json!({"description": "The JSON body"})));
        }
        let mut required: Vec<Value> = params.iter().map(|p| json!(p)).collect();
        if route.body_schema.is_some() {
            required.push(json!("body"));
        }
        let about = if route.description.trim().is_empty() { String::new() } else { format!("{} ", route.description.trim()) };
        let description = format!(
            "{about}({method} {}{} through courier. Credentials are added by thor. Use ${{secret:NAME}} for a session secret.)",
            service.base.trim_end_matches('/'),
            route.path
        );
        let meta = Meta::new(
            format!("courier.{name}.{}", route.id),
            description,
            json!({"type": "object", "properties": props, "required": required}),
            Source::Courier,
        )
        .network(reach(&[&service.base]))
        .sandbox(Confined::Remote)
        .provenance(format!("courier service `{name}` ({origin})"));
        Self { meta, service: service.clone(), route: route.clone(), keys }
    }

    /// The path with its `{name}` arguments put in.
    fn path(&self, input: &Value) -> String {
        let mut path = self.route.path.clone();
        for p in manifest::path_params(&self.route.path) {
            let value = input.get(&p).map(plain).unwrap_or_else(|| format!("{{{p}}}"));
            path = path.replace(&format!("{{{p}}}"), &enc(&value));
        }
        path
    }
}

impl Tool for RouteTool {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        format!("{} {}", self.route.method.to_ascii_uppercase(), self.path(input))
    }

    fn summary(&self, input: &Value) -> String {
        let mut s = format!("{} {}{}", self.route.method.to_ascii_uppercase(), self.service.base.trim_end_matches('/'), self.path(input));
        let uses = crate::tool::secret::vault::refs_json(input);
        if !uses.is_empty() {
            let refs: Vec<String> = uses.iter().map(|n| format!("${{secret:{n}}}")).collect();
            s.push_str(&format!("  uses {}", refs.join(", ")));
        }
        s
    }

    fn always(&self, _: &str) -> String {
        "*".into()
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let input = match cx.secrets.fill_json(cx.session, &input, &self.meta.id) {
                Ok(v) => v,
                Err(e) => return Outcome::err(e.to_string()),
            };
            if let Some(missing) = manifest::path_params(&self.route.path).iter().find(|p| input.get(p.as_str()).is_none()) {
                return Outcome::err(format!("missing argument `{missing}`"));
            }
            let mut url = format!("{}{}", self.service.base.trim_end_matches('/'), self.path(&input));
            let query = query_string(&input["query"]);
            if !query.is_empty() {
                url.push(if url.contains('?') { '&' } else { '?' });
                url.push_str(&query);
            }
            let mut keys = Vec::new();
            let mut headers = Vec::new();
            let declared = self.service.headers.iter().chain(self.service.auth.iter().map(|a| (&a.header, &a.value)));
            for (k, v) in declared {
                match self.keys.expand(v, &mut keys) {
                    Ok(v) => headers.push((k.clone(), v)),
                    Err(e) => return Outcome::err(e),
                }
            }
            send(Request { method: self.route.method.clone(), url, headers, body: input.get("body").cloned(), keys }).await
        })
    }
}

/// `courier.request`: an ad-hoc call, only to hosts the user listed.
struct RequestTool {
    meta: Meta,
    hosts: Vec<String>,
}

/// The host of an `http(s)` URL, lower case, without port.
fn host_of(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.host_str().map(str::to_ascii_lowercase)).flatten()
}

impl Tool for RequestTool {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        format!("{} {}", input["method"].as_str().unwrap_or("GET").to_ascii_uppercase(), input["url"].as_str().unwrap_or_default())
    }

    /// Always-allow covers the method on that host.
    fn always(&self, subject: &str) -> String {
        let (method, url) = subject.split_once(' ').unwrap_or(("GET", subject));
        match reqwest::Url::parse(url) {
            Ok(u) => format!("{method} {}/*", u.origin().ascii_serialization()),
            Err(_) => "*".into(),
        }
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            // The host is checked on what the model wrote, before any
            // secret is put in.
            let Some(url) = input["url"].as_str() else { return Outcome::err("missing string argument `url`") };
            let Some(host) = host_of(url) else { return Outcome::err(format!("`{url}` is not an http(s) URL")) };
            if !manifest::host_allowed(&self.hosts, &host) {
                return Outcome::failed(
                    "host not listed",
                    format!(
                        "courier.request may only reach the hosts the user listed ({}); `{host}` is not one. Tell the user: they can add it to `hosts` under [courier] in thor.toml.",
                        self.hosts.join(", ")
                    ),
                );
            }
            let input = match cx.secrets.fill_json(cx.session, &input, &self.meta.id) {
                Ok(v) => v,
                Err(e) => return Outcome::err(e.to_string()),
            };
            let headers = input["headers"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), plain(v))).collect();
            send(Request {
                method: input["method"].as_str().unwrap_or("GET").to_owned(),
                url: input["url"].as_str().unwrap_or(url).to_owned(),
                headers,
                body: input.get("body").cloned(),
                keys: Vec::new(),
            })
            .await
        })
    }
}

/// The outbound tools of a loaded manifest: one per route, and
/// `courier.request` when hosts are listed.
pub fn tools(loaded: &Loaded, keys: &Keys) -> Vec<Arc<dyn Tool>> {
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    for (name, service) in &loaded.manifest.services {
        let origin = loaded.origin.get(name).map(String::as_str).unwrap_or("thor.toml");
        for route in &service.routes {
            out.push(Arc::new(RouteTool::new(name, service, route, origin, keys.clone())));
        }
    }
    let hosts = &loaded.manifest.hosts;
    if !hosts.is_empty() {
        let urls: Vec<String> = hosts.iter().map(|h| format!("http://{}", h.trim_start_matches("*."))).collect();
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        out.push(Arc::new(RequestTool {
            meta: Meta::new(
                "courier.request",
                format!(
                    "Send one HTTP request and return the status and body. Only these hosts can be reached: {}. Redirects are not followed. Use ${{secret:NAME}} anywhere in the call for a session secret.",
                    hosts.join(", ")
                ),
                json!({"type": "object", "properties": {
                    "method": {"type": "string", "description": "GET (default), POST, PUT, PATCH, DELETE or HEAD"},
                    "url": {"type": "string"},
                    "headers": {"type": "object", "additionalProperties": {"type": "string"}},
                    "body": {"description": "A string is sent as it is; anything else as JSON"}
                }, "required": ["url"]}),
                Source::Courier,
            )
            .network(reach(&urls))
            .sandbox(Confined::Remote)
            .provenance("courier hosts"),
            hosts: hosts.clone(),
        }));
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testutil::{call_tool_in, Rec};
    use crate::tool::secret::{Origin, Vault};
    use std::path::Path;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// What a test server saw: request line, lower-cased headers, body.
    pub(crate) type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

    /// A tiny HTTP server answering every request with `respond(request line)`:
    /// (status, extra header lines, body).
    pub(crate) async fn server(respond: impl Fn(&str) -> (u16, String, String) + Send + Sync + 'static) -> (String, Seen) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let seen: Seen = Arc::default();
        let (log, respond) = (seen.clone(), Arc::new(respond));
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = l.accept().await.unwrap();
                let (log, respond) = (log.clone(), respond.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, body) = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        if let Some(i) = text.find("\r\n\r\n") {
                            let head = text[..i].to_owned();
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                                .unwrap_or(0);
                            if buf.len() >= i + 4 + len {
                                break (head, text[i + 4..i + 4 + len].to_owned());
                            }
                        }
                        if n == 0 {
                            return;
                        }
                    };
                    let line = head.lines().next().unwrap_or_default().to_owned();
                    let (status, extra, payload) = respond(&line);
                    log.lock().unwrap().push((line, head.to_ascii_lowercase(), body));
                    let resp = format!("HTTP/1.1 {status} X\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{payload}", payload.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, seen)
    }

    fn loaded(toml: &str) -> Loaded {
        Loaded { manifest: Manifest::from_toml(toml).unwrap(), ..Default::default() }
    }

    fn keys() -> Keys {
        Keys::new(|name| (name == "github").then(|| "ghp_0123456789abcdef".to_owned()))
    }

    async fn run(tool: &dyn Tool, input: Value, vault: &Vault) -> Outcome {
        let mut host = Rec::new(crate::events::Decision::AllowOnce);
        call_tool_in(tool, input, Path::new("."), vault, &mut host).await
    }

    #[tokio::test]
    async fn a_route_sends_what_was_declared_and_hides_the_key() {
        let (base, seen) = server(|line| {
            if line.starts_with("POST /repos/team%20mirae/thor/issues") {
                // The server echoes the token back, as some do.
                (201, "content-type: application/json\r\n".into(), r#"{"number": 7, "token": "ghp_0123456789abcdef"}"#.into())
            } else {
                (404, String::new(), "nope".into())
            }
        })
        .await;
        let l = loaded(&format!(
            r#"
[service.github]
base = "{base}/"
auth = {{ header = "Authorization", value = "Bearer ${{key:github}}" }}
headers = {{ "X-GitHub-Api-Version" = "2022-11-28" }}

[[service.github.route]]
id = "issues.create"
method = "POST"
path = "/repos/{{owner}}/{{repo}}/issues"
description = "Open an issue."
body_schema = {{ type = "object", properties = {{ title = {{ type = "string" }} }}, required = ["title"] }}
"#
        ));
        let tools = tools(&l, &keys());
        assert_eq!(tools.len(), 1, "no hosts listed: no courier.request");
        let t = &tools[0];
        let m = t.meta();
        assert_eq!((m.id.as_str(), m.name.as_str()), ("courier.github.issues.create", "courier_github_issues_create"));
        assert_eq!((m.source, m.network, m.sandbox), (Source::Courier, Network::Lan, Confined::Remote));
        assert_eq!(m.input_schema["required"], json!(["owner", "repo", "body"]));
        assert!(m.description.starts_with("Open an issue. (POST ") && !m.description.contains("ghp_"));

        let vault = Vault::memory();
        vault.set("test", "note", "s3cr3t-value-123", Origin::User, false).unwrap();
        let input = json!({"owner": "team mirae", "repo": "thor", "query": {"labels": ["a", "b"], "n": 2},
            "body": {"title": "It broke", "body": "token ${secret:note}"}});
        assert_eq!(t.subject(&input), "POST /repos/team%20mirae/thor/issues");
        assert!(t.summary(&input).ends_with("/repos/team%20mirae/thor/issues  uses ${secret:note}"), "{}", t.summary(&input));

        let o = run(t.as_ref(), input, &vault).await;
        assert!(o.ok, "{o:?}");
        assert_eq!(o.summary, "HTTP 201 Created");
        assert!(o.text().contains(r#""number": 7"#) && o.text().contains("[key:github]") && !o.text().contains("ghp_"), "{}", o.text());
        let (line, head, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(line, "POST /repos/team%20mirae/thor/issues?labels=a&labels=b&n=2 HTTP/1.1");
        assert!(head.contains("authorization: bearer ghp_0123456789abcdef") && head.contains("x-github-api-version: 2022-11-28"));
        assert!(head.contains("content-type: application/json"));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"title": "It broke", "body": "token s3cr3t-value-123"}));

        // A missing argument, a missing key and an unknown secret fail before anything is sent.
        assert!(!run(t.as_ref(), json!({"owner": "a", "body": {}}), &vault).await.ok);
        let no_key = super::tools(&l, &Keys::new(|_| None));
        let o = run(no_key[0].as_ref(), json!({"owner": "a", "repo": "b", "body": {}}), &vault).await;
        assert!(!o.ok && o.text().contains("thor auth set github"), "{}", o.text());
        assert!(!run(t.as_ref(), json!({"owner": "a", "repo": "b", "body": "${secret:nope}"}), &vault).await.ok);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn requests_go_only_to_listed_hosts_and_never_follow_redirects() {
        let (base, seen) = server(|line| {
            if line.starts_with("GET /moved") {
                (302, "location: https://elsewhere.test/x\r\n".into(), String::new())
            } else {
                (200, "content-type: text/plain\r\n".into(), "hello".into())
            }
        })
        .await;
        let l = loaded("hosts = [\"127.0.0.1\"]");
        let tools = tools(&l, &keys());
        let t = &tools[0];
        assert_eq!(t.meta().id, "courier.request");
        let vault = Vault::memory();

        let o = run(t.as_ref(), json!({"url": format!("{base}/ok"), "headers": {"X-Test": "1"}}), &vault).await;
        assert!(o.ok && o.text().ends_with("\n\nhello"), "{}", o.text());
        assert!(seen.lock().unwrap()[0].1.contains("x-test: 1"));
        let post = json!({"method": "post", "url": format!("{base}/form"), "body": "a=1"});
        assert_eq!(t.subject(&post), format!("POST {base}/form"));
        assert_eq!(t.always(&t.subject(&post)), format!("POST {base}/*"));
        assert!(run(t.as_ref(), post, &vault).await.ok);
        assert_eq!(seen.lock().unwrap()[1].2, "a=1", "a string body goes as it is");

        // A redirect is reported, not followed.
        let o = run(t.as_ref(), json!({"url": format!("{base}/moved")}), &vault).await;
        assert!(!o.ok && o.text().contains("location: https://elsewhere.test/x (not followed)"), "{}", o.text());

        // Anything else is refused before a connection is made, whatever the key store holds.
        for url in ["https://example.com/", "http://127.0.0.1.evil.test/", "file:///etc/passwd", "not a url"] {
            let o = run(t.as_ref(), json!({"url": url, "headers": {"Authorization": "${key:github}"}}), &vault).await;
            assert!(!o.ok, "{url}");
        }
        // ${key:…} is not expanded in what the model writes.
        let o = run(t.as_ref(), json!({"url": format!("{base}/k"), "headers": {"X-K": "${key:github}"}}), &vault).await;
        assert!(o.ok);
        assert!(seen.lock().unwrap().last().unwrap().1.contains("x-k: ${key:github}"));
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn expands_keys_and_remembers_them() {
        let mut used = Vec::new();
        assert_eq!(keys().expand("Bearer ${key:github}!", &mut used).unwrap(), "Bearer ghp_0123456789abcdef!");
        assert_eq!(used, [("github".to_owned(), "ghp_0123456789abcdef".to_owned())]);
        assert_eq!(keys().expand("plain", &mut used).unwrap(), "plain");
        assert!(keys().expand("${key:other}", &mut used).unwrap_err().contains("thor auth set other"));
        assert_eq!(query_string(&json!({"a": "x y", "b": null, "c": true})), "a=x%20y&c=true");
        assert_eq!(host_of("https://API.Example.com:8443/x").as_deref(), Some("api.example.com"));
        assert_eq!(host_of("ftp://example.com"), None);
    }
}
