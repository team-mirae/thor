//! The three ways thor reaches an MCP server: stdio (a child process, one
//! JSON-RPC message per line), Streamable HTTP (one POST per message, the
//! answer as JSON or a server-sent event stream) and the deprecated
//! HTTP+SSE transport of 2024-11-05, kept for old servers.

use super::wire::{find_response, lock, response, Error, Handler, Reply, Router};
use crate::sse::SseParser;
use futures::future::BoxFuture;
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

/// Lines of a stdio server's stderr kept for error messages.
const STDERR_LINES: usize = 20;

/// Per-request extras.
#[derive(Debug, Default, Clone)]
pub struct Opts {
    /// Extra HTTP headers: tool parameters a server wants mirrored
    /// (`Mcp-Param-*`). Other transports ignore them.
    pub headers: Vec<(String, String)>,
    /// Abandoning this request tells the server nothing (the first probe,
    /// which an old server may not understand).
    pub silent: bool,
}

pub trait Transport: Send + Sync {
    /// `stdio`, `http` or `sse`.
    fn kind(&self) -> &'static str;

    /// Send a request and wait for its response. What the server asks or
    /// reports meanwhile goes to `handler`. Dropping the future abandons the
    /// request (and tells a stdio server so).
    fn request<'a>(&'a self, id: u64, msg: &'a Value, opts: &'a Opts, handler: &'a mut dyn Handler) -> BoxFuture<'a, Reply>;

    fn notify<'a>(&'a self, msg: &'a Value) -> BoxFuture<'a, Result<(), Error>>;

    /// A list the server offers changed since this was last asked.
    fn take_dirty(&self) -> bool {
        false
    }

    /// The server's recent log lines.
    fn logs(&self) -> Vec<String> {
        Vec::new()
    }

    /// The protocol version in use, once known, and whether it is a
    /// stateless (per-request metadata) one. HTTP sends it as headers.
    fn set_version(&self, _version: Option<&str>, _modern: bool) {}

    /// The OAuth access token to send, if the server needs one.
    fn set_bearer(&self, _token: Option<String>) {}
}

// ---------------------------------------------------------------------------
// stdio

type Writer = Arc<tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;

async fn write_line(w: &Writer, msg: &Value) -> std::io::Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    let mut w = w.lock().await;
    w.write_all(line.as_bytes()).await?;
    w.flush().await
}

/// Newline-delimited JSON-RPC over a reader/writer pair (a child's stdout
/// and stdin, or an in-process pipe in tests).
pub struct Stdio {
    writer: Writer,
    router: Arc<Router>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Killed when dropped.
    _child: Option<tokio::process::Child>,
}

impl Drop for Stdio {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Stdio {
    pub fn spawn(command: &str, args: &[String], env: &[(String, String)], cwd: Option<&Path>, root: Option<String>) -> Result<Self, String> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        // Own process group, so Ctrl-C in the terminal (which stops a turn)
        // does not also kill the servers.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| format!("could not start `{command}`: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("child pipes missing".into());
        };
        Ok(Self::from_io(stdout, stdin, Some(stderr), Some(child), root))
    }

    pub fn from_io<R, W, E>(reader: R, writer: W, stderr: Option<E>, child: Option<tokio::process::Child>, root: Option<String>) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
        E: AsyncRead + Send + Unpin + 'static,
    {
        let writer: Writer = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let router = Router::new(root);
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let mut tasks = Vec::new();

        let (err_done_tx, err_done_rx) = oneshot::channel::<()>();
        if let Some(e) = stderr {
            let tail = tail.clone();
            tasks.push(tokio::spawn(async move {
                let mut lines = BufReader::new(e).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let mut t = lock(&tail);
                    if t.len() == STDERR_LINES {
                        t.pop_front();
                    }
                    t.push_back(l);
                }
                drop(err_done_tx);
            }));
        } else {
            drop(err_done_tx);
        }

        let (w, r) = (writer.clone(), router.clone());
        tasks.push(tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                let items = match msg {
                    Value::Array(items) => items,
                    m => vec![m],
                };
                for m in items {
                    if let Some(reply) = r.incoming(m) {
                        let _ = write_line(&w, &reply).await;
                    }
                }
            }
            // Give the stderr reader a moment so error messages carry the server's last words.
            let _ = tokio::time::timeout(Duration::from_millis(500), err_done_rx).await;
            r.close();
        }));

        Self { writer, router, stderr: tail, tasks, _child: child }
    }

    fn closed_error(&self) -> Error {
        let tail = lock(&self.stderr);
        if tail.is_empty() {
            Error::Other("server closed the connection".into())
        } else {
            let lines: Vec<&str> = tail.iter().map(String::as_str).collect();
            Error::Other(format!("server closed the connection; stderr: {}", lines.join("\n")))
        }
    }
}

