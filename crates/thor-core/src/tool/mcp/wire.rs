//! JSON-RPC plumbing shared by the MCP transports: errors, replies, what a
//! server may ask of the client, and the router for connections that carry
//! several exchanges at once (stdio, legacy HTTP+SSE).

use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{mpsc, oneshot};

/// The current revision: stateless, every request carries its version and
/// the client's capabilities in `_meta`.
pub const MODERN: &str = "2026-07-28";
/// The newest revision that opens with an `initialize` handshake.
pub const LEGACY: &str = "2025-11-25";
/// The oldest revision thor speaks.
pub const OLDEST: &str = "2024-11-05";
/// Every revision with a handshake, newest first.
pub const LEGACY_VERSIONS: &[&str] = &[LEGACY, "2025-06-18", "2025-03-26", OLDEST];

/// JSON-RPC error codes only a modern server sends: header mismatch, a
/// missing client capability, an unsupported protocol version.
pub const MODERN_ERRORS: &[i64] = &[-32020, -32021, -32022];
pub const UNSUPPORTED_VERSION: i64 = -32022;
pub const METHOD_NOT_FOUND: i64 = -32601;

/// Log lines kept per server.
const LOG_LINES: usize = 50;

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The server answered with a JSON-RPC error.
    Rpc { code: i64, message: String, data: Value },
    /// An HTTP status without a JSON-RPC error in the body.
    Http { status: u16, body: String },
    /// HTTP 401: the server wants (new) authorization. `challenge` is its
    /// `WWW-Authenticate` header.
    Unauthorized { challenge: String },
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Rpc { code, message, .. } => write!(f, "{message} (JSON-RPC error {code})"),
            Error::Http { status, body } if body.is_empty() => write!(f, "HTTP {status}"),
            Error::Http { status, body } => write!(f, "HTTP {status}: {body}"),
            Error::Unauthorized { .. } => f.write_str("HTTP 401: login needed"),
            Error::Other(m) => f.write_str(m),
        }
    }
}

impl Error {
    /// An error only a server of the current revision sends.
    pub fn is_modern(&self) -> bool {
        matches!(self, Error::Rpc { code, .. } if MODERN_ERRORS.contains(code))
    }
}

pub type Reply = Result<Value, Error>;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A JSON-RPC response object as a [`Reply`].
pub fn reply_of(v: &Value) -> Reply {
    match v.get("error") {
        Some(e) => Err(Error::Rpc {
            code: e["code"].as_i64().unwrap_or(0),
            message: e["message"].as_str().unwrap_or("unknown error").to_owned(),
            data: e.get("data").cloned().unwrap_or(Value::Null),
        }),
        None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
    }
}

/// The response to request `id` in a message or batch, if there is one.
pub fn find_response(v: &Value, id: u64) -> Option<Reply> {
    match v {
        Value::Array(items) => items.iter().find_map(|m| find_response(m, id)),
        Value::Object(m) if m.get("id").and_then(Value::as_u64) == Some(id) && !m.contains_key("method") => {
            Some(reply_of(v))
        }
        _ => None,
    }
}

pub fn response(id: &Value, result: Result<Value, (i64, String)>) -> Value {
    match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    }
}

/// Answers what a server asks of the client while a request is running:
/// elicitation (a question for the user) and progress.
pub trait Handler: Send {
    /// A request from the server. `Err` is a JSON-RPC error (code, message).
    fn request<'a>(&'a mut self, method: &'a str, params: &'a Value) -> BoxFuture<'a, Result<Value, (i64, String)>>;

    fn notification(&mut self, _method: &str, _params: &Value) {}
}

/// A handler for when nobody is there to ask: questions are cancelled.
pub struct Quiet;

impl Handler for Quiet {
    fn request<'a>(&'a mut self, method: &'a str, _: &'a Value) -> BoxFuture<'a, Result<Value, (i64, String)>> {
        Box::pin(async move {
            match method {
                "elicitation/create" => Ok(json!({"action": "cancel"})),
                _ => Err((METHOD_NOT_FOUND, format!("method not found: {method}"))),
            }
        })
    }
}

/// What a server sent that is not the response someone is waiting for.
#[derive(Debug)]
pub enum Incoming {
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
}

#[derive(Default)]
struct Pending {
    waiting: HashMap<u64, oneshot::Sender<Reply>>,
    closed: bool,
}

