//! Logging in to an HTTP MCP server: OAuth 2.1, authorization code with
//! PKCE.
//!
//! thor never opens a browser. `thor mcp login NAME` prints the link and
//! waits for the browser to come back to a loopback address on this machine
//! (or, over SSH, for the address it ended on to be pasted). Tokens are kept
//! in the key store next to API keys, under `mcp:<server>`, and refreshed
//! when they run out.
//!
//! Finding the authorization server: the `resource_metadata` link in the
//! server's `WWW-Authenticate` challenge (or the well-known location), then
//! that server's own metadata. Registering: the client configured for the
//! server (`oauth = { client_id = "…" }`), else dynamic client registration
//! where the authorization server offers it.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The client thor was registered as, for authorization servers that do not
/// register clients themselves.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ClientConfig {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

/// What is kept in the key store for one server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    /// Seconds since the epoch.
    #[serde(default)]
    expires_at: Option<i64>,
    token_endpoint: String,
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    resource: String,
}

/// The name a server's login is saved under.
pub fn key(server: &str) -> String {
    format!("mcp:{server}")
}

/// Percent-encode for a query or form value.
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

fn dec(s: &str) -> String {
    let bytes = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        match bytes[i] {
            b'%' if bytes.get(i + 1..i + 3).is_some() => {
                match u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The parameters of a URL's query (or of a bare query string).
pub fn query(url: &str) -> Vec<(String, String)> {
    let q = url.split_once('?').map_or(url, |(_, q)| q);
    let q = q.split('#').next().unwrap_or(q);
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (dec(k), dec(v)),
            None => (dec(p), String::new()),
        })
        .collect()
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// A parameter of a `WWW-Authenticate` challenge: `resource_metadata="…"`.
pub fn challenge_param(challenge: &str, name: &str) -> Option<String> {
    let at = challenge.find(&format!("{name}="))?;
    let rest = &challenge[at + name.len() + 1..];
    Some(match rest.strip_prefix('"') {
        Some(q) => q.split('"').next().unwrap_or_default().to_owned(),
        None => rest.split([',', ' ']).next().unwrap_or_default().to_owned(),
    })
}

fn random(n: usize) -> Result<String, String> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(crate::b64::encode_url(&buf))
}

/// The PKCE challenge for a verifier (S256).
pub fn pkce_challenge(verifier: &str) -> String {
    crate::b64::encode_url(&Sha256::digest(verifier.as_bytes()))
}

async fn get_json(http: &reqwest::Client, url: &str) -> Option<Value> {
    let resp = http.get(url).header("accept", "application/json").send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

/// `scheme://host[:port]` and the path of a URL.
fn origin_and_path(url: &str) -> Option<(String, String)> {
    let u = reqwest::Url::parse(url).ok()?;
    let origin = u.origin().ascii_serialization();
    Some((origin, u.path().trim_end_matches('/').to_owned()))
}

/// Where to send the user and where to trade the code in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthServer {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub scopes: Vec<String>,
    /// The resource the token is for: the MCP server.
    pub resource: String,
}

/// Find the authorization server of an MCP server from the challenge it
/// answered with (which may be empty).
pub async fn discover(http: &reqwest::Client, server_url: &str, challenge: &str) -> Result<AuthServer, String> {
    let (origin, path) = origin_and_path(server_url).ok_or_else(|| format!("{server_url}: not a URL"))?;
    // The protected resource's own metadata names its authorization server.
    let mut candidates: Vec<String> = challenge_param(challenge, "resource_metadata").into_iter().collect();
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource{path}"));
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
    let mut resource_meta = None;
    for c in &candidates {
        if let Some(v) = get_json(http, c).await {
            resource_meta = Some(v);
            break;
        }
    }
    let issuer = resource_meta
        .as_ref()
        .and_then(|m| m["authorization_servers"][0].as_str())
        .map(str::to_owned)
        // Servers from before protected-resource metadata are their own
        // authorization server.
        .unwrap_or_else(|| origin.clone());
    let resource = resource_meta.as_ref().and_then(|m| m["resource"].as_str()).unwrap_or(server_url).to_owned();
    let mut scopes: Vec<String> = challenge_param(challenge, "scope").map(|s| s.split(' ').map(str::to_owned).collect()).unwrap_or_default();
    if scopes.is_empty()
        && let Some(m) = &resource_meta
    {
        scopes = m["scopes_supported"].as_array().into_iter().flatten().filter_map(|s| s.as_str()).map(str::to_owned).collect();
    }

    let (as_origin, as_path) = origin_and_path(&issuer).ok_or_else(|| format!("{issuer}: not a URL"))?;
    let well_known = [
        format!("{as_origin}/.well-known/oauth-authorization-server{as_path}"),
        format!("{as_origin}/.well-known/openid-configuration{as_path}"),
        format!("{as_origin}{as_path}/.well-known/openid-configuration"),
    ];
    for url in &well_known {
        if let Some(m) = get_json(http, url).await
            && let (Some(authorize), Some(token)) = (m["authorization_endpoint"].as_str(), m["token_endpoint"].as_str())
        {
            return Ok(AuthServer {
                authorization_endpoint: authorize.to_owned(),
                token_endpoint: token.to_owned(),
                registration_endpoint: m["registration_endpoint"].as_str().map(str::to_owned),
                scopes,
                resource,
            });
        }
    }
    if resource_meta.is_some() {
        return Err(format!("{issuer}: no authorization server metadata"));
    }
    // The fallback paths of the 2025-03-26 revision.
    Ok(AuthServer {
        authorization_endpoint: format!("{origin}/authorize"),
        token_endpoint: format!("{origin}/token"),
        registration_endpoint: Some(format!("{origin}/register")),
        scopes,
        resource,
    })
}

/// A login that is under way: the link was made, the code is awaited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// The link for the user to open.
    pub authorize_url: String,
    token_endpoint: String,
    client_id: String,
    client_secret: Option<String>,
    verifier: String,
    state: String,
    redirect_uri: String,
    resource: String,
}

