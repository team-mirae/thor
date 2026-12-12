//! Self-update from the GitHub releases of `team-mirae/thor`.
//!
//! A release carries one archive per platform, `thor-<tag>-<target>.tar.gz`,
//! holding the `thor` and `thord` binaries, and a `SHA256SUMS` file. Updating
//! downloads the archive for this platform, checks it against `SHA256SUMS`,
//! and replaces the installed binaries next to the running one. The running
//! process keeps its old copy (Unix rename semantics), so the new version
//! applies on the next start. The replaced binaries are kept as
//! `<name>.previous` for rolling back by hand.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const REPO: &str = "team-mirae/thor";
const API: &str = "https://api.github.com";
/// Binaries an archive may carry; each is installed only if already present.
pub const BINARIES: &[&str] = &["thor", "thord"];

/// Rust target triple of this build, as used in archive names.
pub fn target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}

/// The version this binary was built as, as a release tag.
pub fn current_tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("no prebuilt release for this platform ({0}-{1}); build from source with cargo install")]
    Platform(&'static str, &'static str),
    #[error("could not reach GitHub: {0}")]
    Net(String),
    #[error("{REPO} has no published release yet")]
    NoReleases,
    #[error("no release in {REPO} matches `{0}` (a tag such as v0.2.0, or a commit sha of at least 7 characters)")]
    NoMatch(String),
    #[error("release {tag} has no archive for {target}")]
    NoAsset { tag: String, target: String },
    #[error("checksum mismatch for {0}: the download is corrupt or was tampered with; nothing was installed")]
    Checksum(String),
    #[error("release {0} has no SHA256SUMS entry for its archive; refusing to install an unverified binary")]
    Unverified(String),
    #[error("the archive has no thor or thord binary")]
    EmptyArchive,
    #[error("{}: {err}", path.display())]
    Io { path: PathBuf, err: std::io::Error },
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub target_commitish: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Tag {
    name: String,
    commit: TagCommit,
}

#[derive(Deserialize)]
struct TagCommit {
    sha: String,
}

/// Whether `r` looks like a commit sha (7 to 40 hex digits).
pub fn is_sha(r: &str) -> bool {
    (7..=40).contains(&r.len()) && r.chars().all(|c| c.is_ascii_hexdigit())
}

async fn get_json<T: serde::de::DeserializeOwned>(http: &reqwest::Client, url: &str) -> Result<Option<T>, UpdateError> {
    let resp = http
        .get(url)
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .send()
        .await
        .map_err(|e| UpdateError::Net(e.to_string()))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(UpdateError::Net(format!("{url} returned {}", resp.status())));
    }
    resp.json().await.map(Some).map_err(|e| UpdateError::Net(e.to_string()))
}

/// Find the release for `want`: the latest when None, else a tag name, or a
/// commit sha (prefix) that a release tag points to.
pub async fn find(http: &reqwest::Client, want: Option<&str>) -> Result<Release, UpdateError> {
    let Some(r) = want.map(str::trim).filter(|r| !r.is_empty()) else {
        return get_json(http, &format!("{API}/repos/{REPO}/releases/latest")).await?.ok_or(UpdateError::NoReleases);
    };
    let tagged = |t: &str| format!("{API}/repos/{REPO}/releases/tags/{t}");
    if let Some(rel) = get_json::<Release>(http, &tagged(r)).await? {
        return Ok(rel);
    }
    if !r.starts_with('v')
        && let Some(rel) = get_json::<Release>(http, &tagged(&format!("v{r}"))).await?
    {
        return Ok(rel);
    }
    if is_sha(r) {
        let r = r.to_ascii_lowercase();
        let tags: Vec<Tag> = get_json(http, &format!("{API}/repos/{REPO}/tags?per_page=100")).await?.unwrap_or_default();
        if let Some(t) = tags.iter().find(|t| t.commit.sha.starts_with(&r))
            && let Some(rel) = get_json::<Release>(http, &tagged(&t.name)).await?
        {
            return Ok(rel);
        }
        let all: Vec<Release> = get_json(http, &format!("{API}/repos/{REPO}/releases?per_page=100")).await?.unwrap_or_default();
        if let Some(rel) = all.into_iter().find(|rel| rel.target_commitish.to_ascii_lowercase().starts_with(&r)) {
            return Ok(rel);
        }
    }
    Err(UpdateError::NoMatch(r.to_owned()))
}

/// The archive for this platform in a release.
pub fn pick_asset<'a>(rel: &'a Release, target: &str) -> Option<&'a Asset> {
    rel.assets.iter().find(|a| a.name.contains(target) && a.name.ends_with(".tar.gz"))
}

