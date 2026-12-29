//! The account's own Token Manager, as the daemon knows it: Olo's (`olo-pool-host`, which
//! Armada puts on a host as Olo Rex Client does, or Token Manager on an Olo
//! desktop), asked over its control socket (a line of JSON in, a line out: the pool's
//! `host::Ask`). The daemon keeps nothing of the pool's: no account, no sign-in, no
//! figure. What it says of the pool is what the pool said when asked, and what is
//! changed through it is changed in the pool.
//!
//! Only the account's own daemon asks the account's pool ([`PoolAt`]): a daemon with a
//! state folder elsewhere (a test's, a lint's, a live run's) asks none, unless one is named
//! for it, so nothing it is asked or starts reaches the account's pool or changes it.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use olo_armada_proto::{ACCOUNT_POOL_REVISION, AccountHold, AccountReason, CliKind, PoolAccountInfo, PoolStatus, TokenPool};
use serde_json::{Value, json};

#[path = "managed.rs"]
#[cfg_attr(not(test), expect(dead_code, reason = "The managed launch path has no selector yet."))]
pub(crate) mod managed;

/// How long the pool has to answer the daemon.
const WITHIN: Duration = Duration::from_secs(20);
/// The most of an answer that is read (a status carries each account's recent requests).
const MOST: u64 = 32 << 20;

/// The variable that names a Token Manager's socket for a daemon (a test's pool; a daemon of
/// its own state that is to use the account's).
pub const POOL_SOCK_ENV: &str = "OLO_ARMADA_POOL_SOCK";

/// What a daemon with no pool answers for one.
const NOWHERE: &str = "No Token Manager for this daemon: it isn’t the account’s own (its state folder is set by OLO_ARMADA_STATE_DIR); OLO_ARMADA_POOL_SOCK names one.";

/// Where a daemon asks Token Manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolAt {
    /// The account's own, in Olo's state folder of the account (this path): a host's
    /// (`pool-host.sock`), else a desktop's app's (`pool.sock`).
    Account(PathBuf),
    /// The one listening at this socket ([`POOL_SOCK_ENV`]).
    Named(PathBuf),
    /// None: nothing is asked of any socket.
    Nowhere,
}

pub(crate) const PROGRAMS: [CliKind; 3] = [CliKind::Claude, CliKind::Codex, CliKind::Antigravity];

pub(crate) type SocketStamp = (u64, u64, i64, i64);

pub(crate) fn socket_stamp(path: &Path) -> Option<SocketStamp> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let meta = std::fs::metadata(path).ok()?;
    meta.file_type().is_socket().then(|| (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
}

/// Linux returns WouldBlock when a Unix listener's queue is full.
/// A blocking connect can wait forever before the reply timeout starts.
pub(crate) fn connect_to(path: impl AsRef<Path>) -> std::io::Result<UnixStream> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.connect(&socket2::SockAddr::unix(path)?)?;
    socket.set_nonblocking(false)?;
    Ok(socket.into())
}

impl PoolAt {
    /// A named test socket has its own markers beside it. No isolated
    /// daemon ever looks in the account's configuration folder.
    pub(crate) fn folder(&self, home: &Path) -> Option<PathBuf> {
        match self {
            Self::Nowhere => None,
            Self::Named(socket) => socket.parent().map(Path::to_owned),
            Self::Account(_) => {
                let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"));
                Some(base.join("olo"))
            }
        }
    }

    /// Only the pool reads the sealed record. With neither marker, a
    /// missing pool host has no bearing on whether the agent can start.
    pub(crate) fn required(&self, home: &Path) -> Result<bool, AccountReason> {
        #[derive(serde::Deserialize)]
        struct Marker {
            #[serde(default)]
            accounts_required: bool,
        }
        let Some(folder) = self.folder(home) else { return Ok(false) };
        let exists = |name| match std::fs::symlink_metadata(folder.join(name)) {
            Ok(m) if m.is_file() => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            _ => Err(AccountReason::Unreadable),
        };
        if exists("pool.accounts")? {
            return Ok(true);
        }
        if !exists("pool-clients.json")? {
            return Ok(false);
        }
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(folder.join("pool-clients.json"))
            .map_err(|_| AccountReason::Unreadable)?;
        serde_json::from_reader::<_, Marker>(BufReader::new(file)).map(|m| m.accounts_required).map_err(|_| AccountReason::Unreadable)
    }

    pub(crate) fn host(&self) -> Option<PathBuf> {
        match self {
            Self::Account(state) => Some(state.join("pool-host.sock")),
            Self::Named(path) => Some(path.clone()),
            Self::Nowhere => None,
        }
    }

