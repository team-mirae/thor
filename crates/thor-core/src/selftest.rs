//! Startup self-test: send each endpoint a request with a fake key and check
//! that it is refused. An endpoint that answers a request with no valid
//! credentials is a warning: anyone who can reach thord can spend through it.

use crate::config::{Config, Endpoint};
use serde::Serialize;
use std::time::{Duration, Instant};

pub const FAKE_KEY: &str = "thor-selftest-invalid-key";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct Probe {
    pub endpoint: String,
    pub status: Status,
    pub detail: String,
    pub ms: u64,
}

/// Map an HTTP status from the fake-key request to a verdict.
pub fn classify(code: u16) -> (Status, String) {
    match code {
        401 | 403 => (Status::Ok, format!("{code} to the fake key, as expected")),
        200..=299 => (Status::Warn, format!("{code} to a request with no valid credentials")),
        _ => (Status::Warn, format!("{code} to the fake key; expected 401 or 403")),
    }
}

pub async fn probe(http: &reqwest::Client, ep: &Endpoint) -> Probe {
    let started = Instant::now();
    let url = crate::provider::request_url(ep);
    let body = serde_json::json!({
        "model": ep.model(),
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "ping"}],
    });
    let req = crate::provider::authorize(http.post(&url), ep.protocol, FAKE_KEY)
        .timeout(Duration::from_secs(10))
        .json(&body);
    let (status, detail) = match req.send().await {
        Ok(r) => classify(r.status().as_u16()),
        Err(e) if e.is_timeout() => (Status::Error, "no answer within 10 s".into()),
        Err(e) => (Status::Error, format!("could not connect: {}", root_cause(&e))),
    };
    Probe { endpoint: ep.name.clone(), status, detail, ms: started.elapsed().as_millis() as u64 }
}

fn root_cause(e: &dyn std::error::Error) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}

/// Probe every endpoint concurrently, in config order.
pub async fn run(http: &reqwest::Client, cfg: &Config) -> Vec<Probe> {
    futures::future::join_all(cfg.endpoints.iter().map(|ep| probe(http, ep))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies() {
        assert_eq!(classify(401).0, Status::Ok);
        assert_eq!(classify(403).0, Status::Ok);
        assert_eq!(classify(200), (Status::Warn, "200 to a request with no valid credentials".into()));
        assert_eq!(classify(404).0, Status::Warn);
    }

    #[tokio::test]
    async fn unreachable_is_error() {
        let ep = Endpoint {
            name: "dead".into(),
            base_url: "http://127.0.0.1:9".into(),
            protocol: crate::config::Protocol::Openai,
            model: None,
            api_key_env: None,
            context_window: None,
        };
        let p = probe(&reqwest::Client::new(), &ep).await;
        assert_eq!(p.status, Status::Error, "{p:?}");
    }
}
