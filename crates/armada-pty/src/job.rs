//! A job's terminal (a command the daemon runs for an agent or a person: ARMADA-HOST-8 B-2).
//! Its program sees a terminal as a person's would (it colours, draws its progress, may stop
//! to ask), and what it writes is kept in its log by the terminal's reader as it is read
//! ([`JobTerm::output`]), before anyone is shown it.
//!
//! **Its ceiling.** At most [`KEPT_MOST`] of it is written as it comes; past that, the
//! newest [`HELD_MOST`] are held in memory, and written at its end (or before the daemon is
//! updated) after a line that says how much was not kept. The log only grows (a follower
//! reads on), its start and its end are kept, and a viewer saw all of it.
//!
//! **Asking.** When it has written nothing for a while, the daemon looks once whether it is
//! waiting at its terminal ([`waits_at_its_terminal`]), by either of two signs. Its terminal
//! reads a line without showing it (ECHO off, ICANON on, read from the terminal's own modes):
//! a password asked for, whoever asks (sudo, ssh, su, `read -s`), which needs nothing of the
//! program's. Or a process of the terminal's foreground group is in a `read` of that terminal
//! (`/proc/PID/syscall`). Output starts the spell again. What neither sees is never called
//! asking: a program that isn't the account's to look at reading with echo on (sudo is
//! setuid: its `/proc/PID/syscall` isn't readable), one that waits in `epoll` (Node), one of
//! another word size than the daemon's.

use std::collections::VecDeque;
use std::io::Write as _;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use olo_sync::Mutex;
use serde::{Deserialize, Serialize};

use crate::pty::HandoffEntry;

/// The most of a job's output written to its log as it comes.
pub const KEPT_MOST: u64 = 64 << 20;
/// The most of its newest output held past [`KEPT_MOST`], written at its end.
pub const HELD_MOST: usize = 4 << 20;

pub use olo_armada_proto::{job_handle, job_of};

/// A job's terminal, as the build before handed it over: its terminal, and its job.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobHandoff {
    pub job_id: String,
    pub entry: HandoffEntry,
}

/// A job's terminal's own: its kept output, and when it last wrote.
pub struct JobTerm {
    pub job_id: String,
    kept: Mutex<Kept>,
    /// When its program last wrote ([`crate::pty::monotonic_ns`]).
    last_output_ns: AtomicU64,
    /// Looked at since it last wrote: its next output wakes whoever looks ([`Self::wake`]),
    /// for a new spell.
    looked: AtomicBool,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for JobTerm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobTerm").field("job_id", &self.job_id).finish_non_exhaustive()
    }
}

struct Kept {
    file: std::fs::File,
    /// How many bytes the log has.
    written: u64,
    most: u64,
    hold: usize,
    /// Its newest output past `most`, not yet written.
    held: VecDeque<u8>,
    /// How many bytes past `most` were let go of from `held`'s front, not yet said.
    cut: u64,
}

impl JobTerm {
    /// Job `job_id`'s, its output kept in `log` (opened to append, as the job runner opens
    /// it), at most `most` written as it comes and the newest `hold` past it at its end;
    /// `wake` called as it writes again after a look.
    pub fn new(job_id: &str, log: std::fs::File, most: u64, hold: usize, wake: Box<dyn Fn() + Send + Sync>) -> Self {
        let written = log.metadata().map(|m| m.len()).unwrap_or(0);
        Self {
            job_id: job_id.to_owned(),
            kept: Mutex::new(Kept { file: log, written, most, hold, held: VecDeque::new(), cut: 0 }),
            last_output_ns: AtomicU64::new(crate::pty::monotonic_ns()),
            looked: AtomicBool::new(false),
            wake,
        }
    }

    /// `bytes`, as its program wrote them: kept, and its spell begun again.
    pub(crate) fn output(&self, bytes: &[u8]) {
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).keep(bytes);
        self.last_output_ns.store(crate::pty::monotonic_ns(), Ordering::Release);
        if self.looked.swap(false, Ordering::AcqRel) {
            (self.wake)();
        }
    }

    /// What is held written: at its end, and before its terminal goes to the next build.
    pub fn flush(&self) {
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).flush();
    }

    /// When its program last wrote ([`crate::pty::monotonic_ns`]), and whether it has been
    /// looked at since.
    pub fn quiet_since(&self) -> (u64, bool) {
        (self.last_output_ns.load(Ordering::Acquire), self.looked.load(Ordering::Acquire))
    }

    /// Looked at, as it stood when it last wrote at `since`: its next output wakes. False
    /// where it has written since (a new spell to wait for).
    pub fn looked_at(&self, since: u64) -> bool {
        self.looked.store(true, Ordering::Release);
        if self.last_output_ns.load(Ordering::Acquire) != since {
            self.looked.store(false, Ordering::Release);
            return false;
        }
        true
    }
}

impl Kept {
    fn keep(&mut self, bytes: &[u8]) {
        let room = self.most.saturating_sub(self.written) as usize;
        let (now, past) = bytes.split_at(room.min(bytes.len()));
        if !now.is_empty() && self.file.write_all(now).is_ok() {
            self.written += now.len() as u64;
        }
        if past.is_empty() {
            return;
        }
        self.held.extend(past);
        if self.held.len() > self.hold {
            let over = self.held.len() - self.hold;
            self.held.drain(..over);
            self.cut += over as u64;
        }
    }

