//! One connection to an MCP server: which protocol era it speaks, requests
//! with the metadata that era wants, and the round trips a server needs when
//! it asks for input in the middle of a request.
//!
//! Eras. A **modern** server (revision 2026-07-28) is stateless: there is no
//! handshake, every request carries its protocol version, the client's name
//! and its capabilities in `_meta`, and `server/discover` says what the
//! server offers. A **legacy** server (2025-11-25 and earlier) opens with
//! `initialize`. thor probes with `server/discover` and falls back to
//! `initialize` on anything that is not an answer only a modern server
//! gives.

use super::transport::{Opts, Transport};
use super::wire::{roots, Error, Handler, Quiet, Reply, LEGACY_VERSIONS, MODERN, OLDEST, UNSUPPORTED_VERSION};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Most pages read from one list.
const MAX_PAGES: usize = 100;
/// Most times a request is retried because the server asked for input.
const MAX_ROUNDS: usize = 8;
/// The Skills extension: Agent Skills served over MCP.
pub const SKILLS: &str = "io.modelcontextprotocol/skills";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    Modern,
    Legacy,
}

impl Era {
    pub fn name(self) -> &'static str {
        match self {
            Era::Modern => "stateless",
            Era::Legacy => "handshake",
        }
    }
}

pub struct Conn {
    pub transport: Box<dyn Transport>,
    next_id: AtomicU64,
    pub era: Era,
    pub version: String,
    /// The server's capabilities.
    pub caps: Value,
    /// The server's name and version, as it reports them.
    pub info: Value,
    pub instructions: Option<String>,
    /// The working directory as a `file://` URI.
    root: Option<String>,
}

/// What thor can do, as a legacy `initialize` or a modern `_meta` declares
/// it: questions for the user in both forms, and skills. No sampling.
fn capabilities(era: Era) -> Value {
    let mut caps = json!({
        "elicitation": {"form": {}, "url": {}},
        "extensions": {SKILLS: {}},
    });
    if era == Era::Legacy {
        // Deprecated in 2026-07-28; older servers may still ask for it.
        caps["roots"] = json!({"listChanged": false});
    }
    caps
}

fn client_info() -> Value {
    json!({"name": "thor", "version": env!("CARGO_PKG_VERSION")})
}