    pub(crate) fn account_holds(&self, home: &Path, changed: &std::collections::HashSet<CliKind>) -> Vec<AccountHold> {
        let Some(host) = self.host() else { return vec![] };
        let all = |reason| vec![AccountHold { programs: PROGRAMS.to_vec(), reason, repair: None }];
        match self.required(home) {
            Ok(false) => return vec![],
            Err(reason) => return all(reason),
            Ok(true) => {}
        }
        // The vault can fail to open while the host still answers with
        // the affected programs and the repair for their ownership record.
        let Ok(view) = Self::Named(host).reply(&json!({"do":"view"})) else { return all(AccountReason::Unreachable) };
        if view["version"] != 3 || view["account_pool_revision"] != ACCOUNT_POOL_REVISION {
            return all(AccountReason::Incompatible);
        }
        let Some(status) = view.get("account_pool") else {
            return if view["error"].is_string() { all(AccountReason::Unreadable) } else { vec![] };
        };
        if status["revision"] != ACCOUNT_POOL_REVISION {
            return all(AccountReason::Incompatible);
        }
        let Some(held) = status["held"].as_object() else { return all(AccountReason::Unknown) };
        if held.keys().any(|name| !PROGRAMS.iter().any(|cli| cli.as_str() == name)) {
            return all(AccountReason::Unknown);
        }
        let mut holds: Vec<AccountHold> = Vec::new();
        for cli in PROGRAMS {
            let Some(value) = held.get(cli.as_str()) else { continue };
            let mut reason = serde_json::from_value(value.clone()).unwrap_or(AccountReason::Unknown);
            // Report the local repair only while this program is managed.
            // A change in progress or a broken record takes precedence.
            if reason == AccountReason::Managed && changed.contains(&cli) {
                reason = match cli {
                    CliKind::Codex => AccountReason::CodexStatus,
                    CliKind::Claude => AccountReason::ClaudeStatus,
                    CliKind::Antigravity => AccountReason::AgyStatus,
                    _ => AccountReason::Unknown,
                };
            }
            if let Some(h) = holds.iter_mut().find(|h| h.reason == reason) {
                h.programs.push(cli);
            } else {
                holds.push(AccountHold { programs: vec![cli], reason, repair: None });
            }
        }
        holds
    }
}

