//! Self-update from GitHub Releases.
//!
//! Every release (see `.github/workflows/release.yml`) publishes `LyricsOverlay.exe` and
//! `LyricsOverlay.exe.sha256`. `check` asks GitHub for the latest release and reports it if
//! it's newer than this build; `install` downloads it, verifies the checksum and swaps it in
//! for the running exe. Windows won't let a running exe be overwritten or deleted, but it
//! can be renamed, so the running one moves aside to `<exe>.old` (removed by
//! `cleanup_old_exe` on the next start) and the new one takes its place. The UI then
//! restarts into it - see `LyricsAppUI::on_exit`.

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing::{debug, info, warn};

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/ATantalizedLion/LyricsOverlay/releases/latest";
const EXE_ASSET: &str = "LyricsOverlay.exe";
const CHECKSUM_ASSET: &str = "LyricsOverlay.exe.sha256";

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Error, Debug)]
pub enum UpdateError {
    #[error("couldn't reach GitHub: {0}")]
    Http(#[from] reqwest::Error),
    #[error("release {0} has no {1} attached")]
    MissingAsset(String, &'static str),
    #[error("checksum file is malformed")]
    MalformedChecksum,
    #[error("downloaded file doesn't match its checksum, not installing it")]
    ChecksumMismatch,
    #[error("couldn't replace the exe ({0}) - download it manually from the releases page")]
    Io(#[from] io::Error),
}

/// A release newer than the running build.
#[derive(Debug, Clone)]
pub struct Release {
    /// Version without the leading `v`, e.g. `0.4.0`
    pub version: String,
    /// The release's GitHub page, for its notes
    pub page_url: String,
    exe_url: String,
    checksum_url: String,
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

pub(crate) fn client() -> reqwest::Client {
    reqwest::Client::builder()
        // GitHub's API rejects requests without a User-Agent
        .user_agent(concat!("LyricsOverlay/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
}

/// Returns the latest release if it's newer than this build, `None` if up to date.
pub async fn check() -> Result<Option<Release>, UpdateError> {
    let release: GithubRelease = client()
        .get(LATEST_RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let version = release.tag_name.trim_start_matches('v').to_owned();
    // `/releases/latest` already excludes these, but don't rely on it
    if release.draft || release.prerelease || !is_newer(&version, CURRENT_VERSION) {
        debug!(
            "Latest release is {}, running {CURRENT_VERSION}",
            release.tag_name
        );
        return Ok(None);
    }

    let asset_url = |name: &'static str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.browser_download_url.clone())
            .ok_or_else(|| UpdateError::MissingAsset(release.tag_name.clone(), name))
    };
    let found = Release {
        exe_url: asset_url(EXE_ASSET)?,
        checksum_url: asset_url(CHECKSUM_ASSET)?,
        version,
        page_url: release.html_url.clone(),
    };
    info!("Update available: {CURRENT_VERSION} -> {}", found.version);
    Ok(Some(found))
}

/// Downloads `release`, verifies it against its published SHA-256 and puts it in place of
/// the running exe. Takes effect on the next start.
pub async fn install(release: &Release) -> Result<(), UpdateError> {
    let client = client();
    let checksum = client
        .get(&release.checksum_url)
        .timeout(Duration::from_secs(20))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let expected = parse_checksum(&checksum).ok_or(UpdateError::MalformedChecksum)?;

    info!("Downloading {}", release.exe_url);
    let exe = client
        .get(&release.exe_url)
        .timeout(Duration::from_mins(5))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    if !hex(&Sha256::digest(&exe)).eq_ignore_ascii_case(&expected) {
        return Err(UpdateError::ChecksumMismatch);
    }

    let current = std::env::current_exe()?;
    tokio::task::spawn_blocking(move || replace_exe(&current, &exe))
        .await
        .map_err(io::Error::other)??;
    info!("Installed {}, restart to use it", release.version);
    Ok(())
}

/// Swaps `new_contents` in for the exe at `current`, rolling back if any step fails.
fn replace_exe(current: &Path, new_contents: &[u8]) -> io::Result<()> {
    let staged = sibling(current, "new");
    let old = sibling(current, "old");

    std::fs::write(&staged, new_contents)?;
    // Left over from an update whose cleanup didn't get to it yet
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(current, &old) {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&staged, current) {
        let _ = std::fs::rename(&old, current);
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    Ok(())
}

/// Removes the exe an update moved aside. The previous instance may still be shutting down
/// when this one starts, holding the file open, so retries for a little while.
pub async fn cleanup_old_exe() {
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    let old = sibling(&current, "old");
    for _ in 0..10 {
        match std::fs::remove_file(&old) {
            Ok(()) => {
                info!("Removed {} left over from an update", old.display());
                return;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
    warn!("Couldn't remove {}", old.display());
}

/// Starts the exe at the current path, which after `install` is the new version.
pub fn relaunch() {
    match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).spawn()) {
        Ok(_) => info!("Restarting into the updated version"),
        Err(e) => warn!("Failed to restart after update: {e}"),
    }
}

/// `LyricsOverlay.exe` -> `LyricsOverlay.exe.<suffix>`
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// The hash out of a `sha256sum`-style `<hash>  <file>` line.
pub(crate) fn parse_checksum(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?;
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then(|| hash.to_owned())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Compares dotted versions numerically (`0.10.0` > `0.9.1`, `0.3` == `0.3.0`). Anything
/// after a `-` (pre-release suffix) is ignored.
fn is_newer(candidate: &str, current: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        let mut parts: Vec<u64> = v
            .split('-')
            .next()
            .unwrap_or_default()
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect();
        while parts.last() == Some(&0) {
            parts.pop();
        }
        parts
    }
    parts(candidate) > parts(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer("0.4.0", "0.3.0"));
        assert!(is_newer("0.10.0", "0.9.1"));
        assert!(is_newer("1.0", "0.99.99"));
        assert!(is_newer("0.3.1", "0.3"));
        assert!(!is_newer("0.3", "0.3.0"));
        assert!(!is_newer("0.3.0", "0.3.0"));
        assert!(!is_newer("0.2.9", "0.3.0"));
    }

    #[test]
    fn checksum_parsing() {
        let hash = "a".repeat(64);
        assert_eq!(
            parse_checksum(&format!("{hash}  LyricsOverlay.exe\r\n")),
            Some(hash)
        );
        assert_eq!(parse_checksum("not a hash  LyricsOverlay.exe"), None);
        assert_eq!(parse_checksum(""), None);
    }

    #[test]
    fn replaces_exe_and_keeps_old() {
        let dir = std::env::temp_dir().join(format!("lo_update_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("LyricsOverlay.exe");
        std::fs::write(&exe, b"old").unwrap();

        replace_exe(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(sibling(&exe, "old")).unwrap(), b"old");
        assert!(!sibling(&exe, "new").exists());

        // A leftover .old from an earlier update doesn't get in the way
        replace_exe(&exe, b"newer").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"newer");
        assert_eq!(std::fs::read(sibling(&exe, "old")).unwrap(), b"new");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
