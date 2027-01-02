//! Processes as the kernel has them in `/proc`: a process's parent, the processes below one,
//! and which of a daemon's children a process is under. A run's init is its child subreaper
//! ([`crate::init`]), so whatever a process of the run leaves when it ends comes back to the
//! init: every process of a run is below it while it lives, and that is how a stop finds all
//! of a run, and the daemon who is asking on a socket.

/// The parent of process `pid`, as `/proc/PID/stat` has it (None: it is gone).
pub fn parent_of(pid: i32) -> Option<i32> {
    stat_of(pid).map(|(parent, _)| parent)
}

/// A Linux process name can contain spaces, parentheses and invalid UTF-8.
/// Only the fields after the last `)` in `/proc/PID/stat` are always text.
pub(crate) fn stat_fields(stat: &[u8]) -> Option<(&[u8], std::str::SplitAsciiWhitespace<'_>)> {
    let open = stat.iter().position(|&b| b == b'(')?;
    let close = stat.iter().rposition(|&b| b == b')')?;
    let name = stat.get(open + 1..close)?;
    let after = std::str::from_utf8(&stat[close + 1..]).ok()?;
    Some((name, after.split_ascii_whitespace()))
}

/// Process `pid`'s parent, and whether it has ended (a zombie, not yet waited for).
fn stat_of(pid: i32) -> Option<(i32, bool)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let (_, mut fields) = stat_fields(&stat)?;
    let ended = fields.next()? == "Z";
    Some((fields.next()?.parse().ok()?, ended))
}

/// What `/proc` tells anybody of a process, one whose memory and files it hides included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    pub parent: i32,
    /// When it started, in clock ticks since the computer did.
    pub started: u64,
    /// Ended, every thread of it, and not yet waited for by its parent.
    pub ended: bool,
}

/// Process `pid` as [`Seen`] (None: it is gone).
pub fn seen(pid: i32) -> Option<Seen> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let (_, mut fields) = stat_fields(&stat)?;
    let state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    // (Fields 20 and 22 of proc(5). A process whose first thread has ended shows as a zombie
    // while another one runs on.)
    let threads: u32 = fields.nth(15)?.parse().ok()?;
    let started = fields.nth(1)?.parse().ok()?;
    Some(Seen { parent, started, ended: matches!(state, "Z" | "X") && threads < 2 })
}

/// Where a process is, as [`below`] found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Below {
    /// Below `top`, by this process of its children's.
    At(i32),
    /// Not below `top`: its parents reach the first process without meeting it.
    Outside,
    /// Gone, or not to be followed: it ended, or a process on the way kept ending as it was
    /// read. Nobody's.
    Gone,
}

/// Where process `pid` is ([`Below`]): which of `top`'s children (a daemon's runs' inits, its
/// jobs') it is below, read from `/proc`. How the daemon knows whose a process asking is.
pub fn below(pid: i32, top: i32) -> Below {
    below_with(pid, top, &mut parent_of)
}

/// [`below`], each process's parent read by `parent` (None: it is gone). A process on the
/// way that ends as it is read leaves the ones below it to the subreaper above it (a run's
/// init): read again from `pid`, a few times, they are found there. Never taken for one
/// outside `top`, which a person's is.
pub fn below_with(pid: i32, top: i32, parent: &mut dyn FnMut(i32) -> Option<i32>) -> Below {
    for _ in 0..5 {
        let mut at = pid;
        // (A chain is never this long: a bound all the same.)
        let mut steps = 0;
        let found = loop {
            steps += 1;
            if steps > 4096 {
                break Some(Below::Gone);
            }
            match parent(at) {
                None if at == pid => break Some(Below::Gone),
                None => break None,
                Some(up) if up == top => break Some(Below::At(at)),
                Some(up) if up <= 1 => break Some(Below::Outside),
                Some(up) => at = up,
            }
        };
        if let Some(found) = found {
            return found;
        }
    }
    Below::Gone
}

/// Every process below `root` (not `root` itself), read once, each with whether its first
/// thread has ended (its `stat` says `Z`). That is a zombie waiting to be waited for, which
/// has no children (its own went to the subreaper above it as it ended), or a process whose
/// main thread ended (`pthread_exit`) while its others run on, which can: each is followed.
pub fn descendants(root: i32) -> Vec<(i32, bool)> {
    let mut children: std::collections::HashMap<i32, Vec<(i32, bool)>> = std::collections::HashMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        if let Some((parent, first_ended)) = stat_of(pid) {
            children.entry(parent).or_default().push((pid, first_ended));
        }
    }
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::from([root]);
    let mut next = vec![root];
    while let Some(pid) = next.pop() {
        for &(child, first_ended) in children.get(&pid).map(Vec::as_slice).unwrap_or_default() {
            // (A pid seen twice is a loop in what was read as it changed: never followed.)
            if seen.insert(child) {
                found.push((child, first_ended));
                next.push(child);
            }
        }
    }
    found
}

