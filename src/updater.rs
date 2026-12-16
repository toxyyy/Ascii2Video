//! Update check against the GitHub releases of this app, download of the new installer
//! and a silent install that reopens the app afterwards.
//!
//! Uses the `curl.exe` that ships with Windows 10 and 11, so no HTTP library is needed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

const LATEST: &str = "https://api.github.com/repos/toxyyy/Ascii2Video/releases/latest";

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub size: u64,
}

/// The version this build is, or `A2V_PRETEND_VERSION` (for testing the updater).
pub fn current_version() -> String {
    std::env::var("A2V_PRETEND_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").into())
}

fn curl() -> Command {
    let exe = std::env::var_os("SystemRoot")
        .map(|r| Path::new(&r).join("System32").join("curl.exe"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("curl"));
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c.args(["--silent", "--show-error", "--location", "--fail"]);
    c
}

/// Parses "v1.2.3" / "1.2.3" into comparable numbers.
fn parse_version(s: &str) -> Vec<u64> {
    s.trim()
        .trim_start_matches(['v', 'V'])
        .split(['.', '-', '+'])
        .map_while(|p| p.parse().ok())
        .collect()
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    parse_version(candidate) > parse_version(current)
}

/// Picks the setup file out of a GitHub "latest release" JSON answer.
fn release_from_json(json: &serde_json::Value) -> Option<Release> {
    let version = json["tag_name"]
        .as_str()?
        .trim_start_matches(['v', 'V'])
        .to_string();
    let asset = json["assets"].as_array()?.iter().find(|a| {
        a["name"]
            .as_str()
            .is_some_and(|n| n.to_lowercase().contains("setup") && n.ends_with(".exe"))
    })?;
    Some(Release {
        version,
        url: asset["browser_download_url"].as_str()?.to_string(),
        size: asset["size"].as_u64().unwrap_or(0),
    })
}

/// The newest release if it is newer than this build.
pub fn check() -> Result<Option<Release>> {
    let out = curl()
        .args([
            "--max-time",
            "15",
            "-H",
            "Accept: application/vnd.github+json",
            LATEST,
        ])
        .stdin(Stdio::null())
        .output()
        .context("could not run curl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    Ok(release_from_json(&json).filter(|r| is_newer(&r.version, &current_version())))
}

/// Downloads the installer into the temp folder; `done` counts bytes as they arrive.
pub fn download(rel: &Release, done: &Arc<AtomicU64>) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("Ascii2Video-update");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("Ascii2Video-Setup-{}.exe", rel.version));
    let _ = std::fs::remove_file(&path);
    let mut child = curl()
        .args(["--max-time", "900", "-o"])
        .arg(&path)
        .arg(&rel.url)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run curl")?;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if let Ok(m) = std::fs::metadata(&path) {
            done.store(m.len(), Ordering::Relaxed);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            use std::io::Read;
            let _ = e.read_to_string(&mut err);
        }
        bail!("download failed: {}", err.trim());
    }
    let len = std::fs::metadata(&path)?.len();
    done.store(len, Ordering::Relaxed);
    if rel.size > 0 && len != rel.size {
        bail!("download was incomplete ({len} of {} bytes)", rel.size);
    }
    Ok(path)
}

/// Starts the installer silently. It closes this app, installs over it and opens the new
/// version (the `/update=1` switch tells the installer to do that last step).
pub fn install(installer: &Path) -> Result<()> {
    Command::new(installer)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/SP-",
            "/CLOSEAPPLICATIONS",
            "/update=1",
        ])
        .spawn()
        .context("could not start the installer")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("v0.3.0", "0.2.1"));
        assert!(is_newer("0.2.10", "0.2.9"));
        assert!(!is_newer("v0.2.1", "0.2.1"));
        assert!(!is_newer("0.2.0", "0.2.1"));
    }

    #[test]
    fn finds_the_setup_asset() {
        let json = serde_json::json!({
            "tag_name": "v0.3.0",
            "assets": [
                {"name": "notes.txt", "browser_download_url": "x", "size": 1},
                {"name": "Ascii2Video-Setup-0.3.0.exe", "browser_download_url": "https://e/s.exe", "size": 42}
            ]
        });
        let r = release_from_json(&json).unwrap();
        assert_eq!(
            (r.version.as_str(), r.url.as_str(), r.size),
            ("0.3.0", "https://e/s.exe", 42)
        );
    }
}
