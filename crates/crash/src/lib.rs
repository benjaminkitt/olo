//! What every Olo program leaves when it crashes, so the crash can be
//! looked into after: [`install`], the first thing `main` does
//! (`olo_kit::run` does it for the kit's apps; a test checks every
//! program does, tests/every_program.rs).
//!
//! - **A report**, one JSON file a crash in `~/.local/state/olo/crashes/`
//!   ([`dir`]), `PROGRAM-PID-MILLIS.json`, the newest [`KEPT`] of each
//!   program kept:
//!   - a panic, any thread's, whether the program goes on or not: its
//!     message, where (its file and line), the thread, and the backtrace,
//!     each frame named by its function. A release's programs keep their
//!     symbol table and not their line tables (tools/release.sh: `strip
//!     --strip-debug`; with them the archive was twice as large), so the
//!     frames under the panic say no file or line; a build of the tree
//!     says those too;
//!   - a fatal signal (SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT): which,
//!     its code and address (a sent one's sender instead), the thread, and
//!     where it was: the instruction and stack pointers, and where the
//!     executable was loaded (`base`), so `ip` less `base` is the place in
//!     the file: `addr2line -f -e` of the released program names its
//!     function, and of an unstripped build of the same sources its file
//!     and line too (no core is made of a program that is undumpable).
//!     Written by the handler with
//!     system calls alone (async-signal-safe: nothing allocated, no lock
//!     taken), which then hands the signal on to what had it before
//!     (std's stack-overflow check, else the default action), so a core
//!     is still made: `coredumpctl info PID` has the rest.
//!
//!   Each says the program, its pid, its executable and build (the
//!   file's time), when it started and when it crashed.
//! - **Its log in the journal**: a program whose stderr goes nowhere
//!   (/dev/null: one started by Tracker, Deskbar or another app) sends
//!   it to the journal (its stream socket, named for the program), so
//!   Logs shows what it said, and its panic's message.
//!
//! Nothing is done while the program runs: a panic hook and five signal
//! handlers set at start, a few system calls (under 100 µs), and nothing
//! after until a crash.
//!
//! `OLO_CRASH_CHECK=panic` makes [`install`] panic at once, in a function
//! of its own, so a release's check can read what its programs' reports
//! name (tools/publish-release.sh, step 5). Unset, or set to anything
//! else, it does nothing.

use std::{
    ffi::{CStr, CString},
    io::Write as _,
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::{ffi::OsStrExt as _, fs::MetadataExt as _, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// Reports kept for each program, the newest.
pub const KEPT: usize = 10;
/// Reports one process writes at most (a panic over and over in a
/// pool's workers).
const MOST: u32 = 4;
const SIGNALS: [libc::c_int; 5] = [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT];
const JOURNAL: &str = "/run/systemd/journal/stdout";

/// What the handlers need, made at start (nothing is made in them).
struct Setup {
    program: String,
    /// Ready before any signal handler runs.
    stem: String,
    pending: CString,
    dir: PathBuf,
    /// `dir`, NUL-ended, for the signal handler.
    dir_c: CString,
    /// `dir` and each folder above it, the top one first: what is made of
    /// it where it's missing.
    folders: Vec<CString>,
    /// `dir` is in a folder every account can write to ([`place`]).
    shared: bool,
    /// Escaped once so the signal handler can write the full path even
    /// when it would outgrow the alternate stack.
    exe_json: String,
    /// The executable's time (seconds): which build it was.
    build: u64,
    /// Where the executable is loaded (its load bias): an address in it
    /// less this is the address in the file.
    base: u64,
    started_ms: u64,
}

static SETUP: OnceLock<Setup> = OnceLock::new();
/// What had each of `SIGNALS` before, to hand it on.
static BEFORE: OnceLock<[libc::sigaction; 5]> = OnceLock::new();
/// A panic was reported: the abort that may follow is the same crash.
static PANICKED: AtomicBool = AtomicBool::new(false);
/// A signal was reported: what it's handed on to isn't reported again.
static SIGNALLED: AtomicBool = AtomicBool::new(false);
static REPORTED: AtomicU32 = AtomicU32::new(0);
/// stderr is the journal's stream (`journal_stderr`): a crash's line is
/// marked an error there ("<3>").
static JOURNALED: AtomicBool = AtomicBool::new(false);

/// What a crash's line starts with: the journal's mark for an error, if
/// it goes there.
fn error_mark() -> &'static [u8] {
    if JOURNALED.load(Ordering::Relaxed) { b"<3>" } else { b"" }
}

/// Where reports go: `~/.local/state/olo/crashes` (`$XDG_STATE_HOME`'s
/// if set). A program with no home (HOME unset, or `/`) leaves them in
/// /var/lib/olo/crashes as root (the Wi-Fi healer). As anyone else it
/// uses `olo/crashes` in the account's runtime folder
/// (`$XDG_RUNTIME_DIR`, which goes when the account logs out), or
/// /var/tmp/olo-crashes-UID where that isn't set or isn't private.
pub fn dir() -> PathBuf {
    place().0
}

/// Open an existing report folder without changing its permissions.
/// Readers keep this descriptor while listing and opening the reports.
pub fn open_report_dir(path: &Path) -> Option<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let metadata = file.metadata().ok()?;
    // SAFETY: geteuid has no preconditions.
    (metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0).then(|| file.into())
}