impl PoolAt {
    /// Where the daemon of home `home` and state folder `state_dir` asks: the pool
    /// [`POOL_SOCK_ENV`] names; else the account's own, where `state_dir` is the account's
    /// default (`~/.local/state/olo-armada`, compared as real paths: a link to it, a
    /// trailing slash or the home spelled out is it); else none.
    pub fn for_daemon(home: &Path, state_dir: &Path) -> PoolAt {
        if let Some(named) = std::env::var_os(POOL_SOCK_ENV).filter(|v| !v.is_empty()) {
            return PoolAt::Named(PathBuf::from(named));
        }
        if !crate::account_own_daemon(home, state_dir) {
            return PoolAt::Nowhere;
        }
        let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".local/state"));
        PoolAt::Account(state.join("olo"))
    }

    /// Whether this daemon has a pool to ask; why not, in words, where it has none.
    pub fn here(&self) -> Result<(), String> {
        match self {
            PoolAt::Nowhere => Err(NOWHERE.to_owned()),
            PoolAt::Account(_) | PoolAt::Named(_) => Ok(()),
        }
    }

    /// One thing asked of the pool, and its answer; or why there is none (no pool for this
    /// daemon, none running, or its own refusal, in its words).
    pub fn ask(&self, asking: &Value) -> Result<Value, String> {
        Self::checked_reply(self.reply(asking)?)
    }

    pub(crate) fn ask_on(stream: UnixStream, asking: &Value) -> std::io::Result<Value> {
        Self::checked_reply(Self::reply_on(stream, asking)?).map_err(std::io::Error::other)
    }

    fn checked_reply(answer: Value) -> Result<Value, String> {
        match answer["error"].as_str() {
            Some(why) => Err(why.to_owned()),
            None => Ok(answer),
        }
    }

    fn connect(&self) -> Result<UnixStream, String> {
        match self {
            PoolAt::Nowhere => Err(NOWHERE.to_owned()),
            PoolAt::Account(olo) => connect_to(olo.join("pool-host.sock"))
                .or_else(|e| if e.kind() == std::io::ErrorKind::WouldBlock { Err(e) } else { connect_to(olo.join("pool.sock")) })
                .map_err(|_| "No Token Manager answered. Check Token Manager or the host service.".to_owned()),
            PoolAt::Named(sock) => connect_to(sock).map_err(|e| format!("No Token Manager answers at {} ({POOL_SOCK_ENV}): {e}", sock.display())),
        }
    }

    fn reply(&self, asking: &Value) -> Result<Value, String> {
        Self::reply_on(self.connect()?, asking).map_err(|err| err.to_string())
    }

    fn reply_on(mut stream: UnixStream, asking: &Value) -> std::io::Result<Value> {
        let _ = stream.set_read_timeout(Some(WITHIN));
        let _ = stream.set_write_timeout(Some(WITHIN));
        stream.write_all(format!("{asking}\n").as_bytes()).map_err(|e| std::io::Error::new(e.kind(), format!("Token Manager couldn’t be asked: {e}")))?;
        let mut line = String::new();
        BufReader::new(std::io::Read::take(&stream, MOST)).read_line(&mut line).map_err(|e| std::io::Error::new(e.kind(), format!("Token Manager didn’t answer: {e}")))?;
        serde_json::from_str(line.trim()).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "Token Manager answered something else than an answer."))
    }

    /// How the pool stands: its accounts with what each has left and used, as it says them
    /// now. None where no pool answers.
    pub fn status(&self) -> Option<PoolStatus> {
        let said = self.ask(&json!({ "do": "status" })).ok()?;
        let view = self.ask(&json!({ "do": "view" })).ok();
        let port = view.as_ref().and_then(|v| v["proxy_port"].as_u64()).unwrap_or(0);
        Some(read_status(&said, port, now_secs()))
    }

    /// Read only the switches from one view. Account details, request
    /// history and error text stay out of the daemon's status.
    fn clients(&self, within: Duration) -> Option<ClientView> {
        let deadline = Instant::now() + within;
        let mut stream = self.connect().ok()?;
        stream.set_write_timeout(Some(within)).ok()?;
        stream.write_all(b"{\"do\":\"view\"}\n").ok()?;
        let bytes = crate::endpoints::read_line_by(&mut BufReader::new(stream), MOST as usize, deadline)?;
        let view: ClientView = serde_json::from_slice(&bytes).ok()?;
        view.error.is_none().then_some(view)
    }

    pub(crate) fn switches(&self) -> TokenPool {
        if matches!(self, Self::Nowhere) {
            return TokenPool::Isolated;
        }
        let Some(view) = self.clients(Duration::from_secs(1)) else { return TokenPool::Unavailable };
        TokenPool::Connected {
            hosted: view.hosted,
            proxy_port: view.proxy_port,
            on: !view.off,
            claude: view.enabled("claude"),
            codex: view.enabled("codex"),
        }
    }

    /// Whether the pool and this client's switch are both on.
    pub fn serves(&self, cli: CliKind) -> bool {
        let Some(provider) = provider_of(cli) else { return false };
        self.clients(WITHIN).is_some_and(|view| !view.off && view.enabled(provider))
    }
}

#[derive(serde::Deserialize)]
struct ClientView {
    #[serde(default)]
    hosted: bool,
    #[serde(default)]
    proxy_port: u16,
    off: bool,
    clients: Vec<(String, bool)>,
    error: Option<serde::de::IgnoredAny>,
}

impl ClientView {
    fn enabled(&self, provider: &str) -> bool {
        self.clients.iter().any(|(name, on)| name == provider && *on)
    }
}

