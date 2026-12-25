//! Runs the syllable alignment tool (`tools/align`) from the app, so the sync lab and
//! "align recorded songs" work from a release download without cloning the repo.
//!
//! The tool is Python with a few GB of machine-learning packages and models,
//! far too big to ship in the exe. The exe carries only the tool's own files (a few hundred
//! KB, embedded at build time) and writes them to `%APPDATA%\LyricsOverlay\align-tool`.
//! The tool is run with [uv](https://docs.astral.sh/uv/), which installs Python and the
//! packages pinned in `uv.lock` on first use. uv is taken from PATH when it's installed,
//! otherwise downloaded from its GitHub releases (checksum verified) into the tool folder.
//!
//! The tool runs in its own console window, so its progress (the first start downloads a
//! lot) and log stay visible, and closing that window stops it.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr, TcpStream},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing::{info, warn};

use crate::{paths, updater};

/// The tool's files, embedded at build time. Tests and dev tooling stay in the repo.
const TOOL_FILES: &[(&str, &[u8])] = &[
    ("align.py", include_bytes!("../tools/align/align.py")),
    ("ctc.py", include_bytes!("../tools/align/ctc.py")),
    ("fakes.py", include_bytes!("../tools/align/fakes.py")),
    ("lab.html", include_bytes!("../tools/align/lab.html")),
    ("lab.py", include_bytes!("../tools/align/lab.py")),
    ("pipeline.py", include_bytes!("../tools/align/pipeline.py")),
    ("testset.py", include_bytes!("../tools/align/testset.py")),
    ("text.py", include_bytes!("../tools/align/text.py")),
    (
        "pyproject.toml",
        include_bytes!("../tools/align/pyproject.toml"),
    ),
    ("uv.lock", include_bytes!("../tools/align/uv.lock")),
    ("README.md", include_bytes!("../tools/align/README.md")),
];

const UV_ZIP: &str = "uv-x86_64-pc-windows-msvc.zip";
const UV_RELEASES: &str = "https://github.com/astral-sh/uv/releases/latest/download";

/// Where `lab.py` serves its page (its `--port` default)
const LAB_PORT: u16 = 8765;

const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Start the sync lab and open it in the browser
    OpenLab,
    /// `align.py --pending`: align the songs the overlay recorded that aren't aligned yet
    AlignRecorded,
}

#[derive(Error, Debug)]
pub enum SyncLabError {
    #[error("couldn't download uv: {0}")]
    Http(#[from] reqwest::Error),
    #[error("uv's download doesn't match its checksum")]
    ChecksumMismatch,
    #[error("uv's checksum file is malformed")]
    MalformedChecksum,
    #[error("couldn't unpack uv: {0}")]
    Unpack(String),
    #[error("{0}")]
    Io(#[from] io::Error),
}

pub fn tool_dir() -> PathBuf {
    paths::data_dir().join("align-tool")
}

/// Gets the tool and uv in place and starts `action` in a console window. `progress` is
/// told about the slow steps. Returns once the tool is started, not when it's done.
pub async fn run(action: Action, progress: impl Fn(&str)) -> Result<(), SyncLabError> {
    if action == Action::OpenLab && lab_running() {
        info!("Sync lab already running, opening it");
        open_lab_page()?;
        return Ok(());
    }

    let dir = tool_dir();
    tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || install_tool_files(&dir)
    })
    .await
    .map_err(io::Error::other)??;

    let uv = if let Some(uv) = find_uv(&dir) {
        uv
    } else {
        progress("Downloading uv…");
        install_uv(&dir.join("uv")).await?
    };
    info!("Starting {action:?} with {}", uv.display());
    launch(&uv, &dir, action)?;
    Ok(())
}

/// Writes the embedded tool files to `dir`, leaving files that are already up to date
/// (and everything else in there, like uv's `.venv`) alone.
fn install_tool_files(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, contents) in TOOL_FILES {
        let path = dir.join(name);
        if std::fs::read(&path).is_ok_and(|existing| existing == *contents) {
            continue;
        }
        std::fs::write(&path, contents)?;
    }
    Ok(())
}

/// uv from an earlier download, or the one on PATH.
fn find_uv(dir: &Path) -> Option<PathBuf> {
    let downloaded = dir.join("uv").join("uv.exe");
    if downloaded.is_file() {
        return Some(downloaded);
    }
    let on_path = Command::new("uv")
        .arg("--version")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|out| out.status.success());
    on_path.then(|| PathBuf::from("uv"))
}

/// Downloads uv's Windows build into `into`, verified against its published SHA-256, and
/// returns the path of `uv.exe`.
async fn install_uv(into: &Path) -> Result<PathBuf, SyncLabError> {
    let client = updater::client();
    let checksum = client
        .get(format!("{UV_RELEASES}/{UV_ZIP}.sha256"))
        .timeout(Duration::from_secs(20))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let expected = updater::parse_checksum(&checksum).ok_or(SyncLabError::MalformedChecksum)?;

    info!("Downloading {UV_ZIP}");
    let zip = client
        .get(format!("{UV_RELEASES}/{UV_ZIP}"))
        .timeout(Duration::from_mins(5))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    if !updater::hex(&Sha256::digest(&zip)).eq_ignore_ascii_case(&expected) {
        return Err(SyncLabError::ChecksumMismatch);
    }

    let into = into.to_owned();
    tokio::task::spawn_blocking(move || unpack_zip(&zip, &into))
        .await
        .map_err(io::Error::other)?
}