/// Routes the messages of a connection that carries several exchanges:
/// responses go to their waiters; requests thor can answer on its own
/// (`ping`, `roots/list`, a refusal for sampling) are answered at once;
/// questions for the user and progress wait for a request that is running.
pub struct Router {
    pending: Mutex<Pending>,
    inbox_tx: mpsc::UnboundedSender<Incoming>,
    inbox: tokio::sync::Mutex<mpsc::UnboundedReceiver<Incoming>>,
    /// A `list_changed` notification arrived.
    dirty: AtomicBool,
    /// The server's log messages (`notifications/message`), newest last.
    logs: Mutex<VecDeque<String>>,
    /// The working directory as a `file://` URI, the one root thor has.
    root: Option<String>,
}

/// The `roots/list` result for a working directory.
pub fn roots(root: Option<&str>) -> Value {
    let roots: Vec<Value> = root.iter().map(|uri| json!({"uri": uri, "name": "working directory"})).collect();
    json!({"roots": roots})
}

impl Router {
    pub fn new(root: Option<String>) -> Arc<Self> {
        let (inbox_tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            pending: Mutex::default(),
            inbox_tx,
            inbox: tokio::sync::Mutex::new(rx),
            dirty: AtomicBool::new(false),
            logs: Mutex::default(),
            root,
        })
    }

    /// Route one message from the server. Returns what to send back, if
    /// anything.
    pub fn incoming(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned().filter(|v| !v.is_null());
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match (msg.get("method").and_then(Value::as_str), id) {
            (Some(method), Some(id)) => match method {
                "ping" => Some(response(&id, Ok(json!({})))),
                "roots/list" => Some(response(&id, Ok(roots(self.root.as_deref())))),
                "sampling/createMessage" => Some(response(&id, Err((METHOD_NOT_FOUND, "this client does not support sampling".into())))),
                "elicitation/create" => {
                    let _ = self.inbox_tx.send(Incoming::Request { id, method: method.to_owned(), params });
                    None
                }
                _ => Some(response(&id, Err((METHOD_NOT_FOUND, format!("method not found: {method}"))))),
            },
            (Some(method), None) => {
                match method {
                    m if m.ends_with("/list_changed") => self.dirty.store(true, Ordering::SeqCst),
                    "notifications/message" => {
                        let mut logs = lock(&self.logs);
                        if logs.len() == LOG_LINES {
                            logs.pop_front();
                        }
                        let data = &params["data"];
                        let text = data.as_str().map(str::to_owned).unwrap_or_else(|| data.to_string());
                        logs.push_back(format!("{}: {text}", params["level"].as_str().unwrap_or("info")));
                    }
                    "notifications/progress" => {
                        let _ = self.inbox_tx.send(Incoming::Notification { method: method.to_owned(), params });
                    }
                    _ => {}
                }
                None
            }
            (None, Some(Value::Number(n))) => {
                if let Some(tx) = n.as_u64().and_then(|n| lock(&self.pending).waiting.remove(&n)) {
                    let _ = tx.send(reply_of(&msg));
                }
                None
            }
            _ => None,
        }
    }

    /// The connection ended: everyone waiting gets an error.
    pub fn close(&self) {
        let mut p = lock(&self.pending);
        p.closed = true;
        p.waiting.clear();
    }

    /// Wait for the response to `id`. None when the connection is closed.
    pub fn register(&self, id: u64) -> Option<oneshot::Receiver<Reply>> {
        let (tx, rx) = oneshot::channel();
        let mut p = lock(&self.pending);
        if p.closed {
            return None;
        }
        p.waiting.insert(id, tx);
        Some(rx)
    }

    pub fn forget(&self, id: u64) {
        lock(&self.pending).waiting.remove(&id);
    }

    /// A list changed since this was last asked.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
    }

    pub fn logs(&self) -> Vec<String> {
        lock(&self.logs).iter().cloned().collect()
    }

    /// Wait for a response, answering what the server asks meanwhile through
    /// `handler`; `send` writes thor's answers back. None when the
    /// connection closed first.
    pub async fn wait(
        &self,
        mut rx: oneshot::Receiver<Reply>,
        handler: &mut dyn Handler,
        send: &(dyn Fn(Value) -> BoxFuture<'static, ()> + Sync),
    ) -> Option<Reply> {
        loop {
            let mut inbox = tokio::select! {
                biased;
                r = &mut rx => return r.ok(),
                guard = self.inbox.lock() => guard,
            };
            tokio::select! {
                biased;
                r = &mut rx => return r.ok(),
                m = inbox.recv() => match m {
                    Some(Incoming::Request { id, method, params }) => {
                        let result = handler.request(&method, &params).await;
                        send(response(&id, result)).await;
                    }
                    Some(Incoming::Notification { method, params }) => handler.notification(&method, &params),
                    None => return rx.await.ok(),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Answers(Vec<String>);
    impl Handler for Answers {
        fn request<'a>(&'a mut self, method: &'a str, params: &'a Value) -> BoxFuture<'a, Result<Value, (i64, String)>> {
            Box::pin(async move {
                self.0.push(format!("{method} {}", params["message"].as_str().unwrap_or_default()));
                Ok(json!({"action": "accept", "content": {"name": "octocat"}}))
            })
        }
        fn notification(&mut self, method: &str, params: &Value) {
            self.0.push(format!("{method} {}", params["progress"]));
        }
    }

    #[tokio::test]
    async fn routes_responses_requests_and_notifications() {
        let r = Router::new(Some("file:///work".into()));
        // Answered on the spot.
        assert_eq!(r.incoming(json!({"jsonrpc":"2.0","id":"s1","method":"ping"})), Some(json!({"jsonrpc":"2.0","id":"s1","result":{}})));
        let roots = r.incoming(json!({"id": 7, "method": "roots/list"})).unwrap();
        assert_eq!(roots["result"]["roots"][0]["uri"], "file:///work");
        let no = r.incoming(json!({"id": 8, "method": "sampling/createMessage", "params": {}})).unwrap();
        assert_eq!(no["error"]["code"], METHOD_NOT_FOUND);
        assert!(no["error"]["message"].as_str().unwrap().contains("sampling"));
        assert_eq!(r.incoming(json!({"id": 9, "method": "weird/thing"})).unwrap()["error"]["code"], METHOD_NOT_FOUND);
        // Lists and logs are remembered.
        assert!(!r.take_dirty());
        assert_eq!(r.incoming(json!({"method": "notifications/tools/list_changed"})), None);
        assert!(r.take_dirty() && !r.take_dirty());
        r.incoming(json!({"method": "notifications/message", "params": {"level": "warning", "data": "disk almost full"}}));
        assert_eq!(r.logs(), ["warning: disk almost full"]);

        // A question and a progress note reach the request that is running; then its response.
        let rx = r.register(1).unwrap();
        r.incoming(json!({"id": "q1", "method": "elicitation/create", "params": {"message": "who?"}}));
        r.incoming(json!({"method": "notifications/progress", "params": {"progress": 3}}));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let out = sent.clone();
        let send = move |v: Value| -> BoxFuture<'static, ()> {
            let out = out.clone();
            Box::pin(async move { lock(&out).push(v) })
        };
        let mut h = Answers(Vec::new());
        let waiting = r.wait(rx, &mut h, &send);
        let finish = async {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            r.incoming(json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}));
        };
        let (reply, ()) = tokio::join!(waiting, finish);
        assert_eq!(reply, Some(Ok(json!({"ok": true}))));
        assert_eq!(h.0, ["elicitation/create who?", "notifications/progress 3"]);
        assert_eq!(lock(&sent)[0], json!({"jsonrpc":"2.0","id":"q1","result":{"action":"accept","content":{"name":"octocat"}}}));

        // Errors, and a closed connection.
        let rx = r.register(2).unwrap();
        r.incoming(json!({"id": 2, "error": {"code": -32022, "message": "Unsupported protocol version", "data": {"supported": ["2025-11-25"]}}}));
        let e = rx.await.unwrap().unwrap_err();
        assert!(e.is_modern() && e.to_string().contains("Unsupported protocol version"));
        let rx = r.register(3).unwrap();
        r.close();
        assert!(r.wait(rx, &mut Quiet, &send).await.is_none());
        assert!(r.register(4).is_none());
    }

    #[test]
    fn finds_responses_in_batches() {
        let batch = json!([{"method": "notifications/progress"}, {"id": 4, "result": {"x": 1}}]);
        assert_eq!(find_response(&batch, 4), Some(Ok(json!({"x": 1}))));
        assert_eq!(find_response(&batch, 5), None);
        assert_eq!(find_response(&json!({"id": 4, "method": "ping"}), 4), None, "a request is not a response");
    }
}