/// Start a login: register a client if needed and make the link.
pub async fn begin(
    http: &reqwest::Client,
    server_url: &str,
    challenge: &str,
    configured: Option<&ClientConfig>,
    redirect_uri: &str,
) -> Result<Pending, String> {
    let auth = discover(http, server_url, challenge).await?;
    let (client_id, client_secret) = match configured {
        Some(c) => (c.client_id.clone(), c.client_secret.clone()),
        None => {
            let Some(register) = &auth.registration_endpoint else {
                return Err("the authorization server does not register clients itself; register thor there and add \
                            `oauth = { client_id = \"…\" }` to this server's config"
                    .into());
            };
            let body = json!({
                "client_name": "thor",
                "redirect_uris": [redirect_uri],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            });
            let resp = http.post(register).header("content-type", "application/json").body(body.to_string()).send().await.map_err(|e| format!("{register}: {e}"))?;
            let status = resp.status();
            let v: Value = resp.json().await.map_err(|e| format!("{register}: {e}"))?;
            match v["client_id"].as_str() {
                Some(id) if status.is_success() => (id.to_owned(), v["client_secret"].as_str().map(str::to_owned)),
                _ => return Err(format!("{register}: client registration failed (HTTP {status})")),
            }
        }
    };
    let scopes = match configured {
        Some(c) if !c.scopes.is_empty() => c.scopes.clone(),
        _ => auth.scopes.clone(),
    };
    let (verifier, state) = (random(32)?, random(16)?);
    let mut params = vec![
        ("response_type", "code".to_owned()),
        ("client_id", client_id.clone()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("code_challenge", pkce_challenge(&verifier)),
        ("code_challenge_method", "S256".to_owned()),
        ("state", state.clone()),
        ("resource", auth.resource.clone()),
    ];
    if !scopes.is_empty() {
        params.push(("scope", scopes.join(" ")));
    }
    let q: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let sep = if auth.authorization_endpoint.contains('?') { '&' } else { '?' };
    Ok(Pending {
        authorize_url: format!("{}{sep}{}", auth.authorization_endpoint, form(&q)),
        token_endpoint: auth.token_endpoint,
        client_id,
        client_secret,
        verifier,
        state,
        redirect_uri: redirect_uri.to_owned(),
        resource: auth.resource,
    })
}

async fn token_request(http: &reqwest::Client, endpoint: &str, pairs: &[(&str, &str)]) -> Result<Value, String> {
    let resp = http
        .post(endpoint)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(form(pairs))
        .send()
        .await
        .map_err(|e| format!("{endpoint}: {e}"))?;
    let status = resp.status();
    let v: Value = resp.json().await.map_err(|e| format!("{endpoint}: {e}"))?;
    if !status.is_success() || v["access_token"].as_str().is_none() {
        let why = v["error_description"].as_str().or(v["error"].as_str()).unwrap_or("no access token");
        return Err(format!("{endpoint}: {why} (HTTP {status})"));
    }
    Ok(v)
}

fn saved_from(v: &Value, old_refresh: Option<&str>, token_endpoint: &str, client_id: &str, client_secret: Option<&str>, resource: &str) -> Saved {
    Saved {
        access_token: v["access_token"].as_str().unwrap_or_default().to_owned(),
        refresh_token: v["refresh_token"].as_str().or(old_refresh).map(str::to_owned),
        expires_at: v["expires_in"].as_i64().map(|s| crate::now_secs() + s),
        token_endpoint: token_endpoint.to_owned(),
        client_id: client_id.to_owned(),
        client_secret: client_secret.map(str::to_owned),
        resource: resource.to_owned(),
    }
}

/// Finish a login with the address the browser was sent back to (or just
/// its query): check it, trade the code for tokens and save them.
pub async fn finish(http: &reqwest::Client, server: &str, pending: &Pending, callback: &str) -> Result<(), String> {
    let text = tokens(http, pending, callback).await?;
    crate::auth::set(&key(server), &text).map(|_| ()).map_err(|e| e.to_string())
}

/// The checks and the token call of [`finish`]: what would be saved.
pub(crate) async fn tokens(http: &reqwest::Client, pending: &Pending, callback: &str) -> Result<String, String> {
    let q = query(callback.trim());
    let get = |k: &str| q.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if let Some(e) = get("error") {
        return Err(format!("the authorization server said: {}", get("error_description").unwrap_or(e)));
    }
    let code = get("code").ok_or("that address has no `code`; paste the whole address the browser ended on")?;
    if get("state") != Some(pending.state.as_str()) {
        return Err("that address belongs to another login (the `state` does not match)".into());
    }
    let mut pairs = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", pending.redirect_uri.as_str()),
        ("client_id", pending.client_id.as_str()),
        ("code_verifier", pending.verifier.as_str()),
        ("resource", pending.resource.as_str()),
    ];
    if let Some(s) = &pending.client_secret {
        pairs.push(("client_secret", s));
    }
    let v = token_request(http, &pending.token_endpoint, &pairs).await?;
    let saved = saved_from(&v, None, &pending.token_endpoint, &pending.client_id, pending.client_secret.as_deref(), &pending.resource);
    serde_json::to_string(&saved).map_err(|e| e.to_string())
}

