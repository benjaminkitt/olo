//! Cold local discovery. Once Rex identifies a socket, another process
//! binding a conventional path must not change the result of this launch.
use super::{RexError, find_rex_binary, is_live_unix_socket, local_socket_candidates};
use serde::Deserialize;
use std::{
    io,
    path::PathBuf,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::{sleep, timeout},
};

fn invalid() -> RexError {
    RexError::ServerUnavailable("Rex did not report a valid local server.".into())
}

async fn bounded(pipe: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    const LIMIT: u64 = 256 * 1024;
    let mut data = Vec::new();
    if pipe.take(LIMIT + 1).read_to_end(&mut data).await? as u64 > LIMIT {
        return Err(io::Error::other("Rex returned too much output"));
    }
    Ok(data)
}

async fn run(args: &[&str]) -> Result<Output, RexError> {
    let mut child = tokio::process::Command::new(find_rex_binary())
        .args(args)
        .env_remove("DYLD_INSERT_LIBRARIES")
        .env_remove("__XPC_DYLD_INSERT_LIBRARIES")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| RexError::ServerUnavailable(format!("Could not run Rex: {e}")))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    // The helper may write a diagnostic while its stdout pipe is full.
    // Bound both pipes and the wait, even if a child keeps a pipe open.
    let (status, stdout, stderr) = timeout(Duration::from_secs(12), async { tokio::try_join!(child.wait(), bounded(stdout), bounded(stderr)) })
        .await
        .map_err(|_| RexError::Timeout)?
        .map_err(|e| RexError::ServerUnavailable(e.to_string()))?;
    Ok(Output { status, stdout, stderr })
}

fn socket(raw: &str) -> Result<PathBuf, RexError> {
    let path = raw.strip_prefix("unix://").unwrap_or(raw);
    if !path.starts_with('/') || path.contains('\0') {
        return Err(invalid());
    }
    Ok(PathBuf::from(path))
}

#[derive(Deserialize)]
struct Status {
    endpoint: Option<String>,
    listeners: Option<Vec<serde_json::Value>>,
}

async fn discovered() -> Result<Option<PathBuf>, RexError> {
    let out = run(&["--autostart=false", "server", "status", "--json"]).await?;
    if !out.status.success() {
        return Ok(None);
    }
    let status: Status = serde_json::from_slice(&out.stdout).map_err(|_| invalid())?;
    if let Some(endpoint) = status.endpoint {
        return socket(&endpoint).map(Some);
    }
    // Older status replies only list listeners.
    for listener in status.listeners.iter().flatten() {
        if listener["transport"] == "unix"
            && let Some(raw) = listener["addresses"][0].as_str().or_else(|| listener["endpoint"].as_str())
        {
            return socket(raw).map(Some);
        }
    }
    Ok(None)
}

#[derive(Deserialize)]
struct Start {
    // True means a new server, false means an existing one won the race.
    #[serde(rename = "started")]
    _started: bool,
    endpoint: String,
    pid: u32,
    instance_id: String,
    api_revision: u32,
    api_min_revision: Option<u32>,
    #[serde(rename = "session_count")]
    _sessions: u64,
    log_path: String,
}

fn needs_plain_start(out: &Output) -> bool {
    matches!(out.status.code(), Some(1 | 2))
        && out.stdout.is_empty()
        && String::from_utf8_lossy(&out.stderr).lines().any(|line| {
            let msg = line.trim().trim_start_matches("Error: ").trim_start_matches("rex: ");
            matches!(msg, "unknown flag: --json" | "flag provided but not defined: -json" | "unknown option: --json")
        })
}

pub(super) async fn discover(autostart: bool) -> Result<PathBuf, RexError> {
    if let Some(path) = discovered().await?
        && is_live_unix_socket(&path).await
    {
        return Ok(path);
    }
    if !autostart {
        return Err(RexError::ServerUnavailable("local Rex server is not running (no listening Unix socket found)".into()));
    }

    let out = run(&["server", "start", "--json"]).await?;
    let reported = if out.status.success() {
        let start: Start = serde_json::from_slice(&out.stdout).map_err(|_| invalid())?;
        let min = start.api_min_revision.unwrap_or(1);
        if start.pid == 0 || start.instance_id.trim().is_empty() || min == 0 || min > start.api_revision || !start.log_path.starts_with('/') || start.log_path.contains('\0') {
            return Err(invalid());
        }
        Some(socket(&start.endpoint)?)
    } else if needs_plain_start(&out) && run(&["server", "start"]).await?.status.success() {
        discovered().await?
    } else {
        return Err(RexError::ServerUnavailable("Rex could not start the local server.".into()));
    };

    for _ in 0..30 {
        if let Some(path) = &reported {
            if is_live_unix_socket(path).await {
                return Ok(path.clone());
            }
        } else {
            // Only an older launcher without a reported address reaches here.
            for path in local_socket_candidates() {
                if is_live_unix_socket(&path).await {
                    return Ok(path);
                }
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(RexError::ServerUnavailable("started local Rex server, but its Unix socket did not appear in time".into()))
}
