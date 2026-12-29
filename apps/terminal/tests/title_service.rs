//! The coding agents' tab title service (`olo-terminal --mcp-service`)
//! becomes each new version without a gap: requests sent while it's
//! upgraded again and again are all answered, by the same process.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::{
        fd::AsRawFd as _,
        unix::{fs::FileExt as _, process::CommandExt as _},
    },
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const HANG_GUARD: Duration = Duration::from_secs(60);

/// A ping over a connection of its own, as an agent sends each request;
/// its answer, or what went wrong.
fn ping(port: u16, id: u64) -> Result<(), String> {
    let mut c = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("connect: {e}"))?;
    c.set_read_timeout(Some(HANG_GUARD)).unwrap();
    c.set_write_timeout(Some(HANG_GUARD)).unwrap();
    let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#);
    write!(c, "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).map_err(|e| format!("send: {e}"))?;
    let mut got = String::new();
    c.read_to_string(&mut got).map_err(|e| format!("read: {e}"))?;
    if got.starts_with("HTTP/1.1 200 ") && got.contains(&format!("\"id\":{id}")) { Ok(()) } else { Err(format!("answered {got:?}")) }
}

/// The service this test started, ended with the test however it ends:
/// one left running on a failed check kept the test's output open, and
/// a release's test run waiting on it, for seven hours (2026-12-01).
struct Service(std::process::Child, Arc<AtomicBool>);

impl Drop for Service {
    fn drop(&mut self) {
        self.1.store(true, Ordering::Relaxed);
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn upgrades_without_refusing_anyone() {
    let scratch = test_dir::new("title-service-");
    let dir = scratch.path();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let fd = listener.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_olo-terminal"));
    command
        .arg("--mcp-service")
        .env_clear()
        .env("OLO_TERMINAL_MCP_PORT", port.to_string())
        .env("OLO_TERMINAL_MCP_LISTENER", fd.to_string())
        .env("HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        // (Every folder of the account's: the program moves an old
        // `tabula` folder in each to `olo` as it starts, `olo_xdg::legacy`.)
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .stdin(Stdio::null());
    // Keep the port reserved from the first connection onward.
    // SAFETY: fcntl runs in the child only. The listener stays open through spawn.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut service = Service(command.spawn().unwrap(), stop.clone());
    drop(listener);
    let pid = service.0.id() as i32;
    ping(port, 0).expect("the service never answered");

    // Agents asking all the while, from four threads.
    let answered = Arc::new(AtomicU64::new(0));
    let (notify, replies) = mpsc::sync_channel(1);
    let askers: Vec<_> = (0..4u64)
        .map(|t| {
            let (stop, answered) = (stop.clone(), answered.clone());
            let notify = notify.clone();
            std::thread::spawn(move || {
                let mut failed = Vec::new();
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    match ping(port, t * 1_000_000 + n) {
                        Ok(()) => {
                            answered.fetch_add(1, Ordering::Relaxed);
                            let _ = notify.try_send(());
                        }
                        Err(e) => {
                            failed.push(e);
                            break;
                        }
                    }
                }
                failed
            })
        })
        .collect();
    drop(notify);
    replies.recv_timeout(HANG_GUARD).expect("the agents never received a reply");
    // Each open procfs file refers to that instance's address space. It
    // reaches EOF when exec replaces the program. A subsequent ping then
    // proves the new instance has installed its signal handler.
    for upgrade in 1..=10 {
        let previous = std::fs::File::open(format!("/proc/{pid}/environ")).unwrap();
        assert_eq!(previous.read_at(&mut [0], 0).unwrap(), 1);
        // SAFETY: a signal to our own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGURG) }, 0);
        let deadline = Instant::now() + HANG_GUARD;
        while previous.read_at(&mut [0], 0).unwrap() != 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero() && replies.recv_timeout(left).is_ok(), "upgrade {upgrade} never replaced the service");
        }
        ping(port, upgrade).expect("the new service never answered");
    }
    stop.store(true, Ordering::Relaxed);
    let failed: Vec<String> = askers.into_iter().flat_map(|a| a.join().unwrap()).collect();
    let alive = service.0.try_wait().unwrap().is_none();
    drop(service);
    assert!(failed.is_empty(), "{} of {} requests failed across the upgrades: {:?}", failed.len(), failed.len() as u64 + answered.load(Ordering::Relaxed), &failed[..failed.len().min(5)]);
    assert!(alive, "the service ended");
    eprintln!("{} requests answered across 10 upgrades", answered.load(Ordering::Relaxed));
}
