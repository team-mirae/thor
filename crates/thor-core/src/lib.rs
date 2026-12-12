//! Shared types for `thor` (CLI and ACP) and `thord` (daemon).

pub mod agent;
pub mod auth;
pub mod compact;
pub mod config;
pub mod events;
pub mod hooks;
pub mod instructions;
pub mod mcp;
pub mod permissions;
pub mod provider;
pub mod sandbox;
pub mod selftest;
pub mod setup;
pub mod skills;
pub mod sse;
pub mod store;
pub mod subagent;
pub mod term;
#[cfg(test)]
pub(crate) mod testutil;
pub mod tools;
pub mod update;

pub use reqwest;

/// HTTP client used for endpoint calls.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("thor/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("TLS backend available")
}

/// The user's home directory from `$HOME`.
pub fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(Into::into)
}

/// The user-level directories thor reads extensions from: `~` (for
/// `~/.claude`) and thor's config directory (`~/.config/thor`). Injectable so
/// tests never touch the real home directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dirs {
    pub home: Option<std::path::PathBuf>,
    pub config: Option<std::path::PathBuf>,
}

impl Dirs {
    /// From `$HOME`; the config directory is `~/.config/thor`.
    pub fn from_env() -> Self {
        let home = home_dir();
        let config = home.as_ref().map(|h| h.join(".config/thor"));
        Self { home, config }
    }

    /// No user-level directories (for tests).
    pub fn none() -> Self {
        Self::default()
    }
}

/// Current time as an RFC 3339 UTC string, e.g. `2026-12-12T05:04:00Z`.
pub fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    rfc3339(secs)
}

/// Format Unix seconds as RFC 3339 UTC.
pub fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Cut `s` to at most `max` bytes on a char boundary, noting how much was dropped.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… truncated {} bytes", &s[..end], s.len() - end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_rfc3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_796_871_840), "2026-12-10T03:04:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate("abc", 5), "abc");
        let t = truncate("한국어", 4);
        assert!(t.starts_with("한\n"), "{t}");
    }
}