/// Unpacks with the `tar` that ships with Windows 10 and later (bsdtar, which reads zip).
/// Its full path is used because Git for Windows puts a GNU tar on PATH that can't.
fn unpack_zip(zip: &[u8], into: &Path) -> Result<PathBuf, SyncLabError> {
    std::fs::create_dir_all(into)?;
    let archive = into.join(UV_ZIP);
    std::fs::write(&archive, zip)?;
    let tar = std::env::var_os("SystemRoot")
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
        .join(r"System32\tar.exe");
    let output = Command::new(tar)
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(into)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let _ = std::fs::remove_file(&archive);
    let output = output.map_err(|e| SyncLabError::Unpack(e.to_string()))?;
    if !output.status.success() {
        return Err(SyncLabError::Unpack(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    find_exe(into, "uv.exe").ok_or_else(|| SyncLabError::Unpack("no uv.exe in the download".into()))
}

/// `name` in `dir`, or one folder down (in case a release nests its files).
fn find_exe(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(name))
        .find(|path| path.is_file())
}

/// Starts the tool in a new console window, through cmd so the window stays open to read
/// when the tool stops with an error (or, after aligning, to read its summary).
fn launch(uv: &Path, dir: &Path, action: Action) -> io::Result<()> {
    Command::new("cmd.exe")
        .raw_arg(cmd_line(uv, action))
        .current_dir(dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()?;
    Ok(())
}

/// The arguments for `cmd.exe`. `/s /c "…"` makes cmd strip only the outer quotes, so the
/// quoted uv path inside survives.
fn cmd_line(uv: &Path, action: Action) -> String {
    let (title, args, after) = match action {
        Action::OpenLab => ("LyricsOverlay sync lab", "run lab.py", "|| pause"),
        Action::AlignRecorded => (
            "LyricsOverlay syllable timing",
            "run align.py --pending",
            "& pause",
        ),
    };
    format!(
        "/s /c \"title {title} & \"{}\" {args} {after}\"",
        uv.display()
    )
}

/// Something is already serving on the lab's port, e.g. from an earlier click.
fn lab_running() -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, LAB_PORT));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn open_lab_page() -> io::Result<()> {
    webbrowser::open(&format!("http://127.0.0.1:{LAB_PORT}/")).inspect_err(|e| {
        warn!("Couldn't open the sync lab page: {e}");
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embedded(name: &str) -> &'static [u8] {
        TOOL_FILES.iter().find(|(n, _)| *n == name).unwrap().1
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lo_sync_lab_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn embeds_what_the_lab_and_align_import() {
        let names: Vec<&str> = TOOL_FILES.iter().map(|(name, _)| *name).collect();
        for needed in [
            "lab.py",
            "lab.html",
            "align.py",
            "pipeline.py",
            "ctc.py",
            "text.py",
            "testset.py",
            "pyproject.toml",
            "uv.lock",
        ] {
            assert!(names.contains(&needed), "{needed} isn't embedded");
        }
        assert!(TOOL_FILES.iter().all(|(_, contents)| !contents.is_empty()));
    }

    #[test]
    fn installs_tool_files_and_keeps_the_rest() {
        let dir = temp_dir("install");
        install_tool_files(&dir).unwrap();
        assert_eq!(
            std::fs::read(dir.join("lab.py")).unwrap(),
            embedded("lab.py")
        );

        // A stale file is replaced, uv's environment is left alone
        std::fs::write(dir.join("lab.py"), b"old").unwrap();
        std::fs::create_dir_all(dir.join(".venv")).unwrap();
        install_tool_files(&dir).unwrap();
        assert_eq!(
            std::fs::read(dir.join("lab.py")).unwrap(),
            embedded("lab.py")
        );
        assert!(dir.join(".venv").is_dir());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_exe_directly_or_one_folder_down() {
        let dir = temp_dir("find");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        assert_eq!(find_exe(&dir, "uv.exe"), None);
        std::fs::write(dir.join("nested").join("uv.exe"), b"").unwrap();
        assert_eq!(
            find_exe(&dir, "uv.exe"),
            Some(dir.join("nested").join("uv.exe"))
        );
        std::fs::write(dir.join("uv.exe"), b"").unwrap();
        assert_eq!(find_exe(&dir, "uv.exe"), Some(dir.join("uv.exe")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cmd_line_quotes_uv_path() {
        let uv = Path::new(r"C:\Users\Some One\AppData\Roaming\LyricsOverlay\align-tool\uv\uv.exe");
        assert_eq!(
            cmd_line(uv, Action::OpenLab),
            r#"/s /c "title LyricsOverlay sync lab & "C:\Users\Some One\AppData\Roaming\LyricsOverlay\align-tool\uv\uv.exe" run lab.py || pause""#
        );
        assert!(
            cmd_line(Path::new("uv"), Action::AlignRecorded)
                .contains(r#""uv" run align.py --pending & pause"#)
        );
    }
}
