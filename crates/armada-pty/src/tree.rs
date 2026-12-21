//! Processes as the kernel has them in `/proc`: a process's parent, the processes below one,
//! and which of a daemon's children a process is under. A run's init is its child subreaper
//! ([`crate::init`]), so whatever a process of the run leaves when it ends comes back to the
//! init: every process of a run is below it while it lives, and that is how a stop finds all
//! of a run, and the daemon who is asking on a socket.

/// The parent of process `pid`, as `/proc/PID/stat` has it (None: it is gone).
pub fn parent_of(pid: i32) -> Option<i32> {
    stat_of(pid).map(|(parent, _)| parent)
}

/// Process `pid`'s parent, and whether it has ended (a zombie, not yet waited for).
fn stat_of(pid: i32) -> Option<(i32, bool)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    // (After the program's name, which is in parentheses and may hold any bytes, a `)` too,
    // and ones that are no UTF-8: only what follows its last `)` is read as text.)
    let after = stat.get(stat.iter().rposition(|&b| b == b')')? + 1..)?;
    let mut fields = std::str::from_utf8(after).ok()?.split_ascii_whitespace();
    let ended = fields.next()? == "Z";
    Some((fields.next()?.parse().ok()?, ended))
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

    /// A program's name is whatever bytes its file's name has, cut at 15: a process named
    /// in bytes that are no UTF-8 has its parent all the same.
    #[test]
    fn the_parent_of_a_process_whose_name_is_no_utf8_is_read() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join(std::ffi::OsStr::from_bytes(b"reads-\xff\xfe"));
        std::os::unix::fs::symlink("/bin/cat", &named).unwrap();
        // (It waits for its input's end, so it is there to be read.)
        let mut child = olo_armada_proto::fds::command(&named).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let name = std::fs::read(format!("/proc/{pid}/comm")).unwrap();
        let parent = parent_of(pid);
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(name, b"reads-\xff\xfe\n", "the stand-in isn't named in those bytes");
        assert_eq!(parent, i32::try_from(std::process::id()).ok());
    }
}