impl Conn {
    /// Find out which era the server speaks and open the connection.
    /// `probe` is how long a stdio server gets to answer `server/discover`
    /// before it is taken for a legacy one.
    pub async fn open(transport: Box<dyn Transport>, root: Option<String>, probe: Duration) -> Result<Self, Error> {
        let mut conn = Self {
            transport,
            next_id: AtomicU64::new(1),
            era: Era::Modern,
            version: MODERN.to_owned(),
            caps: Value::Null,
            info: Value::Null,
            instructions: None,
            root,
        };
        conn.transport.set_version(Some(MODERN), true);
        let (mut quiet, opts) = (Quiet, Opts { silent: true, ..Default::default() });
        let probed = tokio::time::timeout(probe, conn.raw("server/discover", json!({}), &mut quiet, &opts)).await.ok();
        match probed {
            // Only a modern server answers the probe with its versions.
            Some(Ok(r)) if r["supportedVersions"].is_array() => {
                let supported: Vec<&str> = r["supportedVersions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if supported.is_empty() || supported.contains(&MODERN) {
                    conn.adopt_discovery(&r);
                    return Ok(conn);
                }
                // A server of both eras that dropped this revision: use the handshake.
                conn.handshake(&supported).await?;
                Ok(conn)
            }
            Some(Err(e @ Error::Unauthorized { .. })) => Err(e),
            Some(Err(Error::Rpc { code: UNSUPPORTED_VERSION, data, .. })) => {
                let supported: Vec<&str> = data["supported"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if supported.iter().any(|v| LEGACY_VERSIONS.contains(v)) {
                    conn.handshake(&supported).await?;
                    Ok(conn)
                } else {
                    Err(Error::Other(format!(
                        "the server speaks MCP {} only; thor speaks {MODERN} and {} to {OLDEST}",
                        supported.join(", "),
                        LEGACY_VERSIONS[0]
                    )))
                }
            }
            // Anything else, or silence: a legacy server.
            other => match conn.handshake(&[]).await {
                Ok(()) => Ok(conn),
                // A slow modern server that missed the probe rejects the
                // handshake: ask again, without the short wait.
                Err(Error::Rpc { .. }) if other.is_none() => {
                    conn.era = Era::Modern;
                    conn.transport.set_version(Some(MODERN), true);
                    let r = conn.raw("server/discover", json!({}), &mut Quiet, &Opts::default()).await?;
                    conn.adopt_discovery(&r);
                    Ok(conn)
                }
                Err(e) => Err(e),
            },
        }
    }

    fn adopt_discovery(&mut self, r: &Value) {
        self.era = Era::Modern;
        self.version = MODERN.to_owned();
        self.caps = r.get("capabilities").cloned().unwrap_or(Value::Null);
        self.info = r["_meta"]["io.modelcontextprotocol/serverInfo"].clone();
        self.instructions = r["instructions"].as_str().map(str::to_owned);
    }

    /// The `initialize` handshake of the legacy revisions. `supported`, when
    /// the server named its versions, picks the newest one thor also speaks.
    async fn handshake(&mut self, supported: &[&str]) -> Result<(), Error> {
        self.era = Era::Legacy;
        self.transport.set_version(None, false);
        let first = LEGACY_VERSIONS.iter().find(|v| supported.contains(v)).copied().unwrap_or(LEGACY_VERSIONS[0]);
        let params = |v: &str| json!({"protocolVersion": v, "capabilities": capabilities(Era::Legacy), "clientInfo": client_info()});
        let r = match self.raw("initialize", params(first), &mut Quiet, &Opts::default()).await {
            // A server that rejects the version it was offered: try the oldest.
            Err(Error::Rpc { .. }) if first != OLDEST => self.raw("initialize", params(OLDEST), &mut Quiet, &Opts::default()).await?,
            r => r?,
        };
        // A server may answer with a version thor does not know; the parts
        // thor uses are the same in every released legacy revision.
        self.version = r["protocolVersion"].as_str().unwrap_or(OLDEST).to_owned();
        self.transport.set_version(Some(&self.version), false);
        self.caps = r.get("capabilities").cloned().unwrap_or(Value::Null);
        self.info = r.get("serverInfo").cloned().unwrap_or(Value::Null);
        self.instructions = r["instructions"].as_str().map(str::to_owned);
        self.transport.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await
    }

    /// The server declared this capability (`tools`, `resources`, `prompts`).
    pub fn has(&self, capability: &str) -> bool {
        self.caps.get(capability).is_some()
    }

    /// The settings of an extension the server declared.
    pub fn extension(&self, id: &str) -> Option<&Value> {
        self.caps.get("extensions").and_then(|e| e.get(id))
    }

    /// One request, as it is.
    async fn raw(&self, method: &str, mut params: Value, handler: &mut dyn Handler, opts: &Opts) -> Reply {
        if self.era == Era::Modern {
            if !params.is_object() {
                params = json!({});
            }
            // Every request of a stateless revision describes itself.
            let meta = params.as_object_mut().expect("an object").entry("_meta").or_insert_with(|| json!({}));
            if let Some(m) = meta.as_object_mut() {
                m.insert("io.modelcontextprotocol/protocolVersion".into(), self.version.clone().into());
                m.insert("io.modelcontextprotocol/clientInfo".into(), client_info());
                m.insert("io.modelcontextprotocol/clientCapabilities".into(), capabilities(Era::Modern));
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.transport.request(id, &msg, opts, handler).await
    }

    /// A request, with the round trips a modern server may need: when the
    /// result says `input_required`, the questions in it are answered
    /// through `handler` and the request is sent again with the answers and
    /// the server's `requestState`.
    pub async fn request(&self, method: &str, params: Value, handler: &mut dyn Handler, opts: &Opts) -> Reply {
        let mut params = params;
        for _ in 0..MAX_ROUNDS {
            let r = self.raw(method, params.clone(), handler, opts).await?;
            if r["resultType"].as_str() != Some("input_required") {
                return Ok(r);
            }
            let mut answers = Map::new();
            let none = Map::new();
            let asked = r["inputRequests"].as_object().unwrap_or(&none);
            for (key, req) in asked {
                let (m, p) = (req["method"].as_str().unwrap_or_default(), &req["params"]);
                let answer = match m {
                    "elicitation/create" => handler.request(m, p).await,
                    "roots/list" => Ok(roots(self.root.as_deref())),
                    other => Err((0, format!("the server asked for `{other}`, which thor does not support"))),
                };
                match answer {
                    Ok(v) => answers.insert(key.clone(), v),
                    Err((_, why)) => return Err(Error::Other(why)),
                };
            }
            if asked.is_empty() {
                // Nothing to answer: the server is waiting for something
                // out of band (a page the user was sent to).
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            if !params.is_object() {
                params = json!({});
            }
            params["inputResponses"] = Value::Object(answers);
            match r.get("requestState") {
                Some(state) => params["requestState"] = state.clone(),
                None => {
                    params.as_object_mut().expect("an object").remove("requestState");
                }
            }
        }
        Err(Error::Other(format!("the server kept asking for input after {MAX_ROUNDS} rounds")))
    }

    /// Every item of a paged list (`tools/list` → `tools`), and how long the
    /// server says the list stays fresh.
    pub async fn list(&self, method: &str, key: &str) -> Result<(Vec<Value>, Option<Duration>), Error> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut ttl = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let r = self.raw(method, params, &mut Quiet, &Opts::default()).await?;
            items.extend(r[key].as_array().into_iter().flatten().cloned());
            ttl = r["ttlMs"].as_u64().map(Duration::from_millis).or(ttl);
            cursor = r["nextCursor"].as_str().filter(|c| !c.is_empty()).map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok((items, ttl))
    }
}
