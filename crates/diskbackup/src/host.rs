//! A Rex host's own backup service (`olo-diskbackup-host`): its wire
//! protocol and paths.
//!
//! Each Rex host backs itself up directly to its cloud destination (Google
//! Drive, etc.) using `olo-diskbackup`'s engine, with zero data routed
//! through the desktop. Olo Rex Client deploys the static musl binary into
//! `~/.local/share/olo/backup/`, runs it as a user service
//! (`olo-backup.service`), watches live status over SSH (`olo-diskbackup-host
//! watch`), and sends commands (`olo-diskbackup-host ctl`) with any
//! credentials piped strictly over stdin (never argv or logs).

use std::{
    io::{BufRead, BufReader, Read},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

use olo_protocol::diskbackup::{Doing, Settings, SnapshotInfo, State, Target};
use serde::{Deserialize, Serialize};

/// Protocol version spoken by `olo-diskbackup-host`. Raised when Olo Rex
/// Client must update the host binary before speaking to it.
pub const VERSION: u32 = 1;

/// Maximum JSON line size accepted from `ctl` / `watch` (4 MiB, enough for
/// large directory and snapshot listings).
pub const MOST_SAID: usize = 4 * 1024 * 1024;

/// Where `olo-diskbackup-host` keeps its settings, credentials (`0o600`), and
/// service state on the host. `OLO_DISKBACKUP_HOST_DIR` isolates tests.
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("OLO_DISKBACKUP_HOST_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    let config = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home_dir().join(".config"));
    config.join("olo").join("diskbackup-host")
}

/// Where `olo-diskbackup-host` keeps its local repository index cache.
pub fn cache_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("OLO_DISKBACKUP_HOST_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d).join("cache");
    }
    let cache = std::env::var_os("XDG_CACHE_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home_dir().join(".cache"));
    cache.join("olo").join("diskbackup-host")
}

/// Unix socket where `olo-diskbackup-host serve` listens (account-only `0o600`).
/// Separate name from the desktop's `olo-diskbackup.sock` so a machine that is
/// both a desktop and a Rex host never collides.
pub fn socket() -> PathBuf {
    if let Some(d) = std::env::var_os("OLO_DISKBACKUP_HOST_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d).join("diskbackup-host.sock");
    }
    let state = std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home_dir().join(".local").join("state"));
    state.join("olo").join("diskbackup-host.sock")
}

/// The account's home directory on this host.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Expand `~` or `~/...` against `home`.
pub fn expand(p: &str, home: &Path) -> PathBuf {
    match p.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.display())),
        _ => PathBuf::from(p),
    }
}

/// Destination details returned by [`Ask::LookAt`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Where {
    Disk { free: u64, total: u64 },
    Drive(crate::drive::About),
}

/// One entry in a snapshot directory listing ([`Ask::ListDir`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

/// Live restore progress streamed inside [`View`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RestoreProgress {
    pub active: bool,
    pub files: u64,
    pub bytes: u64,
    pub current: String,
    /// Set once a restore ends: `Ok(summary)` or `Err(reason)`.
    pub result: Option<Result<String, String>>,
}

/// Lightweight status returned by [`Ask::Status`] for probes and Rex's
/// bottom-right indicator. Never includes secrets.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeStatus {
    pub version: u32,
    pub pid: u32,
    pub host: String,
    pub home: String,
    pub enabled: bool,
    pub target: Target,
    pub doing: Doing,
    pub last_ok: Option<i64>,
    pub last_error: Option<String>,
    pub last_stopped: bool,
    pub damaged: bool,
    pub progress_pct: Option<u8>,
    pub snapshots: u32,
    pub key_in_passwords: bool,
}

/// Full live state of a host's backup service, pushed over [`Ask::Watch`] and
/// returned by [`Ask::View`]. Never includes secrets.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    pub version: u32,
    pub host: String,
    pub home: String,
    pub settings: Settings,
    pub state: State,
    pub snapshots: Vec<SnapshotInfo>,
    pub snapshots_read: bool,
    pub restore: Option<RestoreProgress>,
}