/// The access token saved for a server, refreshed first when it has run
/// out. None when there is no login (or it could not be refreshed).
pub async fn saved_token(http: &reqwest::Client, server: &str) -> Option<String> {
    let saved: Saved = serde_json::from_str(&crate::auth::get(&key(server))?).ok()?;
    let fresh = saved.expires_at.is_none_or(|t| t > crate::now_secs() + 30);
    if fresh {
        return Some(saved.access_token);
    }
    let refresh = saved.refresh_token.clone()?;
    let mut pairs = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", saved.client_id.as_str()),
        ("resource", saved.resource.as_str()),
    ];
    if let Some(s) = &saved.client_secret {
        pairs.push(("client_secret", s));
    }
    let v = token_request(http, &saved.token_endpoint, &pairs).await.ok()?;
    let next = saved_from(&v, Some(&refresh), &saved.token_endpoint, &saved.client_id, saved.client_secret.as_deref(), &saved.resource);
    let _ = crate::auth::set(&key(server), &serde_json::to_string(&next).ok()?);
    Some(next.access_token)
}

/// Forget a server's login. Returns whether there was one.
pub fn logout(server: &str) -> bool {
    crate::auth::remove(&key(server)).unwrap_or(false)
}

/// The challenge a server answers a request without a login with, or None
/// when it does not ask for one.
pub async fn challenge(http: &reqwest::Client, server_url: &str) -> Result<Option<String>, String> {
    let probe = json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": {
        "io.modelcontextprotocol/protocolVersion": super::wire::MODERN,
        "io.modelcontextprotocol/clientInfo": {"name": "thor", "version": env!("CARGO_PKG_VERSION")},
        "io.modelcontextprotocol/clientCapabilities": {},
    }}});
    let resp = http
        .post(server_url)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", super::wire::MODERN)
        .header("mcp-method", "server/discover")
        .body(probe.to_string())
        .send()
        .await
        .map_err(|e| format!("{server_url}: {e}"))?;
    if resp.status().as_u16() != 401 {
        return Ok(None);
    }
    let c: Vec<&str> = resp.headers().get_all("www-authenticate").iter().filter_map(|v| v.to_str().ok()).collect();
    Ok(Some(c.join(", ")))
}