/// [`dir`], and whether it is in a folder every account can write to
/// (/var/tmp).
fn place() -> (PathBuf, bool) {
    let absolute = |v: &str| std::env::var_os(v).map(PathBuf::from).filter(|p| p.is_absolute());
    if let Some(state) = absolute("XDG_STATE_HOME") {
        return (state.join("olo/crashes"), false);
    }
    if let Some(home) = absolute("HOME").filter(|home| home != Path::new("/")) {
        return (home.join(".local/state/olo/crashes"), false);
    }
    // SAFETY: getuid and geteuid have no preconditions.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    if uid == 0 {
        return (PathBuf::from("/var/lib/olo/crashes"), false);
    }
    let private = |p: &PathBuf| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && m.uid() == euid && m.mode() & 0o077 == 0);
    if let Some(runtime) = absolute("XDG_RUNTIME_DIR").filter(private) {
        return (runtime.join("olo/crashes"), false);
    }
    // (`OLO_CRASH_SHARED`: another folder than /var/tmp, for the tests.)
    let shared = absolute("OLO_CRASH_SHARED").unwrap_or_else(|| PathBuf::from("/var/tmp"));
    (shared.join(format!("olo-crashes-{uid}")), true)
}

/// The program's name: its executable's (an upgrade's old one has
/// " (deleted)" after it).
fn program_name(exe: &Path) -> String {
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "olo".into());
    let name = name.trim_end_matches(" (deleted)");
    // Safe in a file name and in JSON as it is.
    name.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect()
}