/// One request sent over the Unix socket (`olo-diskbackup-host ctl` reads one
/// JSON line from stdin and prints one JSON reply line to stdout).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Ask {
    /// Compact health/status summary for probes and Rex's indicator.
    Status,
    /// Complete current [`View`].
    View,
    /// Stream [`View`] as a JSON line immediately and on every change.
    Watch,
    /// Update non-target backup settings (schedule, paths, excludes, keep,
    /// speed, priority, enabled, key_in_passwords).
    SetSettings {
        settings: Settings,
    },
    /// Configure Google Drive directly on this host. Secrets arrive strictly
    /// on stdin over SSH, saved `0o600` in `data_dir()/credentials.json`.
    SetGoogleDrive {
        account: String,
        folder: String,
        client: crate::oauth::Client,
        refresh_token: String,
        key_hex: String,
        #[serde(default)]
        key_in_passwords: bool,
    },
    /// Configure a local folder target on this host (used by hermetic tests).
    SetFolder {
        path: String,
        key_hex: String,
        #[serde(default)]
        key_in_passwords: bool,
    },
    /// Stop any active backup, forget stored cloud refresh token, and clear
    /// target to `Target::None` (remote backups stay untouched).
    Disconnect,
    BackUpNow,
    Stop,
    Tidy,
    Validate {
        snapshots: Vec<String>,
        #[serde(default)]
        full: bool,
    },
    Delete {
        snapshots: Vec<String>,
        #[serde(default)]
        unfinished: bool,
    },
    EraseAll,
    /// Check destination reachability and free space directly from this host.
    LookAt,
    /// Return the repository key hex so the desktop can store it in Olo Passwords.
    ExportKey,
    /// List entries of `path` inside `snapshot` (id hex), walking up to the
    /// nearest existing ancestor if `path` isn't present in that snapshot.
    ListDir {
        snapshot: String,
        path: String,
    },
    /// Return which of `paths` currently exist on this host's filesystem.
    CheckExists {
        paths: Vec<String>,
        #[serde(default)]
        check_parent: bool,
    },
    /// Restore `(from_in_snapshot, to_on_host)` pairs directly on this host.
    Restore {
        snapshot: String,
        pairs: Vec<(String, String)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<crate::restore::FolderId>,
    },
    /// Keep Both. The service chooses a free name for every pair.
    /// A distinct command makes older hosts reject this request. A
    /// field on Restore would be ignored and allow replacement.
    RestoreBeside {
        snapshot: String,
        pairs: Vec<(String, String)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<crate::restore::FolderId>,
    },
    /// Replace only the destinations the person saw in the question.
    /// Every other name must still be available after the copy.
    RestoreChecked {
        snapshot: String,
        pairs: Vec<(String, String)>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<crate::restore::FolderId>,
        replace: Vec<String>,
        /// Only Restore Here may recreate missing parent folders.
        #[serde(default)]
        restore_here: bool,
    },
    /// Cancel an active restore.
    StopRestore,
    /// Gracefully stop any active backup (saving unfinished progress & resume
    /// state) and exit so the newly linked binary takes over seamlessly.
    Upgrade,
    /// Cleanly stop the service process.
    StopService,
}

/// Read one bounded newline-terminated JSON reply from `stream`.
pub fn read_said(stream: &UnixStream, timeout: Duration) -> Result<String, String> {
    let _ = stream.set_read_timeout(Some(timeout));
    let mut line = Vec::new();
    let mut reader = BufReader::new(stream).take(MOST_SAID as u64 + 1);
    reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
    if line.len() > MOST_SAID {
        return Err("the backup service answered more than an answer is".into());
    }
    if !line.ends_with(b"\n") {
        return Err("the backup service closed the connection before finishing its reply".into());
    }
    String::from_utf8(line).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_handles_tilde_against_given_home() {
        let home = Path::new("/home/dev");
        assert_eq!(expand("~", home), PathBuf::from("/home/dev"));
        assert_eq!(expand("~/src/olo", home), PathBuf::from("/home/dev/src/olo"));
        assert_eq!(expand("/var/www", home), PathBuf::from("/var/www"));
        assert_eq!(expand("~other/foo", home), PathBuf::from("~other/foo"));
    }

    #[test]
    fn ask_wire_roundtrip_preserves_variants() {
        let ask = Ask::Validate { snapshots: vec!["abcd".into()], full: true };
        let json = serde_json::to_string(&ask).unwrap();
        assert!(json.contains(r#""do":"validate""#), "{json}");
        let back: Ask = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Ask::Validate { snapshots, full: true } if snapshots == ["abcd"]));
    }
}