/// A listener on a loopback port for the browser to come back to.
pub struct Loopback {
    listener: tokio::net::TcpListener,
    pub redirect_uri: String,
}

impl Loopback {
    pub async fn bind() -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let redirect_uri = format!("http://127.0.0.1:{}/callback", listener.local_addr()?.port());
        Ok(Self { listener, redirect_uri })
    }

    /// Wait for the browser: returns the request target it came back with
    /// (`/callback?code=…&state=…`) and tells the user the tab can go.
    pub async fn wait(self) -> Result<String, String> {
        loop {
            let (mut stream, _) = self.listener.accept().await.map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]);
            let target = head.lines().next().and_then(|l| l.split(' ').nth(1)).unwrap_or_default().to_owned();
            let ours = target.starts_with("/callback");
            let body = if ours { "thor has the login. You can close this tab." } else { "Not found." };
            let status = if ours { "200 OK" } else { "404 Not Found" };
            let _ = stream
                .write_all(format!("HTTP/1.1 {status}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                .await;
            let _ = stream.shutdown().await;
            if ours {
                return Ok(target);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_reads_queries() {
        assert_eq!(enc("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(dec("a%20b+c%2F%C3%A9%zz"), "a b c/é%zz");
        assert_eq!(
            query("http://127.0.0.1:1/callback?code=ab%2Fc&state=xyz#frag"),
            [("code".to_owned(), "ab/c".to_owned()), ("state".to_owned(), "xyz".to_owned())]
        );
        assert_eq!(query("code=1&flag"), [("code".to_owned(), "1".to_owned()), ("flag".to_owned(), String::new())]);
    }

    #[test]
    fn reads_the_challenge_and_makes_pkce() {
        let c = r#"Bearer realm="mcp", resource_metadata="https://x.test/.well-known/oauth-protected-resource/mcp", scope="read write""#;
        assert_eq!(challenge_param(c, "resource_metadata").as_deref(), Some("https://x.test/.well-known/oauth-protected-resource/mcp"));
        assert_eq!(challenge_param(c, "scope").as_deref(), Some("read write"));
        assert_eq!(challenge_param("Bearer error=invalid_token, x=1", "error").as_deref(), Some("invalid_token"));
        assert_eq!(challenge_param(c, "nope"), None);
        // RFC 7636, appendix B.
        assert_eq!(pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_ne!(random(32).unwrap(), random(32).unwrap());
        assert_eq!(key("github"), "mcp:github");
    }

    #[tokio::test]
    async fn the_loopback_listener_returns_the_callback() {
        let l = Loopback::bind().await.unwrap();
        let uri = l.redirect_uri.clone();
        assert!(uri.starts_with("http://127.0.0.1:") && uri.ends_with("/callback"));
        let wait = tokio::spawn(l.wait());
        let http = reqwest::Client::new();
        // Something else on the port is turned away and does not end the wait.
        assert_eq!(http.get(uri.replace("/callback", "/favicon.ico")).send().await.unwrap().status(), 404);
        let page = http.get(format!("{uri}?code=abc&state=s1")).send().await.unwrap().text().await.unwrap();
        assert!(page.contains("close this tab"));
        let target = wait.await.unwrap().unwrap();
        assert_eq!(query(&target), [("code".to_owned(), "abc".to_owned()), ("state".to_owned(), "s1".to_owned())]);
    }
}