/// Forgets a request's waiter when its future ends; when it ends early (a
/// stopped turn, a timeout), tells the server the request is cancelled.
struct Pending<'a> {
    router: &'a Router,
    writer: &'a Writer,
    id: u64,
    done: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.router.forget(self.id);
        if !self.done
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let w = self.writer.clone();
            let note = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": self.id}});
            rt.spawn(async move {
                let _ = write_line(&w, &note).await;
            });
        }
    }
}

impl Transport for Stdio {
    fn kind(&self) -> &'static str {
        "stdio"
    }

    fn request<'a>(&'a self, id: u64, msg: &'a Value, opts: &'a Opts, handler: &'a mut dyn Handler) -> BoxFuture<'a, Reply> {
        Box::pin(async move {
            let Some(rx) = self.router.register(id) else { return Err(self.closed_error()) };
            let mut pending = Pending { router: &self.router, writer: &self.writer, id, done: opts.silent };
            if write_line(&self.writer, msg).await.is_err() {
                // The reader sees the end of output soon; wait so the error carries stderr.
                let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
                pending.done = true;
                return Err(self.closed_error());
            }
            let w = self.writer.clone();
            let send = move |v: Value| -> BoxFuture<'static, ()> {
                let w = w.clone();
                Box::pin(async move {
                    let _ = write_line(&w, &v).await;
                })
            };
            let reply = self.router.wait(rx, handler, &send).await;
            pending.done = true;
            reply.unwrap_or_else(|| Err(self.closed_error()))
        })
    }

    fn notify<'a>(&'a self, msg: &'a Value) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move { write_line(&self.writer, msg).await.map_err(|_| self.closed_error()) })
    }

    fn take_dirty(&self) -> bool {
        self.router.take_dirty()
    }

    fn logs(&self) -> Vec<String> {
        self.router.logs()
    }
}

// ---------------------------------------------------------------------------
// HTTP

/// A header value as it is, or in the `=?base64?…?=` form when it cannot be
/// a plain ASCII header value (or looks like that form itself).
pub fn header_value(v: &str) -> String {
    let plain = !v.is_empty()
        && v.bytes().all(|b| (0x20..0x7f).contains(&b))
        && v.trim() == v
        && !(v.starts_with("=?base64?") && v.ends_with("?="));
    if plain { v.to_owned() } else { format!("=?base64?{}?=", crate::b64::encode(v.as_bytes())) }
}

/// What every POST and GET to a server carries.
#[derive(Clone)]
struct Common {
    client: reqwest::Client,
    headers: Vec<(String, String)>,
    bearer: Arc<Mutex<Option<String>>>,
}

impl Common {
    fn apply(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut authorized = false;
        for (k, v) in &self.headers {
            authorized |= k.eq_ignore_ascii_case("authorization");
            req = req.header(k.as_str(), v.as_str());
        }
        // A header the user configured wins over a saved login.
        if !authorized && let Some(token) = lock(&self.bearer).clone() {
            req = req.bearer_auth(token);
        }
        req
    }
}

/// Turn a response that is not a success into an error: 401 asks for a
/// login; a JSON-RPC error in the body is that error; anything else is the
/// HTTP status.
async fn failure(url: &str, resp: reqwest::Response) -> Error {
    let status = resp.status();
    if status.as_u16() == 401 {
        let challenge = resp
            .headers()
            .get_all("www-authenticate")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(", ");
        return Error::Unauthorized { challenge };
    }
    let body = resp.text().await.unwrap_or_default();
    if let Ok(v) = serde_json::from_str::<Value>(&body)
        && v.get("error").is_some_and(|e| e["code"].is_i64())
        && let Err(e) = super::wire::reply_of(&v)
    {
        return e;
    }
    let _ = url;
    Error::Http { status: status.as_u16(), body: crate::truncate(body.trim(), 300) }
}

/// Streamable HTTP: one POST per message; the response is JSON or an SSE
/// stream scoped to the request.
pub struct Http {
    common: Common,
    url: String,
    /// Legacy revisions only: the session the server opened.
    session: Mutex<Option<String>>,
    /// The protocol version in use and whether it is a stateless one.
    version: Mutex<Option<(String, bool)>>,
}

impl Http {
    pub fn new(client: reqwest::Client, url: String, headers: Vec<(String, String)>) -> Self {
        Self {
            common: Common { client, headers, bearer: Arc::default() },
            url,
            session: Mutex::new(None),
            version: Mutex::new(None),
        }
    }