    fn flush(&mut self) {
        if self.held.is_empty() && self.cut == 0 {
            return;
        }
        let line = format!("\r\n[… {} of its output not kept here: its last {} follow …]\r\n", size(self.cut), size(self.held.len() as u64));
        let (a, b) = self.held.as_slices();
        let mut out = Vec::with_capacity(line.len() + self.held.len());
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        if self.file.write_all(&out).is_ok() {
            self.written += out.len() as u64;
        }
        self.held.clear();
        self.cut = 0;
    }
}

/// `bytes` in words: "512 bytes", "3.2 MB".
fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

/// Open the program's end of this PTY for one query. Keeping it open
/// would hide the hangup when the program closes its last descriptor.
pub(crate) fn open_peer(master: RawFd) -> Option<OwnedFd> {
    // SAFETY: TIOCGPTPEER takes flags and returns a new descriptor on success.
    let fd = unsafe { libc::ioctl(master, libc::TIOCGPTPEER, libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK) };
    // SAFETY: a nonnegative descriptor belongs to us.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The device number of the terminal whose master is `master` (its other end's).
pub fn slave_rdev(master: RawFd) -> Option<u64> {
    let peer = open_peer(master)?;
    // SAFETY: a stat of a descriptor of ours into a struct of ours.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::fstat(peer.as_raw_fd(), &mut st) == 0).then_some(st.st_rdev)
    }
}

/// Whether the terminal whose master is `master` (its other end `slave_rdev`) is waiting
/// for an answer: it reads a line without showing it ([`reads_unshown`]), or a process of its
/// foreground group, `top` or below it, is waiting in a `read` of that terminal (or of
/// `/dev/tty`, which is how sudo and ssh ask), read from `/proc`. Looked at once; false
/// wherever neither can be read ([`self`]).
pub fn waits_at_its_terminal(top: i32, master: RawFd, slave_rdev: u64) -> bool {
    // SAFETY: TIOCGPGRP of a master we hold, into an integer of ours.
    let mut fg: libc::pid_t = 0;
    if unsafe { libc::ioctl(master, libc::TIOCGPGRP, &mut fg) } != 0 || fg <= 0 {
        return false;
    }
    if reads_unshown(master) {
        return true;
    }
    let dev_tty = libc::makedev(5, 0);
    std::iter::once(top).chain(crate::tree::descendants(top).into_iter().filter(|(_, ended)| !ended).map(|(pid, _)| pid)).any(|pid| {
        group_of(pid) == Some(fg) && same_word_size(pid) && reading(pid).is_some_and(|fd| fd_rdev(pid, fd).is_some_and(|rdev| rdev == slave_rdev || rdev == dev_tty))
    })
}

/// Whether the terminal whose master is `master` reads a line without showing it, as a
/// password is asked for: ECHO off, ICANON on. Its own modes (a pseudo-terminal's master
/// reads its other end's), whoever set them: nothing of the program's is read.
fn reads_unshown(master: RawFd) -> bool {
    // SAFETY: tcgetattr of a master we hold, into a struct of ours.
    let mut modes: libc::termios = unsafe { std::mem::zeroed() };
    let read = unsafe { libc::tcgetattr(master, &mut modes) } == 0;
    read && modes.c_lflag & libc::ECHO == 0 && modes.c_lflag & libc::ICANON != 0
}

/// Process `pid`'s group, as `/proc/PID/stat` has it.
fn group_of(pid: i32) -> Option<i32> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let (_, mut fields) = crate::tree::stat_fields(&stat)?;
    fields.nth(2)?.parse().ok()
}

/// The descriptor process `pid` is blocked reading (`read` or `readv`), by `/proc/PID/
/// syscall`: none where it is in another call, running, or can't be read.
fn reading(pid: i32) -> Option<i32> {
    let said = std::fs::read_to_string(format!("/proc/{pid}/syscall")).ok()?;
    let mut words = said.split_whitespace();
    let call: libc::c_long = words.next()?.parse().ok()?;
    if call != libc::SYS_read && call != libc::SYS_readv {
        return None;
    }
    i32::from_str_radix(words.next()?.trim_start_matches("0x"), 16).ok()
}

/// The device of what process `pid`'s descriptor `fd` is open on.
fn fd_rdev(pid: i32, fd: i32) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(format!("/proc/{pid}/fd/{fd}")).ok().map(|m| m.rdev())
}

/// Whether process `pid`'s program is of this one's word size and machine (its ELF class
/// and `e_machine`): a call's number and arguments in `/proc/PID/syscall` are read as this
/// build's.
fn same_word_size(pid: i32) -> bool {
    static OURS: std::sync::OnceLock<Option<[u8; 20]>> = std::sync::OnceLock::new();
    let head = |path: &str| -> Option<[u8; 20]> {
        use std::io::Read as _;
        let mut bytes = [0u8; 20];
        std::fs::File::open(path).ok()?.read_exact(&mut bytes).ok()?;
        (bytes[..4] == *b"\x7fELF").then_some(bytes)
    };
    let Some(ours) = *OURS.get_or_init(|| head("/proc/self/exe")) else { return false };
    // (Its class, byte 4, and its machine, bytes 18 and 19.)
    head(&format!("/proc/{pid}/exe")).is_some_and(|theirs| theirs[4] == ours[4] && theirs[5] == ours[5] && theirs[18..20] == ours[18..20])
}