/// Reserve room for two hyphens, a decimal PID, a u64 timestamp and
/// “.json” in the signal handler's 96-byte name. Keep programs with a
/// long common prefix apart. The report itself keeps the full name.
fn report_stem(program: &str) -> String {
    use std::hash::{Hash as _, Hasher as _};
    const MAX: usize = 96 - 2 - 10 - 20 - 5;
    if program.len() <= MAX {
        return program.to_owned();
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    program.hash(&mut hash);
    // program_name returns ASCII.
    format!("{}-{:016x}", &program[..MAX - 17], hash.finish())
}

/// Whether a panic's message is `print!`'s or `eprint!`'s on a pipe its
/// reader closed.
fn output_cut_off(message: Option<&str>) -> bool {
    message.is_some_and(|m| (m.starts_with("failed printing to stdout") || m.starts_with("failed printing to stderr")) && m.contains("Broken pipe"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// How many files every program may keep open as it starts
/// (RLIMIT_NOFILE's soft limit), wherever Olo sets it: an Olo computer
/// (Olo Doctor and the installer), a Rex server (its Tweaks) and an
/// Armada host (Ben, 2026-12-09: "make the file limits unlimited
/// everywhere"; 1,048,576 is the number he chose). The most a program
/// may raise itself to (the hard limit) is this, or the host's own
/// where its settings give more: that is never lowered. The soft limit
/// is this, never the host's more: a host saying infinity, or millions,
/// would start every program with up to a billion, and a program that
/// closes or sizes something by every descriptor up to its soft limit
/// takes minutes or gigabytes then (the lead's ruling, 2026-12-10).
/// Never above the kernel's own ceiling where that is lower
/// (`fs.nr_open`): a login whose limits can't be set is refused (on
/// Debian, it starts with less).
///
/// What that changes, for programs that start with it rather than
/// with 1,024: a program that still keeps its descriptors in `select`'s
/// fixed set (1,024 of them) is no different until it holds 1,024
/// files. Past that, today it is refused the next one, an error it can
/// report; with this it is given number 1,024 or above, which the set
/// has no room for, and it stops ("buffer overflow detected", in a
/// program built with the checks Fedora builds its packages with) or
/// writes over its own memory (without them). That is why logins and
/// systemd start every program at 1,024. Nothing of Olo's uses
/// `select`; what Olo's programs start has had their raised limit all
/// along ([`raise_open_files`]).
pub const OPEN_FILES_LIMIT: u64 = 1_048_576;

/// The most the kernel allows of inotify's limits for each account
/// (`fs.inotify.max_user_instances`, `fs.inotify.max_user_watches`: a
/// C `int`): no limit, in effect, which Olo sets everywhere (Ben,
/// 2026-12-09). What it costs: each watch a program adds holds about a
/// kilobyte of the kernel's own memory, which is never swapped out, for
/// as long as the watch lasts. With the limit, a program that adds
/// watches without end (a fault, or a file manager following a whole
/// disk) is refused once it reaches it; without, nothing stops it
/// before memory does.
pub const INOTIFY_MOST: u64 = 2_147_483_647;

/// How many events inotify may hold for each program that follows
/// files before it reads them (`fs.inotify.max_queued_events`; the
/// kernel's default is 16,384). Not the kernel's most: this limit is
/// what keeps a program that stops reading from filling the kernel's
/// memory. Past it, the program is told it missed events
/// (`IN_Q_OVERFLOW`) and looks again (the lead's ruling, 2026-12-09:
/// no program of Olo's has met it).
pub const INOTIFY_QUEUED: u64 = 1_048_576;

/// The most the kernel allows of the files open on the whole computer
/// (`fs.file-max`: a C `long`): no limit, in effect. systemd sets it so
/// as the computer starts.
pub const FILE_MAX_MOST: u64 = i64::MAX as u64;

/// The number a program whose limits on open files are `soft` and
/// `hard` is to start with: its soft limit raised to the hard one, but
/// no further than [`OPEN_FILES_LIMIT`], and never lowered: a soft limit
/// already above it (given by whatever started the program) is kept.
/// Olo's programs as they start ([`raise_open_files`]), and Olo Doctor's
/// fix for those already running: one rule.
pub fn open_files_to_start(soft: u64, hard: u64) -> u64 {
    soft.max(hard.min(OPEN_FILES_LIMIT))
}

/// This program may keep as many files open as Olo gives every program:
/// the limit it starts with (RLIMIT_NOFILE's soft limit, 1,024 from a
/// login, kept so low for programs that still use `select`) raised
/// towards the most it may be (the hard limit: 524,288 on Fedora as it
/// comes), as far as [`OPEN_FILES_LIMIT`] and never lowered
/// ([`open_files_to_start`]). Not to a hard limit above Olo's (a host's
/// `DefaultLimitNOFILE=infinity`, or a file of limits saying millions:
/// see [`OPEN_FILES_LIMIT`]). Its old and new value; None where it can't
/// be read.
///
/// Every Olo program does this as it starts (`install`), and what it
/// starts inherits it. A window server's every client, buffer and
/// sync object is a file; app_server with three displays' windows had
/// 696 open of its 1,024 when Deskbar's folding made every window draw
/// anew, and past the limit the kernel drops the descriptors programs
/// send: Terminal and Tracker lost their windows ("file descriptor
/// expected", 2026-11-18). A terminal's shells and a file manager's
/// folders are files too.
pub fn raise_open_files() -> Option<(u64, u64)> {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit writes `limit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    let was = limit.rlim_cur;
    // ("Unlimited" isn't given for files: the kernel's own ceiling then.)
    let most = if limit.rlim_max == libc::RLIM_INFINITY { std::fs::read_to_string("/proc/sys/fs/nr_open").ok().and_then(|n| n.trim().parse().ok()).unwrap_or(1_048_576) } else { limit.rlim_max };
    let start = open_files_to_start(was, most);
    if start == was {
        return Some((was, was));
    }
    limit.rlim_cur = start;
    // SAFETY: setrlimit reads `limit`; a soft limit up to the hard one needs no privilege.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Some((was, was));
    }
    Some((was, start))
}

/// A block of this size or more is mapped by itself and unmapped the
/// moment it is freed, whichever thread asked (where the C library
/// starts: `give_memory_back` holds it there).
const MAPPED: libc::c_int = 128 << 10;
/// What may stay free at the end of a thread's share of the heap before
/// it goes back to the system (where the C library starts, too).
const KEPT_FREE: libc::c_int = 128 << 10;

/// Memory this program has finished with goes back to the system: the C
/// library's allocator held to the two thresholds it starts with.
/// Whether it took them (false where the C library isn't glibc, or with
/// `OLO_MALLOC_AS_IT_COMES` set: to measure one against the other). For
/// a program to call as it starts, after [`install`]: the compositor
/// does.
///
/// Left alone, glibc raises both as a program runs. Once a block of up
/// to 32 MiB has been mapped and freed, blocks up to that size are no
/// longer mapped by themselves but cut from the asking thread's arena;
/// and from then on an arena's free end is given back only once it is
/// twice that large, which an arena of 64 MiB never is. `malloc_trim`
/// doesn't take it either: of a thread's arena it returns the holes,
/// never the end. So a thread that needed much for a moment keeps it for
/// the life of the program, written to and unused. The compositor's
/// wallpaper thread decodes a picture of 35 MiB to show 5: its arena
/// stood at 37 MiB, 36.8 of it dirty, on every screen, an agent's too
/// (2026-11-21).
///
/// Measured in turn (release builds; a test desktop of 1440 x 900 at 1x
/// drawing on the GPU, at rest): the compositor's own memory 54.1 MiB to
/// 22.6, twice each.
/// Over a run of the speed benchmark its time on the processors was 3.6 s
/// as the allocator comes and 3.2 and 3.4 s so held: three fifths more
/// page faults, which cost less than they save.
///
/// Not for every program, yet. The kit's apps were tried with the same
/// (through `GLIBC_TUNABLES`, without a rebuild). At rest they held the
/// same either way, but for what a first run's compiling of shaders
/// leaves, which no threshold gives back (it is in use). And StyledEdit
/// scrolling and typing took a fifth more of a processor, Viewer
/// resizing a sixth: what a frame frees went back to the system and was
/// faulted in again with every frame. With the thresholds higher (32
/// MiB mapped, 4 or 16 kept free) that cost went, and with it the gain
/// after a first run. docs/TODO.md has what to try there.
pub fn give_memory_back() -> bool {
    if std::env::var_os("OLO_MALLOC_AS_IT_COMES").is_some() {
        return false;
    }
    #[cfg(target_env = "gnu")]
    // SAFETY: two settings of the C library's allocator, plain numbers.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, MAPPED) == 1 && libc::mallopt(libc::M_TRIM_THRESHOLD, KEPT_FREE) == 1
    }
    #[cfg(not(target_env = "gnu"))]
    false
}

static OPEN_FILES: OnceLock<Option<(u64, u64)>> = OnceLock::new();

/// What `install` found and made of this program's limit on open files
/// (`raise_open_files`: what it was, what it is), for a program that
/// says so in its log.
pub fn open_files() -> Option<(u64, u64)> {
    OPEN_FILES.get().copied().flatten()
}

/// What every Olo program does first: it may keep the files it needs
/// open (`raise_open_files`), and is ready for a crash: the report's
/// hook and handlers, and stderr to the journal when it goes nowhere.
/// Once; the first thing `main` does (`tests/every_program.rs` holds
/// every program to it).
pub fn install() {
    if SETUP.get().is_some() {
        return;
    }
    let _ = OPEN_FILES.set(raise_open_files());
    let exe = std::env::current_exe().unwrap_or_default();
    let program = program_name(&exe);
    let exe = exe.to_string_lossy().trim_end_matches(" (deleted)").to_owned();
    let build = std::fs::metadata(&exe).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let (dir, shared) = place();
    let Ok(dir_c) = CString::new(dir.as_os_str().as_bytes()) else { return };
    let mut folders: Vec<CString> = dir.ancestors().filter_map(|p| CString::new(p.as_os_str().as_bytes()).ok()).collect();
    folders.reverse();
    journal_stderr(&program);
    let stem = report_stem(&program);
    let marker = format!(".prune-{stem}");
    let pending = CString::new(marker.as_bytes()).expect("ASCII report name");
    // A signal handler cannot allocate the list for pruning. Claim its
    // request first so another crash can leave a fresh one during the scan.
    if std::fs::symlink_metadata(dir.join(&marker)).is_ok_and(|m| m.is_file() && m.len() == 0 && m.mode() & 0o077 == 0)
        && let Some(folder) = open_report_dir(&dir)
    {
        // SAFETY: the folder is open and pending is a terminated basename.
        if unsafe { libc::unlinkat(folder.as_raw_fd(), pending.as_ptr(), 0) } == 0 {
            prune(&folder, &stem);
        }
    }
    if SETUP.set(Setup { program, stem, pending, dir, dir_c, folders, shared, exe_json: escape(&exe), build, base: load_base(), started_ms: now_ms() }).is_err() {
        return;
    }
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Output a reader stopped reading (`olo-screen --help | head`):
        // not a crash, the end a shell expects of a program whose output
        // was cut off, as SIGPIPE's (128 + 13), with no report. (Rust
        // ignores SIGPIPE, so the write fails and `println!` panics: on
        // 2026-11-15 that read as Agent Screens crashing.)
        if output_cut_off(info.payload_as_str()) {
            std::process::exit(141);
        }
        PANICKED.store(true, Ordering::SeqCst);
        if REPORTED.fetch_add(1, Ordering::SeqCst) < MOST {
            panic_report(info);
        }
        before(info);
    }));
    // SAFETY: sigaction with zeroed (valid, empty) structs, the handler
    // async-signal-safe; what was there is kept first, to hand on to.
    unsafe {
        let mut before: [libc::sigaction; 5] = std::mem::zeroed();
        for (i, s) in SIGNALS.iter().enumerate() {
            libc::sigaction(*s, std::ptr::null(), &mut before[i]);
        }
        let _ = BEFORE.set(before);
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        for s in SIGNALS {
            libc::sigaction(s, &sa, std::ptr::null_mut());
        }
    }
    // (`OLO_CRASH_CHECK=panic`: a panic at once, before the program does
    // anything else, so a release's check can read what its reports name:
    // tools/publish-release.sh, step 5.)
    if std::env::var_os("OLO_CRASH_CHECK").is_some_and(|how| how == "panic") {
        panic_asked_for();
    }
}

/// The panic `OLO_CRASH_CHECK=panic` asks for, in a function of its own:
/// what a report says of it is the function's name and this line.
#[inline(never)]
fn panic_asked_for() -> ! {
    panic!("OLO_CRASH_CHECK=panic: a panic asked for, to see what a crash report names");
}

/// Where the executable is loaded: the first object the C library
/// lists is the program itself (a static one's too). Taken here, as the
/// handler may not ask (glibc's walk takes a lock).
fn load_base() -> u64 {
    unsafe extern "C" fn first(info: *mut libc::dl_phdr_info, _: libc::size_t, base: *mut libc::c_void) -> libc::c_int {
        // SAFETY: `info` is the C library's for this call; `base` is ours, below.
        unsafe { *base.cast::<u64>() = (*info).dlpi_addr };
        1
    }
    let mut base = 0u64;
    // SAFETY: the callback writes `base`, and its 1 ends the walk at the first.
    unsafe { libc::dl_iterate_phdr(Some(first), (&raw mut base).cast()) };
    base
}

/// The instruction and stack pointers in a signal's context, as the
/// thread stood when it came.
#[cfg(target_arch = "x86_64")]
fn pointers(c: &libc::ucontext_t) -> Option<(u64, u64)> {
    Some((c.uc_mcontext.gregs[libc::REG_RIP as usize] as u64, c.uc_mcontext.gregs[libc::REG_RSP as usize] as u64))
}

#[cfg(target_arch = "aarch64")]
fn pointers(c: &libc::ucontext_t) -> Option<(u64, u64)> {
    Some((c.uc_mcontext.pc, c.uc_mcontext.sp))
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn pointers(_: &libc::ucontext_t) -> Option<(u64, u64)> {
    None
}

/// stderr to the journal, if it goes nowhere: /dev/null, or closed.
/// Non-blocking, so a journal that can't keep up loses a line rather
/// than holding the program up.
fn journal_stderr(program: &str) {
    // SAFETY: fstat fills `st`, zeroed first.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let nowhere = unsafe { libc::fstat(2, &mut st) } != 0 || ((st.st_mode & libc::S_IFMT) == libc::S_IFCHR && st.st_rdev == libc::makedev(1, 3));
    if !nowhere {
        return;
    }
    // (`OLO_CRASH_JOURNAL`: another socket, for the tests.)
    let test_socket = std::env::var_os("OLO_CRASH_JOURNAL");
    // A program a test started (cargo's environment, which a test's
    // children have) keeps out of the person's journal: there its lines
    // read as the real program's (olo-logs, Olo Doctor; 2026-11-17, a
    // test's phone service, its stderr discarded, said "can't register
    // with BlueZ" and named the stand-in's phone among the real one's).
    if test_socket.is_none() && std::env::var_os("CARGO_MANIFEST_DIR").is_some() {
        return;
    }
    let socket = test_socket.map_or_else(|| PathBuf::from(JOURNAL), PathBuf::from);
    let Ok(mut s) = UnixStream::connect(socket) else { return };
    // The stream's header: its name, no unit, info unless a line starts
    // "<N>" (a crash's: error), and not on to syslog, the kernel's log or
    // the console.
    if s.write_all(format!("{program}\n\n6\n1\n0\n0\n0\n").as_bytes()).is_err() || s.set_nonblocking(true).is_err() {
        return;
    }
    let _ = s.shutdown(std::net::Shutdown::Read);
    // SAFETY: dup2 onto stderr; `s` closes its own descriptor after.
    if unsafe { libc::dup2(s.as_raw_fd(), 2) } == 2 {
        JOURNALED.store(true, Ordering::Relaxed);
    }
}

/// `s` as a JSON string's insides.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The reports' folder, made where it's missing and held open, so what is
/// checked here is what the report is then written in. None if it's a
/// link or another account's folder, or if it's in /var/tmp and others
/// can write to it. One that others can read, as earlier releases made
/// it, is made private first, or it's None too. With system calls alone,
/// for the signal handler.
fn open_dir(setup: &Setup) -> Option<OwnedFd> {
    // SAFETY: each a system call on `setup`'s C strings and a stat of
    // ours; the descriptor is new, and `OwnedFd`'s from here.
    unsafe {
        for folder in &setup.folders {
            libc::mkdir(folder.as_ptr(), 0o700);
        }
        let fd = libc::open(setup.dir_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let dir = OwnedFd::from_raw_fd(fd);
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != libc::geteuid() {
            return None;
        }
        if setup.shared && st.st_mode & 0o022 != 0 {
            return None;
        }
        if st.st_mode & 0o077 != 0 && (libc::fchmod(fd, 0o700) != 0 || libc::fstat(fd, &mut st) != 0 || st.st_mode & 0o077 != 0) {
            return None;
        }
        Some(dir)
    }
}

/// Writes `report` in `dir` as `part` (a dot, then the report's name) and
/// renames it to its name, so a reader never sees half of one. `part` is
/// always a new file, for the account alone to read: one already there, or
/// a link, is left as it is. Whether the report is in place. With system
/// calls alone, for the signal handler.
fn leave(dir: &OwnedFd, part: &CStr, report: &[&[u8]]) -> bool {
    let dir = dir.as_raw_fd();
    // SAFETY: each a system call on buffers of ours. `part` starts with
    // its dot, so what follows that is a C string too.
    unsafe {
        let fd = libc::openat(dir, part.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600);
        if fd < 0 {
            return false;
        }
        for &piece in report {
            let mut left = piece;
            while !left.is_empty() {
                let n = libc::write(fd, left.as_ptr().cast(), left.len());
                if n > 0 {
                    left = &left[n as usize..];
                } else if n == 0 || *libc::__errno_location() != libc::EINTR {
                    libc::close(fd);
                    libc::unlinkat(dir, part.as_ptr(), 0);
                    return false;
                }
            }
        }
        libc::close(fd);
        if libc::renameat(dir, part.as_ptr(), dir, part.as_ptr().add(1)) == 0 {
            return true;
        }
        libc::unlinkat(dir, part.as_ptr(), 0);
        false
    }
}

fn panic_report(info: &std::panic::PanicHookInfo) {
    let Some(setup) = SETUP.get() else { return };
    let thread = std::thread::current();
    let message = info.payload_as_str().unwrap_or("(not a message)");
    let place = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    let at = now_ms();
    let json = format!(
        "{{\"program\":\"{}\",\"pid\":{},\"exe\":\"{}\",\"build\":{},\"started_ms\":{},\"at_ms\":{},\"kind\":\"panic\",\"thread\":\"{}\",\"message\":\"{}\",\"place\":\"{}\",\"backtrace\":\"{}\"}}\n",
        setup.program,
        std::process::id(),
        setup.exe_json,
        setup.build,
        setup.started_ms,
        at,
        escape(thread.name().unwrap_or("unnamed")),
        escape(message),
        escape(&place),
        escape(&backtrace),
    );
    let name = format!("{}-{}-{at}.json", setup.stem, std::process::id());
    let Ok(part) = CString::new(format!(".{name}")) else { return };
    let Some(dir) = open_dir(setup) else { return };
    if leave(&dir, &part, &[json.as_bytes()]) {
        eprintln!("{}{}: crashed; the report is {}", String::from_utf8_lossy(error_mark()), setup.program, setup.dir.join(name).display());
        prune(&dir, &setup.stem);
    }
}

/// The program's reports past the newest [`KEPT`] go.
fn prune(dir: &OwnedFd, program: &str) {
    // (By its descriptor: the folder the report was written in.)
    let Ok(read) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else { return };
    let mut ours: Vec<(u64, CString)> = read
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let (who, at) = name.strip_suffix(".json")?.rsplit_once('-')?;
            let (stem, pid) = who.rsplit_once('-')?;
            if stem != program || pid.parse::<u32>().is_err() || !e.file_type().ok()?.is_file() {
                return None;
            }
            let at = at.parse().ok()?;
            Some((at, CString::new(name).ok()?))
        })
        .collect();
    ours.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, name) in ours.into_iter().skip(KEPT) {
        // SAFETY: unlinkat on an open folder and a C string of ours.
        unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    }
}

/// Bytes gathered in place, for the signal handler (nothing allocated).
struct Buf<const N: usize> {
    b: [u8; N],
    n: usize,
}

impl<const N: usize> Buf<N> {
    fn new() -> Self {
        Buf { b: [0; N], n: 0 }
    }

    fn put(&mut self, s: &[u8]) -> &mut Self {
        for &c in s {
            if self.n < N {
                self.b[self.n] = c;
                self.n += 1;
            }
        }
        self
    }

    /// As a JSON string's insides.
    fn esc(&mut self, s: &[u8]) -> &mut Self {
        for &c in s {
            match c {
                b'"' | b'\\' => self.put(&[b'\\', c]),
                c if c < 0x20 => self.put(b"?"),
                c => self.put(&[c]),
            };
        }
        self
    }

    fn num(&mut self, mut v: u64) -> &mut Self {
        let mut d = [0u8; 20];
        let mut i = d.len();
        loop {
            i -= 1;
            d[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.put(&d[i..])
    }

    fn int(&mut self, v: i64) -> &mut Self {
        if v < 0 {
            self.put(b"-");
        }
        self.num(v.unsigned_abs())
    }

    fn hex(&mut self, v: u64) -> &mut Self {
        self.put(b"0x");
        let mut d = [0u8; 16];
        let mut i = d.len();
        let mut v = v;
        loop {
            i -= 1;
            d[i] = b"0123456789abcdef"[(v & 15) as usize];
            v >>= 4;
            if v == 0 {
                break;
            }
        }
        self.put(&d[i..])
    }

    fn bytes(&self) -> &[u8] {
        &self.b[..self.n]
    }
}

fn signal_name(sig: libc::c_int) -> &'static [u8] {
    match sig {
        libc::SIGSEGV => b"SIGSEGV",
        libc::SIGBUS => b"SIGBUS",
        libc::SIGILL => b"SIGILL",
        libc::SIGFPE => b"SIGFPE",
        libc::SIGABRT => b"SIGABRT",
        _ => b"signal",
    }
}

extern "C" fn on_signal(sig: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    let first = !SIGNALLED.swap(true, Ordering::SeqCst);
    // An abort after a panic (one while unwinding) is that panic's crash.
    if first
        && !(sig == libc::SIGABRT && PANICKED.load(Ordering::SeqCst))
        && REPORTED.fetch_add(1, Ordering::SeqCst) < MOST
        && let Some(setup) = SETUP.get()
    {
        // SAFETY: `info` and `context` are the kernel's, for this signal.
        unsafe { signal_report(setup, sig, &*info, context.cast::<libc::ucontext_t>().as_ref()) };
    }
    // SAFETY: sigaction, signal and raise are async-signal-safe.
    unsafe {
        if info.is_null() || (*info).si_code <= 0 {
            // Sent (kill, abort's raise): its default action, as its
            // sender meant (std's handler would take a sent SIGSEGV for
            // no overflow and let the program go on), as this returns.
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        } else {
            // A fault: what had it before has it again, and it comes
            // back as its instruction runs again (std's overflow check,
            // then the default).
            let i = SIGNALS.iter().position(|s| *s == sig).unwrap_or(0);
            match BEFORE.get() {
                Some(before) => libc::sigaction(sig, &before[i], std::ptr::null_mut()),
                None => {
                    libc::signal(sig, libc::SIG_DFL);
                    0
                }
            };
        }
    }
}

/// The signal's report, with system calls alone. Out of line, so the
/// handler's own frame stays small: a signal that comes while another's
/// handler runs (std's stack-overflow abort) lands on what's left of the
/// thread's alternate stack.
///
/// # Safety
/// In a signal handler, `setup` made before it was installed.
#[inline(never)]
unsafe fn signal_report(setup: &Setup, sig: libc::c_int, info: &libc::siginfo_t, context: Option<&libc::ucontext_t>) {
    // SAFETY: each a system call on buffers of ours (async-signal-safe).
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts);
        let at = ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000;
        let pid = libc::getpid() as u64;
        let tid = libc::syscall(libc::SYS_gettid) as u64;
        let mut thread = [0u8; 17];
        libc::prctl(libc::PR_GET_NAME, thread.as_mut_ptr());
        let thread = &thread[..thread.iter().position(|c| *c == 0).unwrap_or(16)];
        // A fault's address; a sent signal's sender.
        let sent = info.si_code <= 0;
        let address = if sent { 0 } else { info.si_addr() as u64 };
        let sender = if sent { info.si_pid() as u64 } else { 0 };
        let mut name = Buf::<96>::new();
        name.put(setup.stem.as_bytes()).put(b"-").num(pid).put(b"-").num(at).put(b".json");
        // (Room for all of `name`, its dot and the NUL.)
        let mut part = Buf::<98>::new();
        part.put(b".").put(name.bytes()).put(b"\0");
        // (Kept small: it may run on a thread's alternate signal stack,
        // a few kilobytes.)
        let mut j = Buf::<1280>::new();
        j.put(b"{\"program\":\"").put(setup.program.as_bytes());
        j.put(b"\",\"pid\":").num(pid);
        j.put(b",\"exe\":\"");
        let path_at = j.bytes().len();
        j.put(b"\",\"build\":").num(setup.build);
        j.put(b",\"started_ms\":").num(setup.started_ms);
        j.put(b",\"at_ms\":").num(at);
        j.put(b",\"kind\":\"signal\",\"thread\":\"").esc(thread);
        j.put(b"\",\"tid\":").num(tid);
        j.put(b",\"signal\":\"").put(signal_name(sig));
        j.put(b"\",\"code\":").int(info.si_code as i64);
        if sent {
            j.put(b",\"sent_by\":").num(sender);
        } else {
            j.put(b",\"address\":\"").hex(address).put(b"\"");
        }
        if let Some((ip, sp)) = context.and_then(pointers) {
            j.put(b",\"ip\":\"").hex(ip).put(b"\",\"sp\":\"").hex(sp).put(b"\"");
        }
        j.put(b",\"base\":\"").hex(setup.base).put(b"\"");
        j.put(b",\"core\":\"coredumpctl info ").num(pid).put(b"\"}\n");
        let Ok(part) = CStr::from_bytes_with_nul(part.bytes()) else { return };
        let Some(dir) = open_dir(setup) else { return };
        let (before, after) = j.bytes().split_at(path_at);
        if !leave(&dir, part, &[before, setup.exe_json.as_bytes(), after]) {
            return;
        }
        let pending = libc::openat(dir.as_raw_fd(), setup.pending.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600);
        if pending >= 0 {
            libc::close(pending);
        }
        for piece in [error_mark(), setup.program.as_bytes(), b": ", signal_name(sig), b"; the report is ", setup.dir_c.as_bytes(), b"/", name.bytes(), b"\n"] {
            libc::write(2, piece.as_ptr().cast(), piece.len());
        }
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_cut_off_is_told_apart() {
        assert!(output_cut_off(Some("failed printing to stdout: Broken pipe (os error 32)")));
        assert!(output_cut_off(Some("failed printing to stderr: Broken pipe (os error 32)")));
        assert!(!output_cut_off(Some("failed printing to stdout: No space left on device (os error 28)")));
        assert!(!output_cut_off(Some("Broken pipe")) && !output_cut_off(None));
    }

    #[test]
    fn names_and_numbers_as_written() {
        assert_eq!(program_name(Path::new("/home/me/.local/bin/olo-viewer (deleted)")), "olo-viewer");
        assert_eq!(program_name(Path::new("/x/we\"ird name")), "we_ird_name");
        let mut b = Buf::<64>::new();
        b.num(0).put(b" ").num(18446744073709551615).put(b" ").int(-6).put(b" ").hex(0x7f92_d002_28f7).put(b" ").esc(b"a\"b\\c\n");
        assert_eq!(std::str::from_utf8(b.bytes()).unwrap(), "0 18446744073709551615 -6 0x7f92d00228f7 a\\\"b\\\\c?");
        let mut small = Buf::<4>::new();
        small.put(b"toolong");
        assert_eq!(small.bytes(), b"tool");
        assert_eq!(escape("a\"\n\u{1}"), "a\\\"\\n\\u0001");
    }

    #[test]
    fn a_long_program_name_leaves_a_discoverable_signal_report() {
        let scratch = test_dir::new("long-signal-name-");
        let dir = scratch.path().to_owned();
        let program = "long-name-".repeat(18);
        let stem = report_stem(&program);
        let marker = format!(".prune-{stem}");
        let exe = format!("/opt/{}{program}", "nested/".repeat(256));
        let setup = Setup {
            exe_json: escape(&exe),
            stem,
            pending: CString::new(marker.as_bytes()).unwrap(),
            program,
            dir_c: CString::new(dir.as_os_str().as_bytes()).unwrap(),
            dir: dir.clone(),
            folders: Vec::new(),
            shared: false,
            build: 0,
            base: 0,
            started_ms: 0,
        };
        // SAFETY: a synthetic sent signal with zero sender and no
        // machine context. Only the test directory receives a report.
        unsafe { signal_report(&setup, libc::SIGABRT, &std::mem::zeroed(), None) };
        assert!(dir.join(&marker).is_file());
        let entry = std::fs::read_dir(dir).unwrap().flatten().find(|e| e.file_name() != marker.as_str()).unwrap();
        let name = entry.file_name().into_string().unwrap();
        assert!(name.ends_with(".json") && name.contains(&format!("-{}-", std::process::id())), "{name}");
        let report = std::fs::read_to_string(entry.path()).unwrap();
        assert!(report.contains(&exe) && report.contains("\"signal\":\"SIGABRT\"") && report.ends_with("}\n"));
    }

    #[test]
    fn report_retention_only_removes_the_exact_programs_older_files() {
        let scratch = test_dir::new("crash-retention-");
        let dir = scratch.path();
        for i in 0..=KEPT {
            std::fs::write(dir.join(format!("olo-tool-9-{}.json", i + 100)), "report").unwrap();
        }
        let other = dir.join("olo-tool-helper-9-1.json");
        std::fs::write(&other, "unrelated").unwrap();
        prune(&OwnedFd::from(std::fs::File::open(dir).unwrap()), "olo-tool");
        assert!(other.is_file());
        assert!(!dir.join("olo-tool-9-100.json").exists());
        assert!(dir.join("olo-tool-9-101.json").exists());
    }

    /// A report never goes into a file that was already there, or through
    /// a link. (Here and not in tests/crashes.rs: a report's name has the
    /// millisecond of its crash, which a test can't know before.)
    #[test]
    fn a_report_is_always_a_new_file() {
        let scratch = test_dir::new("olo-crash-new-");
        let (dir, kept) = (scratch.path().join("crashes"), scratch.path().join("kept"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&kept, "as it was").unwrap();
        std::os::unix::fs::symlink(&kept, dir.join(".linked.json")).unwrap();
        std::fs::hard_link(&kept, dir.join(".there.json")).unwrap();
        let open = OwnedFd::from(std::fs::File::open(&dir).unwrap());
        for part in [c".linked.json", c".there.json"] {
            assert!(!leave(&open, part, &[b"a report"]), "{part:?} was taken for a new file");
        }
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "as it was");
        assert!(leave(&open, c".new.json", &[b"a report"]));
        assert_eq!(std::fs::read_to_string(dir.join("new.json")).unwrap(), "a report");
    }
}