    fn build(&self, msg: &Value, opts: &Opts) -> reqwest::RequestBuilder {
        let mut req = self
            .common
            .client
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(msg.to_string());
        req = self.common.apply(req);
        match lock(&self.version).clone() {
            Some((v, true)) => {
                // The stateless revisions repeat the method and its target
                // in headers, so gateways can route on them.
                req = req.header("mcp-protocol-version", v);
                if let Some(method) = msg["method"].as_str() {
                    req = req.header("mcp-method", method);
                    let name = match method {
                        "tools/call" | "prompts/get" => msg["params"]["name"].as_str(),
                        "resources/read" => msg["params"]["uri"].as_str(),
                        _ => None,
                    };
                    if let Some(n) = name {
                        req = req.header("mcp-name", header_value(n));
                    }
                }
                for (k, v) in &opts.headers {
                    req = req.header(k.as_str(), v.as_str());
                }
            }
            Some((v, false)) => {
                req = req.header("mcp-protocol-version", v);
                if let Some(s) = lock(&self.session).clone() {
                    req = req.header("mcp-session-id", s);
                }
            }
            None => {
                if let Some(s) = lock(&self.session).clone() {
                    req = req.header("mcp-session-id", s);
                }
            }
        }
        req
    }

    async fn post(&self, msg: &Value, id: Option<u64>, opts: &Opts, handler: &mut dyn Handler) -> Reply {
        let resp = self.build(msg, opts).send().await.map_err(|e| Error::Other(format!("{}: {e}", self.url)))?;
        if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *lock(&self.session) = Some(s.to_owned());
        }
        if !resp.status().is_success() {
            return Err(failure(&self.url, resp).await);
        }
        let Some(id) = id else { return Ok(Value::Null) };
        let sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.to_ascii_lowercase().starts_with("text/event-stream"));
        if !sse {
            let v: Value = resp.json().await.map_err(|e| Error::Other(format!("bad JSON response: {e}")))?;
            return find_response(&v, id).unwrap_or_else(|| Err(Error::Other("response did not answer the request".into())));
        }
        let legacy = !lock(&self.version).as_ref().is_some_and(|(_, modern)| *modern);
        let mut stream = resp.bytes_stream();
        let mut parser = SseParser::default();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Error::Other(format!("{}: {e}", self.url)))?;
            for ev in parser.push(&chunk) {
                let Ok(v) = serde_json::from_str::<Value>(&ev.data) else { continue };
                if let Some(r) = find_response(&v, id) {
                    return r;
                }
                let items = match v {
                    Value::Array(items) => items,
                    m => vec![m],
                };
                for m in items {
                    let params = m.get("params").cloned().unwrap_or(Value::Null);
                    match (m["method"].as_str(), m.get("id").filter(|i| !i.is_null())) {
                        // Legacy revisions let the server ask mid-stream; the
                        // answer goes back as a POST of its own.
                        (Some(method), Some(rid)) if legacy => {
                            let result = match method {
                                "ping" => Ok(json!({})),
                                _ => handler.request(method, &params).await,
                            };
                            let answer = response(rid, result);
                            let _ = self.build(&answer, &Opts::default()).send().await;
                        }
                        (Some(method), None) => handler.notification(method, &params),
                        _ => {}
                    }
                }
            }
        }
        Err(Error::Other("event stream ended without a response".into()))
    }
}

impl Transport for Http {
    fn kind(&self) -> &'static str {
        "http"
    }

    fn request<'a>(&'a self, id: u64, msg: &'a Value, opts: &'a Opts, handler: &'a mut dyn Handler) -> BoxFuture<'a, Reply> {
        Box::pin(self.post(msg, Some(id), opts, handler))
    }

    fn notify<'a>(&'a self, msg: &'a Value) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move { self.post(msg, None, &Opts::default(), &mut super::wire::Quiet).await.map(|_| ()) })
    }

    fn set_version(&self, version: Option<&str>, modern: bool) {
        *lock(&self.version) = version.map(|v| (v.to_owned(), modern));
    }

    fn set_bearer(&self, token: Option<String>) {
        *lock(&self.common.bearer) = token;
    }
}

// ---------------------------------------------------------------------------
// HTTP+SSE (2024-11-05), deprecated

/// How long an old server may take to say where messages are POSTed.
const ENDPOINT_WAIT: Duration = Duration::from_secs(10);

