//! Behavior test for `olo-pool-host keep` (`POOL-CGROUP`, 1a0567ah):
//! the keeper must forward signals and wait ONLY for Token Manager processes,
//! never killing or blocking on unrelated reparented children (such as
//! Codex's app-server daemon).

use std::{
    io::{BufRead as _, BufReader},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only probes process existence.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()).map(|st| st != "Z")).unwrap_or(false)
}

fn blocks_sigterm(pid: i32) -> bool {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    let Some(hex) = status.lines().find_map(|l| l.strip_prefix("SigBlk:")).map(str::trim) else {
        return false;
    };
    u64::from_str_radix(hex, 16).is_ok_and(|mask| (mask & (1u64 << (libc::SIGTERM - 1))) != 0)
}

#[test]
fn keep_ignores_and_spares_non_pool_children() {
    let bin = env!("CARGO_BIN_EXE_olo-pool-host");
    // Spawn a shell that starts:
    // 1. a non-pool bystander (`/bin/sleep 30`),
    // 2. a real pool child (`olo-pool-host ctl`, blocked reading stdin),
    // waits until `pool` has actually exec'd `olo-pool-host` (so `keep` never
    // observes it while it is still `/bin/sh` under heavy load), and then
    // execs `olo-pool-host keep` so both are direct children of `keep`.
    let script = r#"
        exec 3<&0
        /bin/sleep 30 <&- >&- 2>&- 3<&- &
        bystander=$!
        "$1" ctl <&3 >&- 2>&- &
        pool=$!
        i=0
        while [ $i -lt 200 ]; do
            case "$(readlink "/proc/$pool/exe" 2>/dev/null)" in
                *olo-pool-host*) break ;;
            esac
            sleep 0.01
            i=$((i + 1))
        done
        echo "$bystander $pool"
        exec "$1" keep <&- >&- 2>&- 3<&-
    "#;
    let mut keep = Command::new("/bin/sh").args(["-c", script, "sh", bin]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().expect("spawn keep wrapper");
    let _hold_stdin = keep.stdin.take().unwrap();
    let mut line = String::new();
    BufReader::new(keep.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let bystander: i32 = parts.next().expect("bystander pid").parse().unwrap();
    let pool: i32 = parts.next().expect("pool pid").parse().unwrap();
    let keep_pid = keep.id() as i32;

    // Wait until `sh` has exec'd `olo-pool-host keep`, `keep` has blocked
    // SIGTERM for its signalfd (not just finished execve), and both children are up.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let exe_ok = std::fs::read_link(format!("/proc/{keep_pid}/exe")).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().starts_with("olo-pool-host"))).unwrap_or(false);
        let pool_exe_ok = std::fs::read_link(format!("/proc/{pool}/exe")).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().starts_with("olo-pool-host"))).unwrap_or(false);
        if exe_ok && blocks_sigterm(keep_pid) && pool_exe_ok && alive(bystander) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(blocks_sigterm(keep_pid), "keep should have blocked SIGTERM for signalfd before test signals it");
    assert!(alive(bystander), "bystander should be alive before SIGTERM");
    assert!(alive(pool), "pool child should be alive before SIGTERM");

    // Send SIGTERM to `keep`: it must signal `pool` and exit once `pool`
    // exits, leaving `bystander` completely unharmed and still running.
    // SAFETY: sending SIGTERM to our own child process.
    assert_eq!(unsafe { libc::kill(keep_pid, libc::SIGTERM) }, 0);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut exited = None;
    while Instant::now() < deadline {
        if let Some(st) = keep.try_wait().unwrap() {
            exited = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let bystander_survived = alive(bystander);
    let pool_dead = !alive(pool);

    // Always clean up the bystander before asserting.
    // SAFETY: cleaning up our test child.
    unsafe {
        libc::kill(bystander, libc::SIGKILL);
        libc::kill(pool, libc::SIGKILL);
    }
    if exited.is_none() {
        let _ = keep.kill();
    }
    let _ = keep.wait();

    assert!(exited.is_some(), "keep must exit once its pool child exits even while a non-pool child is still alive");
    assert!(pool_dead, "keep must forward SIGTERM to its pool child");
    assert!(bystander_survived, "keep must NEVER signal a non-pool child");
}
