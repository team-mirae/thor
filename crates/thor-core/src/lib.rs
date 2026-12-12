//! Shared types for `thor` (CLI and ACP) and `thord` (daemon).

pub mod agent;
pub mod auth;
pub mod b64;
pub mod compact;
pub mod config;
pub mod events;
pub mod hooks;
pub mod instructions;
pub mod lease;
pub mod provider;
pub mod sandbox;
pub mod selftest;
pub mod setup;
pub mod sse;
pub mod store;
pub mod term;
pub mod tool;
#[cfg(test)]
pub(crate) mod testutil;
pub mod update;

pub use reqwest;
/// The sources of tools, under the names they had before the `tool` module.
pub use tool::{agent as subagent, mcp, policy as permissions, skill as skills};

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
/// Seconds since the Unix epoch, now.
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse the RFC 3339 UTC times thor writes (`2026-12-12T05:04:00Z`, a
/// fraction of a second is ignored) into seconds since the epoch.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|v| v.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time = time.split('.').next()?;
    let mut t = time.splitn(3, ':').map(|v| v.parse::<i64>().ok());
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    Some(days_from_civil(y, m as u32, day as u32) * 86_400 + hh * 3600 + mm * 60 + ss)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An RFC 3339 time as `HH:MM` in this machine's local time zone, for
/// messages such as "claimed at 15:12". Unparsable input is returned as is.
pub fn local_hm(rfc: &str) -> String {
    let Some(secs) = parse_rfc3339(rfc) else {
        return rfc.to_owned();
    };
    let t = secs as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`, which outlives the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        let rem = secs.rem_euclid(86_400);
        return format!("{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60);
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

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
    fn parses_rfc3339_back() {
        for secs in [0, 951_782_400, 1_796_871_840, 4_102_444_799] {
            assert_eq!(parse_rfc3339(&rfc3339(secs)), Some(secs));
        }
        assert_eq!(
            parse_rfc3339("2026-12-10T03:04:00.123Z"),
            Some(1_796_871_840)
        );
        assert_eq!(parse_rfc3339("2026-12-10 03:04:00"), None);
        assert_eq!(parse_rfc3339("nonsense"), None);
        assert_eq!(local_hm("nonsense"), "nonsense");
        assert_eq!(local_hm(&now_rfc3339()).len(), 5);
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate("abc", 5), "abc");
        let t = truncate("한국어", 4);
        assert!(t.starts_with("한\n"), "{t}");
    }
}