/// The transport of protocol version 2024-11-05: a GET opens one long SSE
/// stream that first names an endpoint; requests are POSTed there and every
/// answer arrives on the stream.
pub struct SseLegacy {
    common: Common,
    endpoint: String,
    router: Arc<Router>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SseLegacy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn post_to(common: &Common, url: &str, msg: &Value) -> Result<(), Error> {
    let req = common.client.post(url).header("content-type", "application/json").body(msg.to_string());
    let resp = common.apply(req).send().await.map_err(|e| Error::Other(format!("{url}: {e}")))?;
    if resp.status().is_success() { Ok(()) } else { Err(failure(url, resp).await) }
}

impl SseLegacy {
    pub async fn connect(
        client: reqwest::Client,
        url: &str,
        headers: Vec<(String, String)>,
        bearer: Option<String>,
        root: Option<String>,
    ) -> Result<Self, Error> {
        let common = Common { client, headers, bearer: Arc::new(Mutex::new(bearer)) };
        let req = common.client.get(url).header("accept", "text/event-stream");
        let resp = common.apply(req).send().await.map_err(|e| Error::Other(format!("{url}: {e}")))?;
        if !resp.status().is_success() {
            return Err(failure(url, resp).await);
        }
        let base = reqwest::Url::parse(url).map_err(|e| Error::Other(format!("{url}: {e}")))?;
        let router = Router::new(root);
        let (found_tx, found_rx) = oneshot::channel::<String>();
        let (r, c) = (router.clone(), common.clone());
        let task = tokio::spawn(async move {
            let mut found = Some(found_tx);
            let mut endpoint: Option<String> = None;
            let mut stream = resp.bytes_stream();
            let mut parser = SseParser::default();
            while let Some(Ok(chunk)) = stream.next().await {
                for ev in parser.push(&chunk) {
                    if ev.event.as_deref() == Some("endpoint") {
                        if let Ok(u) = base.join(ev.data.trim()) {
                            endpoint = Some(u.to_string());
                            if let Some(tx) = found.take() {
                                let _ = tx.send(u.to_string());
                            }
                        }
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(&ev.data) else { continue };
                    if let (Some(reply), Some(to)) = (r.incoming(msg), &endpoint) {
                        let _ = post_to(&c, to, &reply).await;
                    }
                }
            }
            r.close();
        });
        match tokio::time::timeout(ENDPOINT_WAIT, found_rx).await {
            Ok(Ok(endpoint)) => Ok(Self { common, endpoint, router, task }),
            _ => {
                task.abort();
                Err(Error::Other(format!("{url}: no `endpoint` event; not an HTTP+SSE server")))
            }
        }
    }
}

impl Transport for SseLegacy {
    fn kind(&self) -> &'static str {
        "sse"
    }

    fn request<'a>(&'a self, id: u64, msg: &'a Value, _: &'a Opts, handler: &'a mut dyn Handler) -> BoxFuture<'a, Reply> {
        Box::pin(async move {
            let closed = || Error::Other("the server closed the event stream".into());
            let Some(rx) = self.router.register(id) else { return Err(closed()) };
            struct Forget<'a>(&'a Router, u64);
            impl Drop for Forget<'_> {
                fn drop(&mut self) {
                    self.0.forget(self.1);
                }
            }
            let _forget = Forget(&self.router, id);
            post_to(&self.common, &self.endpoint, msg).await?;
            let (common, endpoint) = (self.common.clone(), self.endpoint.clone());
            let send = move |v: Value| -> BoxFuture<'static, ()> {
                let (common, endpoint) = (common.clone(), endpoint.clone());
                Box::pin(async move {
                    let _ = post_to(&common, &endpoint, &v).await;
                })
            };
            self.router.wait(rx, handler, &send).await.unwrap_or_else(|| Err(closed()))
        })
    }

    fn notify<'a>(&'a self, msg: &'a Value) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(post_to(&self.common, &self.endpoint, msg))
    }

    fn take_dirty(&self) -> bool {
        self.router.take_dirty()
    }

    fn logs(&self) -> Vec<String> {
        self.router.logs()
    }

    fn set_bearer(&self, token: Option<String>) {
        *lock(&self.common.bearer) = token;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_use_the_base64_form_when_they_must() {
        assert_eq!(header_value("us-west1"), "us-west1");
        assert_eq!(header_value("file:///projects/myapp/config.json"), "file:///projects/myapp/config.json");
        assert_eq!(header_value("Hello, 世界"), "=?base64?SGVsbG8sIOS4lueVjA==?=");
        assert_eq!(header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(header_value("line1\nline2"), "=?base64?bGluZTEKbGluZTI=?=");
        assert_eq!(header_value("=?base64?literal?="), "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?=");
    }
}