/// The expected sha256 of `file` from a `SHA256SUMS` text.
pub fn expected_sum(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (sum, name) = (it.next()?, it.next()?);
        (name.trim_start_matches('*') == file).then(|| sum.to_ascii_lowercase())
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

async fn download(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, UpdateError> {
    let resp = http.get(url).send().await.map_err(|e| UpdateError::Net(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(UpdateError::Net(format!("{url} returned {}", resp.status())));
    }
    resp.bytes().await.map(|b| b.to_vec()).map_err(|e| UpdateError::Net(e.to_string()))
}

/// Binaries (name, bytes) in a `.tar.gz`, whatever folder they are in.
pub fn unpack(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>, UpdateError> {
    let io = |err| UpdateError::Io { path: "archive".into(), err };
    let mut out = Vec::new();
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in ar.entries().map_err(io)? {
        let mut entry = entry.map_err(io)?;
        let name = entry.path().map_err(io)?.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
        if BINARIES.contains(&name.as_str()) && entry.header().entry_type().is_file() {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut bytes).map_err(io)?;
            out.push((name, bytes));
        }
    }
    if out.is_empty() {
        return Err(UpdateError::EmptyArchive);
    }
    Ok(out)
}

/// Write `bytes` as `dir/name`, keeping the old file as `name.previous`.
/// The swap is a rename, so a running copy keeps working.
pub fn install(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf, UpdateError> {
    let dest = dir.join(name);
    let tmp = dir.join(format!(".{name}.new"));
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |err| UpdateError::Io { path, err }
    };
    std::fs::write(&tmp, bytes).map_err(io(&tmp))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(io(&tmp))?;
    }
    if dest.exists() {
        let prev = dir.join(format!("{name}.previous"));
        std::fs::copy(&dest, &prev).map_err(io(&prev))?;
    }
    std::fs::rename(&tmp, &dest).map_err(io(&dest))?;
    Ok(dest)
}

/// What an update did.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub tag: String,
    /// Binaries replaced, with their paths.
    pub installed: Vec<PathBuf>,
    /// True when `tag` is the version already running and nothing was done.
    pub up_to_date: bool,
}

/// Check what `want` resolves to without installing.
pub async fn check(http: &reqwest::Client, want: Option<&str>) -> Result<Release, UpdateError> {
    find(http, want).await
}

/// Download and install the release for `want` next to the running binary.
/// With `want` None and the latest already running, does nothing.
pub async fn update(http: &reqwest::Client, want: Option<&str>) -> Result<Outcome, UpdateError> {
    let target = target().ok_or(UpdateError::Platform(std::env::consts::OS, std::env::consts::ARCH))?;
    let rel = find(http, want).await?;
    if want.is_none() && rel.tag_name == current_tag() {
        return Ok(Outcome { tag: rel.tag_name, installed: vec![], up_to_date: true });
    }
    let asset = pick_asset(&rel, target).ok_or_else(|| UpdateError::NoAsset { tag: rel.tag_name.clone(), target: target.into() })?;
    let sums_url = rel.assets.iter().find(|a| a.name == "SHA256SUMS").map(|a| a.browser_download_url.clone());
    let archive = download(http, &asset.browser_download_url).await?;
    let sums = match sums_url {
        Some(u) => String::from_utf8_lossy(&download(http, &u).await?).into_owned(),
        None => String::new(),
    };
    let want_sum = expected_sum(&sums, &asset.name).ok_or_else(|| UpdateError::Unverified(rel.tag_name.clone()))?;
    if sha256_hex(&archive) != want_sum {
        return Err(UpdateError::Checksum(asset.name.clone()));
    }
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).map_err(|err| UpdateError::Io { path: "current executable".into(), err })?;
    let dir = exe.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut installed = Vec::new();
    for (name, bytes) in unpack(&archive)? {
        // Install only what is already installed here, plus the running binary.
        if dir.join(&name).exists() || exe.file_name().and_then(|n| n.to_str()) == Some(&name) {
            installed.push(install(&dir, &name, &bytes)?);
        }
    }
    Ok(Outcome { tag: rel.tag_name, installed, up_to_date: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "thor-update-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, path, *data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn recognises_shas() {
        assert!(is_sha("564e944"));
        assert!(is_sha("564e944aBc"));
        assert!(!is_sha("v0.2.0"));
        assert!(!is_sha("abc"));
    }

    #[test]
    fn picks_the_platform_archive_and_its_sum() {
        let rel = Release {
            tag_name: "v0.2.0".into(),
            target_commitish: "main".into(),
            assets: ["thor-v0.2.0-aarch64-apple-darwin.tar.gz", "thor-v0.2.0-x86_64-unknown-linux-gnu.tar.gz", "SHA256SUMS"]
                .iter()
                .map(|n| Asset { name: n.to_string(), browser_download_url: format!("https://x/{n}") })
                .collect(),
        };
        assert_eq!(pick_asset(&rel, "x86_64-unknown-linux-gnu").unwrap().name, "thor-v0.2.0-x86_64-unknown-linux-gnu.tar.gz");
        assert!(pick_asset(&rel, "riscv64").is_none());
        let sums = "aa11  thor-v0.2.0-aarch64-apple-darwin.tar.gz\nBB22 *thor-v0.2.0-x86_64-unknown-linux-gnu.tar.gz\n";
        assert_eq!(expected_sum(sums, "thor-v0.2.0-x86_64-unknown-linux-gnu.tar.gz").as_deref(), Some("bb22"));
        assert_eq!(expected_sum(sums, "nope"), None);
    }

    #[test]
    fn unpacks_binaries_from_any_folder() {
        let a = archive(&[("thor-v1/thor", b"T"), ("thor-v1/thord", b"D"), ("thor-v1/README.md", b"r")]);
        let mut got = unpack(&a).unwrap();
        got.sort();
        assert_eq!(got, vec![("thor".into(), b"T".to_vec()), ("thord".into(), b"D".to_vec())]);
        assert!(matches!(unpack(&archive(&[("x/README", b"r")])), Err(UpdateError::EmptyArchive)));
    }

    #[test]
    fn install_replaces_and_keeps_previous() {
        let d = tmpdir();
        std::fs::write(d.join("thor"), b"old").unwrap();
        install(&d, "thor", b"new").unwrap();
        assert_eq!(std::fs::read(d.join("thor")).unwrap(), b"new");
        assert_eq!(std::fs::read(d.join("thor.previous")).unwrap(), b"old");
        assert!(!d.join(".thor.new").exists());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn sha256_matches_known_value() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