/// What the pool calls a harness's client, for the two it serves.
pub fn provider_of(cli: CliKind) -> Option<&'static str> {
    match cli {
        CliKind::Claude => Some("claude"),
        CliKind::Codex => Some("codex"),
        CliKind::Antigravity | CliKind::Pi | CliKind::Command => None,
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The pool's `status` answer, as Armada's clients and `oa pool status` are told it.
fn read_status(said: &Value, proxy_port: u64, now: i64) -> PoolStatus {
    let hour_ago = now - 3600;
    let accounts: Vec<PoolAccountInfo> = said["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            // (What it has left is what its fullest window has left; it resets when that one does.)
            let fullest = a["windows"].as_array().into_iter().flatten().max_by(|x, y| x["used"].as_f64().unwrap_or(0.0).total_cmp(&y["used"].as_f64().unwrap_or(0.0)));
            let blocked = a["blocked_until"].as_i64().filter(|until| *until > now);
            let recent = || a["recent"].as_array().into_iter().flatten().filter(|r| r["at"].as_i64().unwrap_or(0) >= hour_ago);
            let failed: Vec<&Value> = recent().filter(|r| r["outcome"] == "failed").collect();
            let enabled = a["enabled"] == true;
            let status = match (a["signed_out"].is_null(), enabled, blocked) {
                (false, _, _) => "signed out",
                (_, false, _) => "paused",
                (_, _, Some(_)) => "limited",
                _ => "healthy",
            };
            PoolAccountInfo {
                id: a["id"].as_str().unwrap_or_default().to_owned(),
                provider: a["provider"].as_str().unwrap_or_default().to_owned(),
                label: a["name"].as_str().unwrap_or_default().to_owned(),
                email: a["email"].as_str().map(str::to_owned),
                enabled,
                priority: 0,
                status: status.to_owned(),
                quota_remaining_pct: fullest.and_then(|w| w["used"].as_f64()).map(|used| (100.0 - used).clamp(0.0, 100.0) as f32),
                reset_at: blocked.or_else(|| fullest.and_then(|w| w["resets_at"].as_i64())).map(|secs| secs * 1000),
                requests_hour: recent().map(|r| r["usage"]["requests"].as_u64().unwrap_or(1)).sum(),
                tokens_today: a["today"]["input_tokens"].as_u64().unwrap_or(0) + a["today"]["output_tokens"].as_u64().unwrap_or(0),
                errors_hour: failed.len() as u64,
                last_error: failed.last().map(|r| format!("{} answered {}", r["model"].as_str().unwrap_or("a request"), r["status"])),
            }
        })
        .collect();
    PoolStatus {
        running: said["off"] != true,
        listen_addr: if proxy_port > 0 { format!("127.0.0.1:{proxy_port}") } else { String::new() },
        total_requests_hour: accounts.iter().map(|a| a.requests_hour).sum(),
        total_tokens_today: accounts.iter().map(|a| a.tokens_today).sum(),
        accounts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_pool_accept_queue_cannot_block_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pool.sock");
        let listener = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        listener.bind(&socket2::SockAddr::unix(&path).unwrap()).unwrap();
        listener.listen(0).unwrap();
        let _queued = UnixStream::connect(&path).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let caller = std::thread::spawn(move || send.send(PoolAt::Named(path).switches()).unwrap());
        let answer = receive.recv_timeout(Duration::from_secs(2));
        drop(listener);
        caller.join().unwrap();
        assert!(matches!(answer, Ok(TokenPool::Unavailable)), "a full queue held the caller past its reply deadline");
    }

    /// What the pool says of its accounts is what Armada shows of them: what each has
    /// left (its fullest window's), when that comes back, what it did in the last hour,
    /// and how it stands (signed out before paused before limited). Read wrongly, an
    /// account out of quota reads "healthy · 100%".
    #[test]
    fn the_pools_status_is_read_as_it_says_it() {
        let now = 1_796_400_000;
        let said = json!({
            "off": false,
            "accounts": [
                { "id": "a1", "name": "Work", "provider": "claude", "enabled": true, "email": "w@example.com", "signed_out": null, "blocked_until": null,
                  "windows": [{ "used": 12.5, "resets_at": now + 600 }, { "used": 80.0, "resets_at": now + 7200 }],
                  "today": { "requests": 9, "input_tokens": 1000, "output_tokens": 50 },
                  "recent": [
                      { "at": now - 60, "model": "claude-opus-5-5", "outcome": "completed", "status": 200, "usage": { "requests": 1 } },
                      { "at": now - 120, "model": "claude-opus-5-5", "outcome": "failed", "status": 529, "usage": { "requests": 1 } },
                      { "at": now - 7200, "model": "claude-opus-5-5", "outcome": "failed", "status": 500, "usage": { "requests": 1 } },
                  ] },
                { "id": "a2", "name": "Spare", "provider": "codex", "enabled": true, "signed_out": null, "blocked_until": now + 900, "windows": [{ "used": 100.0, "resets_at": now + 5000 }], "today": {}, "recent": [] },
                { "id": "a3", "name": "Old", "provider": "claude", "enabled": false, "signed_out": 1_796_000_000, "windows": [], "today": {}, "recent": [] },
            ],
        });
        let status = read_status(&said, 17892, now);
        assert!(status.running);
        assert_eq!(status.listen_addr, "127.0.0.1:17892");
        let [work, spare, old] = &status.accounts[..] else { panic!("{:?}", status.accounts) };
        assert_eq!((work.status.as_str(), work.quota_remaining_pct, work.reset_at), ("healthy", Some(20.0), Some((now + 7200) * 1000)));
        assert_eq!((work.requests_hour, work.errors_hour, work.tokens_today), (2, 1, 1050));
        assert_eq!(work.last_error.as_deref(), Some("claude-opus-5-5 answered 529"));
        assert_eq!((spare.status.as_str(), spare.quota_remaining_pct, spare.reset_at), ("limited", Some(0.0), Some((now + 900) * 1000)));
        assert_eq!((old.status.as_str(), old.quota_remaining_pct), ("signed out", None));
        assert_eq!((status.total_requests_hour, status.total_tokens_today), (2, 1050));
    }
}