/// `sig` sent to every process below `root`, those whose first thread has ended too (to a
/// true zombie it does nothing); how many of the others there were, which are surely still
/// there.
pub fn signal_descendants(root: i32, sig: libc::c_int) -> usize {
    let below = descendants(root);
    for &(pid, _) in &below {
        // SAFETY: a signal to a process of the account's.
        unsafe { libc::kill(pid, sig) };
    }
    below.iter().filter(|(_, first_ended)| !first_ended).count()
}

/// Every process below `root` killed, again and again till none is left running (or a second
/// has gone): what one of them forks as it is killed comes back to `root`, a subreaper, and
/// is found the next time round. `root` itself is left: the caller's to end, last.
pub fn kill_descendants(root: i32) {
    let by = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while signal_descendants(root, libc::SIGKILL) > 0 && std::time::Instant::now() < by {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Whether process `pid` is a run's or a job's init: the daemon's program, run as
/// `agent-init` ([`crate::init`]).
pub fn is_agent_init(pid: i32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| line.split(|&b| b == 0).nth(1).is_some_and(|word| word == b"agent-init"))
}

/// The program's name of process `pid` (`comm`), for words about it.
pub fn name_of(pid: i32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|n| n.trim().to_owned()).unwrap_or_else(|_| "a process".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process whose parent ends as its chain is read is found where it went (the run's
    /// init, the subreaper), never taken for one outside the daemon (a person's); one that
    /// is itself gone is nobody's.
    #[test]
    fn a_chain_that_changes_as_it_is_read_is_read_again() {
        // (Daemon 100; a run's init 200; a shell 300, which ends as it is read; 400, its child.)
        let mut reads = 0;
        let mut parent = |pid: i32| {
            reads += 1;
            match pid {
                400 if reads == 1 => Some(300),
                400 => Some(200),
                300 => None,
                200 => Some(100),
                100 => Some(1),
                _ => None,
            }
        };
        assert_eq!(below_with(400, 100, &mut parent), Below::At(200));
        let mut person = |pid: i32| match pid {
            500 => Some(77),
            77 => Some(1),
            _ => None,
        };
        assert_eq!(below_with(500, 100, &mut person), Below::Outside);
        assert_eq!(below_with(600, 100, &mut |_| None), Below::Gone);
        // (One that keeps ending as it is read, on every reading: nobody's, never a person's.)
        let mut endless = |pid: i32| match pid {
            700 => Some(300),
            _ => None,
        };
        assert_eq!(below_with(700, 100, &mut endless), Below::Gone);
    }

    /// A terminal's foreground reader still belongs to its agent and
    /// counts towards its resources when the kernel name isn't UTF-8.
    #[test]
    fn the_parent_of_a_process_whose_name_is_no_utf8_is_read() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join(std::ffi::OsStr::from_bytes(b"reads-)\xff\xfe"));
        std::os::unix::fs::symlink("/bin/cat", &named).unwrap();
        let manager = crate::PtyManager::new();
        let cfg = crate::PtySpawnConfig {
            // Numbering lines forces cat to read the input. It can otherwise use splice.
            argv: vec!["/bin/sh".into(), "-c".into(), "exec 3<&0; ./reads-* -n <&3 & echo $! > reader; wait".into()],
            cwd: dir.path().to_owned(),
            cols: 80,
            rows: 24,
            env: Default::default(),
            env_strip: vec![],
            allow_token_pool: false,
            init: None,
            supervise: None,
            run: 0,
            personal: false,
            inherit: crate::Inherit::Nothing,
            job: None,
            gate: None,
        };
        let session = manager.spawn("site".into(), "lead".into(), &cfg, None).unwrap();
        let ready = || {
            let pid: u32 = std::fs::read_to_string(dir.path().join("reader")).ok()?.trim().parse().ok()?;
            let name = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
            let call = std::fs::read_to_string(format!("/proc/{pid}/syscall")).ok()?;
            let number: libc::c_long = call.split_ascii_whitespace().next()?.parse().ok()?;
            (name == b"reads-)\xff\xfe\n" && matches!(number, libc::SYS_read | libc::SYS_readv)).then_some(pid)
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Some(pid) = ready() {
                break pid;
            }
            if Instant::now() >= deadline {
                session.terminate(Duration::from_millis(300));
                panic!("the named helper never started reading its terminal");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let parent = parent_of(pid as i32);
        let owner = manager.find_owner_for_pid(pid);
        let (alive, _, _) = crate::ProcTable::read_light().tree_resources(pid, None);
        let waiting = session.waits_at_its_terminal();
        session.terminate(Duration::from_millis(300));
        assert_eq!(parent, Some(session.pid as i32));
        assert_eq!((owner, alive, waiting), (Some(("site".into(), "lead".into())), true, true));
    }
}
