//! `oa`'s jobs, slots and locks: `oa job …`, `oa slot …`, `oa lock …`.
//!
//! A slot is a count of how many may do a heavy thing at once (`build`), a lock one at a
//! time (a landing, a live test run): both held round a command in the foreground (`oa slot
//! exec`, `oa lock exec`), on a connection of their own ([`olo_armada_proto::holds`]), or by
//! a job, a command the daemon runs that outlives its asker's turn (`oa job run`).

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use olo_armada_proto::holds::{HOLD_HEADER, HoldAsk, HoldKind, HoldSaid, MAX_HOLD_LINE};
use olo_armada_proto::job_log::{JOB_LOG_HEADER, JobLogAsk, JobLogPosition, JobLogSaid};
use olo_armada_proto::{AuthLevel, CallerContext, ENV_AGENT, ENV_SESSION, ENV_TREE, JobRecord, JobStatus, JobsListed, Request, ResponseData, RpcEnvelope, RpcReply, SlotInfo, UserIdentity, WIRE_LEVEL};

use crate::server::{connect_failed, default_socket_path, unix_rpc_within};

/// `oa job wait`'s code for a wait that ended with the job still running or waiting (as
/// `timeout` says it), and `oa slot exec`'s and `oa lock exec`'s for one that waited its
/// whole time.
pub const EXIT_TIMED_OUT: i32 = 124;
/// `oa job wait`'s code for a job that was cancelled.
pub const EXIT_CANCELLED: i32 = 125;
/// `oa job wait`'s code for a job on a terminal that may be waiting there for an answer
/// (`JobRecord::asking`): said at once, not waited through.
pub const EXIT_ASKING: i32 = 123;

const USAGE: &str = "\
usage: oa slot exec NAME [--places N] [--timeout S] -- CMD...
       oa lock exec NAME [--timeout S] -- CMD...
       oa slot list | oa lock list | oa slot set NAME PLACES [--tree TREE]
       oa job run TREE NAME [--slot S] [--lock L] [--cwd DIR] [--out NAME] [--quiet] [--retry-if-provider-busy] [--no-tty] -- CMD...
       oa job wait JOB_ID... [--timeout S] | oa job show JOB_ID | oa job cancel JOB_ID | oa job rerun JOB_ID
       oa job input JOB_ID (TEXT | --file F) [--no-enter] | oa job input JOB_ID --key KEY[,KEY...]
       oa job log JOB_ID [--tail N] [--follow] [--raw] | oa job list TREE [--running] [--last N] [--archived | --all]
       oa job archive JOB_ID... | oa job archive --ended TREE | oa job unarchive JOB_ID...

A job runs on a terminal the daemon keeps (TERM=xterm-256color, 120x40 till a person's
window shows it), as a person's command would: it colours, draws its progress, and a
program that would ask does ask (a person may watch it and type at it in Olo Agent
Armada's Status > Jobs). Give a command nobody will answer its no-questions flags
(GIT_TERMINAL_PROMPT=0, ssh -o BatchMode=yes, sudo -n, apt-get -y), or --no-tty.
One that has written nothing for 30 s and reads its terminal, or reads a line it doesn't
show (a password), may be asking: its asker is told, `oa job wait` says so at once (exit
123), and `oa job input` answers it.
Its log's file (--out NAME's too) holds its terminal's bytes, as a person's pane shows them:
lines end CR LF, and colours and lines drawn again are in it. `oa job log` gives its words,
a line drawn again as it last stood (--raw: the bytes). It keeps 64 MiB as it comes, then
its last 4 MiB at its end.
With --no-tty the job gets no input and writes directly to its log, with no size limit.
Jobs keep running across updates. Both builds must support handing over the job, or
the update ends it. Only a person's --no-tty job survives a daemon stop or crash.
An ended job can be archived: it leaves `oa job list` and the Jobs view's list (--archived
lists the archived alone, --all both), its record, log and events kept as they were, and
it is removed with the project's other ended jobs when its retention says (30 days unless
set). `oa job unarchive` puts it back. `--ended TREE` archives every ended job you may. Who
may is who may cancel: an agent its own jobs and those of the agents below it, the
project's lead any of its project's.";

/// What a verb takes before its `--` (or in all its words, where it has none): the flags
/// with a value, the flags alone, and how many words.
struct Takes {
    valued: &'static [&'static str],
    bare: &'static [&'static str],
    words: std::ops::RangeInclusive<usize>,
}

/// What each verb takes ([`Takes`]).
fn takes(noun: &str, verb: &str) -> Option<Takes> {
    let t = |valued, bare, words| Some(Takes { valued, bare, words });
    match (noun, verb) {
        ("slot", "exec") => t(&["--places", "--timeout"], &[], 1..=1),
        ("lock", "exec") => t(&["--timeout"], &[], 1..=1),
        ("slot" | "lock", "list") => t(&[], &[], 0..=0),
        ("slot", "set") => t(&["--tree"], &[], 2..=2),
        ("job", "run") => t(&["--slot", "--lock", "--cwd", "--out"], &["--quiet", "--retry-if-provider-busy", "--retry-on-capacity", "--no-tty"], 2..=2),
        ("job", "input") => t(&["--file", "--key"], &["--no-enter"], 1..=2),
        ("job", "wait") => t(&["--timeout"], &[], 1..=usize::MAX),
        ("job", "show" | "cancel" | "rerun") => t(&[], &[], 1..=1),
        ("job", "log") => t(&["--tail"], &["--follow", "--raw"], 1..=1),
        ("job", "list") => t(&["--last"], &["--running", "--archived", "--all"], 1..=1),
        ("job", "archive") => t(&[], &["--ended"], 1..=usize::MAX),
        ("job", "unarchive") => t(&[], &[], 1..=usize::MAX),
        _ => None,
    }
}

/// `head` (a verb's words before its `--`) refused, exit 2, where it holds a flag the verb
/// doesn't take (named), a flag's value missing, or a word too many; usage where too few.
fn check(noun: &str, verb: &str, takes: &Takes, head: &[String]) -> Result<(), i32> {
    let mut words = Vec::new();
    let mut it = head.iter();
    while let Some(a) = it.next() {
        if takes.valued.contains(&a.as_str()) {
            if it.next().is_none() {
                eprintln!("error: `oa {noun} {verb}`'s {a} takes a value");
                return Err(2);
            }
        } else if takes.bare.contains(&a.as_str()) {
        } else if a.starts_with('-') && a.len() > 1 {
            let known: Vec<&str> = takes.valued.iter().chain(takes.bare).copied().collect();
            let known = if known.is_empty() { "none".to_owned() } else { known.join(", ") };
            eprintln!("error: `oa {noun} {verb}` doesn't take {a} (it takes: {known})");
            return Err(2);
        } else {
            words.push(a);
        }
    }
    if words.len() > *takes.words.end() {
        eprintln!("error: `oa {noun} {verb}` takes {} word{} before its flags: `{}` is one too many", takes.words.end(), if *takes.words.end() == 1 { "" } else { "s" }, words[*takes.words.end()]);
        return Err(2);
    }
    if words.len() < *takes.words.start() {
        return Err(usage());
    }
    Ok(())
}

/// `oa job|slot|lock …` (`args` from the verb on, `--json` taken out: `json`).
pub fn run(args: &[String], json: bool) -> i32 {
    let rest = args.get(2..).unwrap_or_default();
    let (noun, verb) = (args.first().map(String::as_str).unwrap_or_default(), args.get(1).map(String::as_str).unwrap_or_default());
    let Some(t) = takes(noun, verb) else { return usage() };
    // (A command's own words, after `--`, are its own.)
    let head = rest.iter().position(|a| a == "--").map_or(rest, |pos| &rest[..pos]);
    // (A lock's --places is said as what it is.)
    if (noun, verb) == ("lock", "exec") && has(head, "--places") {
        eprintln!("error: a lock is held by one at a time (--places is a slot's)");
        return 2;
    }
    if let Err(code) = check(noun, verb, &t, head) {
        return code;
    }
    match (args.first().map(String::as_str), args.get(1).map(String::as_str)) {
        (Some("slot"), Some("exec")) => hold_exec(HoldKind::Slot, rest),
        (Some("lock"), Some("exec")) => hold_exec(HoldKind::Lock, rest),
        (Some("slot"), Some("list")) => answered(Request::SlotList, json, print_slots),
        (Some("lock"), Some("list")) => answered(Request::LockList, json, print_locks),
        (Some("slot"), Some("set")) => slot_set(rest, json),
        (Some("job"), Some("run")) => job_run(rest, json),
        (Some("job"), Some("wait")) => job_wait(rest, json),
        (Some("job"), Some("show")) => match words(rest).first() {
            Some(id) => answered(Request::JobShow { job_id: id.clone() }, json, print_job),
            None => usage(),
        },
        (Some("job"), Some("rerun")) => match words(rest).first() {
            Some(id) => answered(Request::JobRerun { job_id: id.clone() }, json, print_job),
            None => usage(),
        },
        (Some("job"), Some("log")) => job_log(rest),
        (Some("job"), Some("input")) => job_input(rest, json),
        (Some("job"), Some("list")) => job_list(rest, json),
        (Some("job"), Some(verb @ ("archive" | "unarchive"))) => job_archive(rest, verb == "archive", json),
        (Some("job"), Some("cancel")) => match words(rest).first() {
            Some(id) => answered(Request::JobCancel { job_id: id.clone() }, json, |d| match d {
                // (Ended before it was asked: how, and nothing kept of the ask.)
                ResponseData::Job(job) if !matches!(job.status, JobStatus::Queued | JobStatus::Running) => {
                    println!("job {} [{}] already ended: {}", job.job_id, job.name, olo_armada_core::jobs::how_it_ended(job));
                }
                _ => println!("cancelled (its end is told as any job's: oa job wait to see it)"),
            }),
            None => usage(),
        },
        _ => usage(),
    }
}

fn usage() -> i32 {
    eprintln!("{USAGE}");
    2
}

/// The flags that take a value.
const VALUED: &[&str] = &["--places", "--timeout", "--tree", "--slot", "--lock", "--cwd", "--out", "--tail", "--last"];

/// The words of `args` that are no flag nor a flag's value.
fn words(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if VALUED.contains(&a.as_str()) {
            it.next();
        } else if !a.starts_with("--") {
            out.push(a.clone());
        }
    }
    out
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// A number a flag gives, or none; refused in the words `oa` says of every verb's number
/// ([`crate::cli::number`]: a word, a negative, one too large, the flag given twice), exit 2.
fn number<T: std::str::FromStr>(args: &[String], name: &str) -> Result<Option<T>, i32> {
    crate::cli::number(args, name).map_err(|why| {
        eprintln!("error: {why}");
        2
    })
}

/// The socket `oa` asks.
fn socket() -> PathBuf {
    default_socket_path()
}

fn caller() -> CallerContext {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let handle = std::env::var("USER").unwrap_or_else(|_| format!("uid-{uid}"));
    CallerContext {
        user: Some(UserIdentity { handle: handle.clone(), email: String::new(), display_name: handle, auth_level: AuthLevel::LocalPeer { uid } }),
        harness_session_id: std::env::var(ENV_SESSION).ok().filter(|s| !s.is_empty()),
        agent_hint: std::env::var(ENV_AGENT).ok().filter(|s| !s.is_empty()),
        tree_hint: std::env::var(ENV_TREE).ok().filter(|s| !s.is_empty()),
        pid: Some(std::process::id()),
        ..Default::default()
    }
}

/// `request` asked, its answer read for as long as `wait`.
fn call(request: Request, wait: Duration) -> Result<RpcReply, String> {
    unix_rpc_within(&socket(), &RpcEnvelope { id: 1, caller: caller(), request }, WIRE_LEVEL, wait)
}

/// `request` asked and its answer printed: as JSON where `json`, else as `print` says it.
fn answered(request: Request, json: bool, print: impl FnOnce(&ResponseData)) -> i32 {
    match call(request, Duration::from_secs(130)) {
        Ok(reply) if json => {
            println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
            i32::from(!reply.ok)
        }
        Ok(reply) if !reply.ok => {
            eprintln!("error ({}): {}", reply.error_code.as_deref().unwrap_or("error"), reply.error.as_deref().unwrap_or("unknown error"));
            1
        }
        Ok(reply) => {
            if let Some(data) = &reply.data {
                print(data);
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

// ---- Slots and locks held round a command ----

/// How asking for a hold came out.
enum Asked {
    Held { conn: UnixStream, kept: bool },
    Refused(String),
    TimedOut(String),
    /// A daemon from before holds on a connection.
    Older,
    /// Its connection closed after the daemon had answered it was waiting: the daemon went
    /// (updated in place, or stopped) while it waited its turn.
    Closed,
    Unreachable(String),
}

/// `oa slot exec NAME [--places N] [--timeout S] -- CMD...` and `oa lock exec NAME
/// [--timeout S] -- CMD...`: the command run here, in the foreground, once its places (or the
/// lock) are had, holding them till it ends. Its exit code is the command's (128 and the
/// signal where one ended it); 124 where they weren't had in time, 1 where refused.
///
/// What it holds is its connection's: however this process ends (its command done, Ctrl-C,
/// a timeout's SIGKILL), they are given back at once, and its command, if still running, is
/// sent SIGTERM (itself: not what it started, nor a program that changed user, as `sudo`
/// does, for whom the kernel drops it). Ctrl-C and Ctrl-\ reach the command from the terminal
/// itself, and a hang-up likewise; each of them sent to `oa` by a process, and SIGTERM, is
/// passed on to it. Where its connection to the daemon closes while it holds (an update in
/// place, a stop), the command goes on and `oa` asks the daemon for its places again, said
/// once; and where it closes as `oa` waits its turn, `oa` asks again, in turn, within its
/// `--timeout`.
fn hold_exec(kind: HoldKind, args: &[String]) -> i32 {
    let Some(pos) = args.iter().position(|a| a == "--") else { return usage() };
    let (head, cmd) = (&args[..pos], &args[pos + 1..]);
    let Some(name) = words(head).into_iter().next() else { return usage() };
    if cmd.is_empty() {
        eprintln!("error: missing command after `--`");
        return 2;
    }
    let timeout_secs = match number(head, "--timeout") {
        Ok(t) => t.unwrap_or(3600),
        Err(code) => return code,
    };
    let places = match number(head, "--places") {
        Ok(p) => p.unwrap_or(1),
        Err(code) => return code,
    };
    let sock = socket();
    let what = format!("{} `{name}`", kind.word());
    // (What it runs and where, told to those who see who holds and may read it.)
    let cwd = std::env::current_dir().ok().map(|d| d.display().to_string());
    let mut ask = HoldAsk { kind, name: name.clone(), places, timeout_secs, reclaim: false, command: olo_armada_proto::holds::command_told(cmd), cwd };
    let by = (timeout_secs > 0).then(|| Instant::now() + Duration::from_secs(timeout_secs));
    let mut asked = ask_hold(&sock, &ask, &what);
    if matches!(asked, Asked::Closed) {
        // (The daemon went as it waited its turn: asked again, in turn, within its time.)
        eprintln!("oa: its connection to the daemon closed while it waited for {what} (the daemon updated, or stopped): {what} is asked for again");
        asked = ask_again(&sock, &mut ask, &what, by);
    }
    let conn = match asked {
        Asked::Held { conn, .. } => conn,
        Asked::Refused(why) => {
            eprintln!("oa: {what}: {why}");
            return 1;
        }
        Asked::TimedOut(why) => {
            eprintln!("oa: {why}: `{}` not run", cmd[0]);
            return EXIT_TIMED_OUT;
        }
        Asked::Older if kind == HoldKind::Slot && places == 1 => return older_slot_exec(&sock, &name, timeout_secs, cmd),
        Asked::Older => {
            eprintln!("oa: this daemon is older than `oa {} exec`{}: update it", kind.word(), if places > 1 { " --places" } else { "" });
            return 1;
        }
        Asked::Unreachable(why) => {
            eprintln!("error: {why}");
            return 1;
        }
        Asked::Closed => {
            eprintln!("error: the daemon closed the connection");
            return 1;
        }
    };
    // (Ended with this process however it ends: its places go with it.)
    // SAFETY: getpid has no preconditions.
    let parent = unsafe { libc::getpid() };
    let mut command = std::process::Command::new(&cmd[0]);
    command.args(&cmd[1..]);
    // SAFETY: async-signal-safe calls only, between fork and exec.
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
            if libc::getppid() != parent {
                return Err(std::io::Error::other("oa ended"));
            }
            Ok(())
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("error running `{}`: {e}", cmd[0]);
            return 127;
        }
    };
    pass_signals_to(child.id() as i32);
    ask.reclaim = true;
    std::thread::spawn(move || keep_holding(conn, &sock, ask, &what));
    match child.wait() {
        Ok(status) => exit_code(status),
        Err(e) => {
            eprintln!("error waiting for `{}`: {e}", cmd[0]);
            1
        }
    }
}

/// An exit code as a shell gives it: the program's, or 128 and the signal that ended it.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;
    status.code().or_else(|| status.signal().map(|s| 128 + s)).unwrap_or(1)
}

/// The command `oa` holds for, told what is sent to `oa` alone.
static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn pass_on(signal: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // (What the kernel sends, a terminal's Ctrl-C, Ctrl-\ or hang-up, it sends the command
    // too, one group: not given twice. What a process sent `oa` alone (`kill`, `timeout`:
    // SI_USER, SI_QUEUE, SI_TKILL, all at or below 0) is passed on.)
    // SAFETY: the kernel's siginfo for this signal, read only.
    let by_process = info.is_null() || unsafe { (*info).si_code } <= 0;
    if signal != libc::SIGTERM && !by_process {
        return;
    }
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe { libc::kill(pid, signal) };
    }
}

/// SIGTERM sent to `oa` passed on to `child`; SIGINT, SIGQUIT and SIGHUP passed on where a
/// process sent them, not where a terminal did (it sends the command them too).
fn pass_signals_to(child: i32) {
    CHILD.store(child, Ordering::Relaxed);
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
        // SAFETY: a handler that reads the siginfo and an atomic and calls kill; a zeroed
        // sigaction of ours, its mask emptied.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = pass_on as *const () as libc::sighandler_t;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(signal, &sa, std::ptr::null_mut());
        }
    }
}

/// Asks for `ask` on a connection of its own, saying on stderr while it waits: held (the
/// connection, which holds it), or why not.
fn ask_hold(sock: &Path, ask: &HoldAsk, what: &str) -> Asked {
    let mut conn = match UnixStream::connect(sock) {
        Ok(conn) => conn,
        Err(e) => return Asked::Unreachable(format!("cannot connect to `olo-armadad` at {}: {e}", sock.display())),
    };
    let Ok(json) = serde_json::to_string(ask) else { return Asked::Unreachable("the ask couldn't be written".into()) };
    let Ok(read) = conn.try_clone() else { return Asked::Unreachable("no second handle on the connection".into()) };
    if conn.write_all(format!("{HOLD_HEADER} {json}\n").as_bytes()).is_err() {
        return Asked::Unreachable("the daemon closed the connection".into());
    }
    let mut reader = BufReader::new(read);
    let mut waited = false;
    loop {
        let mut line = String::new();
        match reader.by_ref().take(MAX_HOLD_LINE as u64).read_line(&mut line) {
            Ok(0) | Err(_) if waited => return Asked::Closed,
            Ok(0) | Err(_) => return Asked::Unreachable("the daemon closed the connection".into()),
            Ok(_) => {}
        }
        match serde_json::from_str::<HoldSaid>(&line) {
            Ok(HoldSaid::Waiting { ahead, held_by }) => {
                waited = true;
                let before = match ahead {
                    0 => String::new(),
                    1 => "; 1 asked before it".into(),
                    n => format!("; {n} asked before it"),
                };
                eprintln!("oa: waiting for {what} (held by {}{before})", grouped(&held_by));
            }
            Ok(HoldSaid::Held { kept, .. }) => return Asked::Held { conn, kept },
            Ok(HoldSaid::Refused { why }) => return Asked::Refused(why),
            Ok(HoldSaid::TimedOut { why }) => return Asked::TimedOut(why),
            Err(_) if serde_json::from_str::<RpcReply>(&line).is_ok() => return Asked::Older,
            Err(_) => return Asked::Unreachable(format!("the daemon said what this `oa` doesn't read: {}", line.trim())),
        }
    }
}

/// Holds on: where its connection to the daemon closes (the daemon updated in place, or
/// stopped, while the command runs), asks the daemon there next for the same places, said
/// once, until it has them again ([`ask_again`]); then on. Refused, or not had in its time,
/// it is said once and asked no more: the command goes on without it, as with a daemon too
/// old to hold.
fn keep_holding(mut conn: UnixStream, sock: &Path, mut ask: HoldAsk, what: &str) {
    loop {
        let mut buf = [0u8; 256];
        loop {
            match conn.read(&mut buf) {
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
                Ok(_) => {}
            }
        }
        eprintln!("oa: its connection to the daemon closed while the command held {what} (the daemon updated, or stopped): the command goes on, and {what} is asked for again");
        conn = match ask_again(sock, &mut ask, what, None) {
            Asked::Held { conn, kept } => {
                eprintln!("oa: {what} held again{}", if kept { "" } else { " (its places had gone meanwhile: had again in turn)" });
                conn
            }
            Asked::Older => {
                eprintln!("oa: the daemon there now is an older build, which can't hold {what} for a command: the command goes on without it");
                return;
            }
            Asked::Refused(why) | Asked::TimedOut(why) | Asked::Unreachable(why) => {
                eprintln!("oa: {what} not had again ({why}): the command goes on without it");
                return;
            }
            Asked::Closed => return,
        };
    }
}

/// `ask` asked of the daemon at `sock` again and again until one answers it otherwise than
/// by going: while none does (gone, being updated, or its connection closed again as it
/// waited), at no cost. It asks again as the socket's folder changes (a daemon binds its
/// socket anew), said once if nothing has within a minute, and then waits for that with no
/// limit; where the folder can't be watched (gone, or no inotify left), by the clock, 2 s
/// doubling to a minute, said once. Past `by` it is answered as not had in time, and each
/// ask is given what is left of it.
fn ask_again(sock: &Path, ask: &mut HoldAsk, what: &str, by: Option<Instant>) -> Asked {
    const MOST: Duration = Duration::from_secs(60);
    let folder = sock.parent().unwrap_or(Path::new("/"));
    let mut watch = FolderWatch::new(folder);
    let (mut said, mut pause, mut quiet) = (false, Duration::from_secs(2), Duration::ZERO);
    let nobody = |how: &str| eprintln!("oa: no daemon answers at {} yet{how}: {what} is asked for again as soon as one does", sock.display());
    loop {
        let left = by.map(|by| by.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return Asked::TimedOut(format!("{what} not had in its time: no daemon answered it again"));
        }
        if let Some(left) = left {
            ask.timeout_secs = left.as_secs().max(1);
        }
        match ask_hold(sock, ask, what) {
            Asked::Unreachable(_) | Asked::Closed => {}
            other => return other,
        }
        let asked = Instant::now();
        // (Woken to say so at a minute, where not said yet, and at its time.)
        let within = [(!said).then_some(MOST), left].into_iter().flatten().min();
        match watch.as_ref().map(|w| w.wait(within)) {
            Some(Watched::Changed) => {}
            Some(Watched::Quiet) => {
                if !said && asked.elapsed() >= MOST {
                    said = true;
                    nobody("");
                }
            }
            Some(Watched::Gone) | None => {
                std::thread::sleep(left.map_or(pause, |left| left.min(pause)));
                quiet += pause;
                pause = (pause * 2).min(MOST);
                if !said && quiet >= MOST {
                    said = true;
                    nobody(&format!(" (its folder {} isn't there to be watched: asked again every minute at most)", folder.display()));
                }
                // (Watched again once the folder is back.)
                watch = FolderWatch::new(folder);
            }
        }
    }
}

/// What a [`FolderWatch`] saw.
enum Watched {
    /// Something was made, moved in or changed there.
    Changed,
    /// Nothing, in the time given.
    Quiet,
    /// The folder itself went (taken away, or moved): nothing more will be seen there.
    Gone,
}

/// An inotify watch on a folder: what is made, moved in or changed there.
struct FolderWatch(OwnedFd);

impl FolderWatch {
    fn new(dir: &Path) -> Option<Self> {
        // SAFETY: a new inotify instance of ours.
        let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: just made, ours alone.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
        let mask = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ATTRIB | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
        // SAFETY: a watch on our instance, of a NUL-ended path.
        let added = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), mask) };
        (added >= 0).then_some(Self(fd))
    }

    /// What is seen within `within` (with no limit where none), its events read.
    fn wait(&self, within: Option<Duration>) -> Watched {
        let mut fd = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = within.map_or(-1, |w| w.as_millis().min(i32::MAX as u128) as i32);
        // SAFETY: one pollfd of ours.
        let n = unsafe { libc::poll(&mut fd, 1, ms) };
        if n == 0 {
            return Watched::Quiet;
        }
        if n < 0 {
            // (A signal passed on meanwhile: looked at again as a change would be.)
            return if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { Watched::Changed } else { Watched::Gone };
        }
        let mut events = [0u8; 4096];
        // SAFETY: into a buffer of ours, of its length.
        let got = unsafe { libc::read(self.0.as_raw_fd(), events.as_mut_ptr().cast(), events.len()) };
        let mut at = 0usize;
        let head = std::mem::size_of::<libc::inotify_event>();
        while got > 0 && at + head <= got as usize {
            // SAFETY: an event the kernel wrote whole at `at`, read unaligned.
            let event: libc::inotify_event = unsafe { std::ptr::read_unaligned(events.as_ptr().add(at).cast()) };
            if event.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                return Watched::Gone;
            }
            at += head + event.len as usize;
        }
        Watched::Changed
    }
}

/// A slot held round a command by a daemon from before holds on a connection: asked for and
/// given back by request, as it was.
fn older_slot_exec(sock: &Path, name: &str, timeout_secs: u64, cmd: &[String]) -> i32 {
    let holder = format!("{}:{}", std::env::var(ENV_AGENT).unwrap_or_else(|_| "cli".into()), std::process::id());
    let caller = CallerContext { pid: Some(std::process::id()), ..Default::default() };
    let waits = Duration::from_secs(if timeout_secs == 0 { 3600 } else { timeout_secs.min(86_400) } + 30);
    let asked = RpcEnvelope { id: 1, caller: caller.clone(), request: Request::SlotAcquire { name: name.to_owned(), holder: holder.clone(), timeout_secs } };
    match unix_rpc_within(sock, &asked, WIRE_LEVEL, waits) {
        Ok(r) if r.ok => {}
        Ok(r) => {
            eprintln!("error acquiring slot `{name}`: {}", r.error.unwrap_or_else(|| "denied".into()));
            return 1;
        }
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    }
    let status = std::process::Command::new(&cmd[0]).args(&cmd[1..]).status();
    let release = RpcEnvelope { id: 2, caller, request: Request::SlotRelease { name: name.to_owned(), holder } };
    let _ = unix_rpc_within(sock, &release, WIRE_LEVEL, Duration::from_secs(130));
    match status {
        Ok(st) => exit_code(st),
        Err(e) => {
            eprintln!("error running `{}`: {e}", cmd[0]);
            127
        }
    }
}

/// Holders, each once, with how many places each holds where more than one.
fn grouped(holders: &[String]) -> String {
    let mut seen: Vec<(&String, usize)> = Vec::new();
    for h in holders {
        match seen.iter_mut().find(|(s, _)| *s == h) {
            Some((_, n)) => *n += 1,
            None => seen.push((h, 1)),
        }
    }
    if seen.is_empty() {
        return "nobody".into();
    }
    seen.iter().map(|(h, n)| if *n > 1 { format!("{h} ×{n}") } else { (*h).clone() }).collect::<Vec<_>>().join(", ")
}

fn print_slots(data: &ResponseData) {
    let ResponseData::Slots(slots) = data else { return };
    for SlotInfo { name, capacity, held_by, queued, holders, waiting } in slots {
        let waits = if queued.is_empty() { String::new() } else { format!("; waiting: {}", grouped(queued)) };
        println!("{name:<20} {}/{capacity} held: {}{waits}", held_by.len(), grouped(held_by));
        print_holders(holders, waiting);
    }
}

/// Who holds and who waits, a line each under its slot or lock: who (a job by its id, and
/// its name where this caller's project is the job's; an agent's command by the agent and
/// its process), since when, and what it runs where this caller may read it. Nothing from a
/// daemon older, whose line above says who.
fn print_holders(holders: &[olo_armada_proto::Holder], waiting: &[olo_armada_proto::Holder]) {
    let now = olo_armada_proto::now_ms();
    let line = |h: &olo_armada_proto::Holder, what: String| {
        let who = match &h.job_id {
            Some(id) => format!("job {id}{}{}", h.job_name.as_deref().map(|name| format!(" [{name}]")).unwrap_or_default(), h.who.as_deref().map(|w| format!(" of {w}")).unwrap_or_default()),
            None => {
                let pid = h.holder.rsplit_once(':').map(|(_, pid)| pid).filter(|p| p.bytes().all(|b| b.is_ascii_digit()));
                // ("not a job" by the command, never by its since: "…, not a job since 06:57"
                // read as if it had stopped being one then.)
                format!("{}'s command ({}not a job)", h.who.as_deref().unwrap_or(&h.holder), pid.map(|p| format!("pid {p}, ")).unwrap_or_default())
            }
        };
        let since = h.since.map(|at| format!(", since {} ({} ago)", utc(at), seconds(now - at))).unwrap_or_default();
        let runs = if h.command.is_empty() { String::new() } else { format!(": {}{}", h.command.join(" "), h.cwd.as_deref().map(|c| format!(" (in {c})")).unwrap_or_default()) };
        println!("  {what} {who}{since}{runs}");
    };
    for h in holders {
        line(h, if h.places > 1 { format!("holds {} places:", h.places) } else { "holds:".to_owned() });
    }
    for (n, h) in waiting.iter().enumerate() {
        line(h, format!("waits, {}:", n + 1));
    }
}

fn print_locks(data: &ResponseData) {
    let ResponseData::Locks(locks) = data else { return };
    if locks.is_empty() {
        println!("no lock is held or waited for");
    }
    for lock in locks {
        let waiting = if lock.queued.is_empty() { String::new() } else { format!("; waiting: {}", grouped(&lock.queued)) };
        println!("{:<20} held by {}{waiting}", lock.name, lock.held_by.as_deref().unwrap_or("nobody"));
        print_holders(&lock.holders, &lock.waiting);
    }
}

/// `oa slot set NAME N [--tree TREE]`: the host's slot (a person's), or a tree's own (its
/// lead's too): within the host's of that name where there is one.
fn slot_set(args: &[String], json: bool) -> i32 {
    match slot_set_request(args) {
        Ok(request) => answered(request, json, print_slots),
        Err(why) => {
            eprintln!("error: {why}");
            2
        }
    }
}

/// `oa slot set NAME PLACES [--tree TREE]`'s request, or the words that refuse it here,
/// never sent: a name of another form than every tree may read; a size that is none (but
/// for a tree's own slot, which 0 takes away), too many or no number (one that didn't parse
/// was "missing CAPACITY", and 0 became 1 without a word).
fn slot_set_request(args: &[String]) -> Result<Request, String> {
    let w = words(args);
    let name = w.first().ok_or("usage: oa slot set NAME PLACES [--tree TREE]")?;
    if let Some(why) = olo_armada_proto::slot_name_refused(name) {
        return Err(why);
    }
    let tree = flag(args, "--tree");
    let most = olo_armada_proto::MOST_SLOT_PLACES;
    let given = w.get(1).ok_or("usage: oa slot set NAME PLACES [--tree TREE] (how many at once: choose by the host's processors and memory over what one holder uses)")?;
    let capacity = match given.parse::<u64>() {
        Ok(0) if tree.is_none() => return Err("a slot of no places lets nobody in: give 1 or more (0 takes a tree's own slot away, with `--tree TREE`)".into()),
        Ok(n) if n > u64::from(most) => return Err(format!("{n} places is more than a slot may have ({most}): a place is one heavy thing at once, and past that a slot limits nothing")),
        Ok(n) => n as u32,
        Err(_) => return Err(format!("`{given}` isn't a number of places: give a whole number from {} to {most}", if tree.is_some() { 0 } else { 1 })),
    };
    Ok(match tree {
        Some(tree_id) => Request::SlotConfigureTree { tree_id, name: name.clone(), capacity },
        None => Request::SlotConfigure { name: name.clone(), capacity },
    })
}

// ---- Jobs ----

/// `oa job run TREE NAME [...] -- CMD...`: the job asked for, and where its log is said.
fn job_run(args: &[String], json: bool) -> i32 {
    let Some(pos) = args.iter().position(|a| a == "--") else { return usage() };
    let (head, command) = (&args[..pos], args[pos + 1..].to_vec());
    let w = words(head);
    let (Some(tree_id), Some(name)) = (w.first().cloned(), w.get(1).cloned()) else { return usage() };
    if command.is_empty() {
        eprintln!("error: missing command after `--`");
        return 2;
    }
    // (A folder as this process sees it, whole: the daemon's own is no one's.)
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let cwd = flag(head, "--cwd").map_or_else(|| here.clone(), |d| here.join(d));
    let request = Request::JobRun {
        tree_id,
        name,
        command,
        cwd: cwd.display().to_string(),
        lock_name: flag(head, "--lock"),
        slot_name: flag(head, "--slot"),
        output_path: flag(head, "--out"),
        retry_on_capacity: has(head, "--retry-if-provider-busy") || has(head, "--retry-on-capacity"),
        quiet: has(head, "--quiet"),
        no_tty: has(head, "--no-tty"),
    };
    answered(request, json, |d| {
        let ResponseData::Job(job) = d else { return };
        let waits = [job.lock_name.as_ref().map(|l| format!("lock `{l}`")), job.slot_name.as_ref().map(|s| format!("slot `{s}`"))].into_iter().flatten().collect::<Vec<_>>();
        let waits = if waits.is_empty() { String::new() } else { format!(" (in turn for {})", waits.join(" and ")) };
        // (On a terminal, its file holds the terminal's bytes: `oa job log` is how it is read.)
        match job.output_path.as_deref() {
            _ if job.output_path_bytes.is_some() || job.tty && job.output_path.is_some() => println!("job {0} [{1}] started{waits}; its log: oa job log {0}", job.job_id, job.name),
            log => println!("job {} [{}] started{waits}; its log: {}", job.job_id, job.name, log.unwrap_or("-")),
        }
        println!("  oa job wait {0}    (or watch it: oa job log {0} --follow)", job.job_id);
        if job.tty {
            let file = job.output_path.as_deref().map(|p| format!(" (its file, {p}, holds the terminal's bytes, as a person's pane shows them)")).unwrap_or_default();
            println!("  on a terminal{file}: if it asks, `oa job wait` says so; answer with oa job input {} TEXT", job.job_id);
        }
    })
}

/// `oa job input JOB_ID TEXT | --file F [--no-enter]`, `oa job input JOB_ID --key KEY[,KEY…]`:
/// typed at a running job's terminal as if typed there: TEXT (or the file's bytes, a last
/// line end taken off: an answer that shouldn't be on a command line) and then Enter, unless
/// `--no-enter`; or keys pressed (`enter`, `ctrl-c`, `y`, `up`), after the text where both are
/// given. Never said back.
fn job_input(args: &[String], json: bool) -> i32 {
    let w = words(args);
    let Some(job_id) = w.first().cloned() else { return usage() };
    let mut keys: Vec<String> = flag(args, "--key").map(|k| k.split(',').map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()).collect()).unwrap_or_default();
    let text = match (w.get(1), flag(args, "--file")) {
        (Some(_), Some(_)) => {
            eprintln!("error: `oa job input` types TEXT or a file's bytes (--file), not both");
            return 2;
        }
        (Some(text), None) => Some(text.clone().into_bytes()),
        (None, Some(file)) => match std::fs::read(&file) {
            Ok(mut bytes) => {
                if bytes.ends_with(b"\n") {
                    bytes.pop();
                    if bytes.ends_with(b"\r") {
                        bytes.pop();
                    }
                }
                Some(bytes)
            }
            Err(e) => {
                eprintln!("error: {file} couldn't be read: {e}");
                return 1;
            }
        },
        (None, None) => None,
    };
    if text.is_none() && keys.is_empty() {
        return usage();
    }
    if text.is_some() && keys.is_empty() && !has(args, "--no-enter") {
        keys.push("enter".into());
    }
    let (bytes, pressed) = (text.unwrap_or_default(), keys.join(", "));
    let said = match (bytes.len(), pressed.is_empty()) {
        (0, _) => format!("pressed {pressed}"),
        (n, true) => format!("typed {n} byte{}", if n == 1 { "" } else { "s" }),
        (n, false) => format!("typed {n} byte{} and pressed {pressed}", if n == 1 { "" } else { "s" }),
    };
    answered(Request::JobInput { job_id: job_id.clone(), bytes, keys }, json, |_| println!("{said} at job {job_id}'s terminal"))
}

/// `oa job wait JOB_ID... [--timeout S]`: each job waited for in turn, how each ended said;
/// the exit code is the first not 0 of theirs (124: still running when the time was up;
/// 125: cancelled; 123: it may be waiting at its terminal for an answer, said at once; 1:
/// couldn't start, or how it ended isn't known).
fn job_wait(args: &[String], json: bool) -> i32 {
    let ids = words(args);
    if ids.is_empty() {
        return usage();
    }
    let timeout = match number::<u64>(args, "--timeout") {
        Ok(t) => t.unwrap_or(1800).max(1),
        Err(code) => return code,
    };
    let until = Instant::now() + Duration::from_secs(timeout);
    let mut code = 0;
    for id in ids {
        let reply = match ask_job_wait(&id, until) {
            Ok(reply) => reply,
            Err(e) => {
                eprintln!("error: {e}");
                code = if code == 0 { 1 } else { code };
                continue;
            }
        };
        if json {
            println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
        }
        let this = match (&reply.ok, &reply.data) {
            (true, Some(ResponseData::Job(job))) => {
                let (this, words) = how_it_stands(job, timeout);
                if !json {
                    let log = match job.output_path.as_deref() {
                        _ if job.output_path_bytes.is_some() || job.tty && job.output_path.is_some() => format!("; its log: oa job log {}", job.job_id),
                        Some(p) => format!("; its log: {p}"),
                        None => String::new(),
                    };
                    println!("job {} [{}] {words}{log}", job.job_id, job.name);
                }
                this
            }
            _ => {
                if !json {
                    eprintln!("error ({}): {}", reply.error_code.as_deref().unwrap_or("error"), reply.error.as_deref().unwrap_or("unknown error"));
                }
                if reply.error_code.as_deref() == Some("wait_timeout") { EXIT_TIMED_OUT } else { 1 }
            }
        };
        if code == 0 {
            code = this;
        }
    }
    code
}

/// The new daemon inherits the listening socket. Ask it again on disconnect,
/// even when nothing changes in its folder. If the socket went away too,
/// watch for the next bind, starting before the connect to avoid missing it.
fn ask_job_wait(id: &str, until: Instant) -> Result<RpcReply, String> {
    use std::io::ErrorKind;
    let sock = socket();
    let folder = sock.parent().unwrap_or(Path::new("/"));
    let timed_out = || RpcReply::err(1, "wait_timeout", format!("Timed out waiting for job `{id}`. Check it with `oa job show {id}`."));
    let mut went = false;
    loop {
        // An earlier job can use the whole wait. Ask once for each id
        // anyway so the caller still learns how a finished job ended.
        if went && Instant::now() >= until {
            return Ok(timed_out());
        }
        let watch = if went { FolderWatch::new(folder) } else { None };
        match UnixStream::connect(&sock) {
            Err(_) if Instant::now() >= until => return Ok(timed_out()),
            Err(e) if !went => return Err(connect_failed(&sock, &e)),
            Err(_) => {
                let left = until.saturating_duration_since(Instant::now());
                if !matches!(watch.map(|w| w.wait(Some(left))), Some(Watched::Changed | Watched::Quiet)) {
                    std::thread::sleep(left.min(Duration::from_secs(2)));
                }
            }
            Ok(stream) => {
                let left = until.saturating_duration_since(Instant::now());
                if went && left.is_zero() {
                    return Ok(timed_out());
                }
                let timeout_secs = (left.as_secs() + u64::from(left.subsec_nanos() != 0)).max(1);
                let asked = RpcEnvelope { id: 1, caller: caller(), request: Request::JobWait { job_id: id.to_owned(), timeout_secs } };
                // A reconnect can queue on a listener before the new daemon
                // starts reading. That time counts against the original wait.
                let read_for = if went { left } else { left + Duration::from_secs(30) };
                let err = match job_wait_on(stream, &asked, read_for) {
                    Ok(reply) => return Ok(reply),
                    Err(e) => e,
                };
                match err.kind() {
                    ErrorKind::TimedOut | ErrorKind::WouldBlock => return Ok(timed_out()),
                    ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => {}
                    _ => return Err(err.to_string()),
                }
                if !went {
                    went = true;
                    eprintln!("oa: its connection to the daemon closed while it waited for job {id} (the daemon updated, or stopped): asked again as soon as a daemon answers");
                } else {
                    // A listener that keeps dropping requests mustn't spin the client.
                    std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_secs(2)));
                }
            }
        }
    }
}

/// Keep a read timeout distinct from a connection lost before the reply.
fn job_wait_on(mut stream: UnixStream, asked: &RpcEnvelope, wait: Duration) -> std::io::Result<RpcReply> {
    stream.set_read_timeout(Some(wait))?;
    let mut line = asked.line_at(WIRE_LEVEL).map_err(std::io::Error::other)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    if !reply.ends_with('\n') {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    serde_json::from_str(&reply).map_err(|e| std::io::Error::other(format!("invalid reply from daemon: {e}")))
}

/// A job's exit code for `oa job wait`, and how it stands in words.
fn how_it_stands(job: &JobRecord, waited: u64) -> (i32, String) {
    match job.status {
        JobStatus::Queued => (EXIT_TIMED_OUT, format!("is still waiting its turn after {waited} s")),
        JobStatus::Running if job.asking => (
            EXIT_ASKING,
            format!("may be waiting at its terminal for an answer: answer it with `oa job input {0} TEXT` (`--key ctrl-c` to interrupt it), or cancel it: `oa job cancel {0}`", job.job_id),
        ),
        JobStatus::Running => (EXIT_TIMED_OUT, format!("is still running after {waited} s")),
        JobStatus::Succeeded => (0, olo_armada_core::jobs::how_it_ended(job)),
        JobStatus::Cancelled => (EXIT_CANCELLED, olo_armada_core::jobs::how_it_ended(job)),
        JobStatus::Failed => {
            let code = match (job.start_error.is_some() || job.end_unknown.is_some(), job.exit_code) {
                (false, Some(c)) if (1..=255).contains(&c) => c,
                _ => 1,
            };
            (code, olo_armada_core::jobs::how_it_ended(job))
        }
    }
}

fn print_job(data: &ResponseData) {
    let ResponseData::Job(job) = data else { return };
    let (_, words) = how_it_stands(job, 0);
    let words = match job.status {
        JobStatus::Queued => "is waiting its turn".to_owned(),
        JobStatus::Running if job.asking => format!("is running, and may be waiting at its terminal for an answer (oa job input {} TEXT)", job.job_id),
        JobStatus::Running => "is running".to_owned(),
        _ => words,
    };
    println!("job {} [{}] {words}", job.job_id, job.name);
    println!("  tree: {}, asked by {}", job.tree_id, job.requested_by.as_deref().unwrap_or("-"));
    if job.command.is_empty() {
        println!("  its command, folder and log: for the agent that asked for it, those above that agent, and its tree's lead");
    } else {
        println!("  command: {}", job.command.join(" "));
        println!("  folder: {}", job.cwd);
        match job.output_path.as_deref() {
            None if job.output_path_bytes.is_some() => println!("  log: oa job log {}", job.job_id),
            Some(log) if job.tty => println!("  log: {log} (its terminal's bytes: oa job log {} gives its words)", job.job_id),
            log => println!("  log: {}", log.unwrap_or("-")),
        }
    }
    let held = [job.lock_name.as_ref().map(|l| format!("lock `{l}`")), job.slot_name.as_ref().map(|s| format!("slot `{s}`"))].into_iter().flatten().collect::<Vec<_>>();
    if !held.is_empty() {
        println!("  holds: {}", held.join(", "));
    }
    let took = match (job.started_at, job.finished_at) {
        (Some(a), Some(b)) => format!(", took {}", seconds(b - a)),
        (Some(a), None) => format!(", running for {}", seconds(olo_armada_proto::now_ms() - a)),
        _ => String::new(),
    };
    println!("  asked {}{}{took}", utc(job.created_at), job.started_at.map(|s| format!(", started {}", utc(s))).unwrap_or_default());
    if job.retries > 0 {
        println!("  run again {} time{} (a model provider had no room)", job.retries, if job.retries == 1 { "" } else { "s" });
    }
    if let Some(of) = job.rerun_of.as_deref() {
        println!("  job {of} run again, by {}", job.rerun_by.as_deref().unwrap_or("a person"));
    }
    if let Some(last) = job.summary.as_deref().filter(|s| !s.is_empty()) {
        println!("  last lines: {last}");
    }
    if let Some(at) = job.archived_at {
        println!("  archived {} by {} (oa job unarchive {} puts it back)", utc(at), job.archived_by.as_deref().unwrap_or("-"), job.job_id);
    }
}

fn seconds(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s < 60 { format!("{s} s") } else if s < 3600 { format!("{} min {} s", s / 60, s % 60) } else { format!("{} h {} min", s / 3600, (s % 3600) / 60) }
}

/// A time as `YYYY-MM-DD HH:MM:SS UTC`.
fn utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // (Days to a civil date: Howard Hinnant's algorithm.)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// `oa job list TREE [--running] [--last N] [--archived | --all]`: newest first; those not
/// archived, the archived alone, or both.
fn job_list(args: &[String], json: bool) -> i32 {
    let Some(tree_id) = words(args).into_iter().next() else { return usage() };
    let last = match number::<usize>(args, "--last") {
        Ok(n) => n,
        Err(code) => return code,
    };
    let running = has(args, "--running");
    let listed = match (has(args, "--archived"), has(args, "--all")) {
        (true, true) => {
            eprintln!("error: `oa job list` takes --archived (the archived alone) or --all (both), not both");
            return 2;
        }
        (true, false) => JobsListed::Archived,
        (false, true) => JobsListed::Both,
        (false, false) => JobsListed::NotArchived,
    };
    // (An older daemon reads no `listed`: it would list every job as if none were archived.)
    if listed != JobsListed::NotArchived
        && let Some(code) = older_than_archive("nothing was listed")
    {
        return code;
    }
    let reply = match call(Request::JobList { tree_id, listed }, Duration::from_secs(130)) {
        Ok(reply) => reply,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut reply = reply;
    let Some(ResponseData::Jobs(mut jobs)) = reply.data.take().filter(|_| reply.ok) else {
        if json {
            println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
        } else {
            eprintln!("error ({}): {}", reply.error_code.as_deref().unwrap_or("error"), reply.error.as_deref().unwrap_or("unknown error"));
        }
        return 1;
    };
    if running {
        jobs.retain(|j| matches!(j.status, JobStatus::Queued | JobStatus::Running));
    }
    if let Some(n) = last {
        jobs.truncate(n);
    }
    // (`--json`: the daemon's whole answer, as every `oa … --json` gives it, its jobs the
    // ones chosen.)
    if json {
        reply.data = Some(ResponseData::Jobs(jobs));
        println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
        return 0;
    }
    if jobs.is_empty() {
        let archived = if listed == JobsListed::Archived { " archived" } else { "" };
        println!("no{archived} jobs{}", if running { " running or waiting" } else { "" });
    }
    // (Where the listing holds as many jobs of a kind as the daemon gives (the newest, with
    // every one not ended), older ones may be there and not listed: said, as 200 rows alone
    // read as all there were.)
    let of_kind = |archived: bool| jobs.iter().filter(|j| j.archived_at.is_some() == archived).count();
    let capped = !running && last.is_none() && (of_kind(false) >= olo_armada_proto::JOBS_LISTED || of_kind(true) >= olo_armada_proto::JOBS_LISTED);
    for j in jobs {
        let stands = match j.status {
            JobStatus::Queued => "waiting".to_owned(),
            JobStatus::Running => "running".to_owned(),
            JobStatus::Succeeded => "succeeded".to_owned(),
            JobStatus::Cancelled => "cancelled".to_owned(),
            JobStatus::Failed => j.exit_code.map_or_else(|| "failed".to_owned(), |c| format!("failed ({c})")),
        };
        let holds = [j.lock_name.as_ref().map(|l| format!("lock={l}")), j.slot_name.as_ref().map(|s| format!("slot={s}"))].into_iter().flatten().collect::<Vec<_>>().join(" ");
        let archived = if j.archived_at.is_some() && listed == JobsListed::Both { " archived" } else { "" };
        println!("{} {:<18} {:<12} by {:<14} {holds}{archived}", j.job_id, j.name, stands, j.requested_by.as_deref().unwrap_or("-"));
    }
    if capped {
        println!("(the newest {} jobs are listed, and every one still running; older ones are kept till retention removes them, and `oa job show JOB_ID` reads one)", olo_armada_proto::JOBS_LISTED);
    }
    0
}

/// Where this host's daemon is older than archiving jobs, said, and the code to exit with
/// (`nothing`: what wasn't done); none where it archives, or couldn't be asked (its own
/// request says why).
fn older_than_archive(nothing: &str) -> Option<i32> {
    match call(Request::DaemonStatus, Duration::from_secs(30)).map(|r| r.data) {
        Ok(Some(ResponseData::DaemonStatus(status))) if !status.job_archive => {
            eprintln!("error: olo-armadad here is older than archiving jobs (`oa status` says its version): update Olo on this host. {}{}", nothing[..1].to_uppercase(), &nothing[1..]);
            Some(1)
        }
        _ => None,
    }
}

/// `oa job archive JOB_ID...`, `oa job archive --ended TREE` and `oa job unarchive
/// JOB_ID...` (`archived` false): each said as it is now.
fn job_archive(args: &[String], archived: bool, json: bool) -> i32 {
    let ids = words(args);
    let ended = has(args, "--ended");
    let request = match (ended, ids.as_slice()) {
        (true, [tree]) => Request::JobArchiveEnded { tree_id: tree.clone() },
        (true, _) => {
            eprintln!("error: `oa job archive --ended` takes one project: oa job archive --ended TREE");
            return 2;
        }
        (false, _) => Request::JobArchive { job_ids: ids, archived },
    };
    let did = if archived { "archived" } else { "put back" };
    if let Some(code) = older_than_archive(&format!("nothing was {did}")) {
        return code;
    }
    answered(request, json, |data| {
        let ResponseData::Jobs(jobs) = data else { return };
        if jobs.is_empty() {
            println!("no ended job to archive (oa job list TREE --archived lists those archived)");
        }
        for j in jobs {
            println!("{did} {} [{}]", j.job_id, j.name);
        }
    })
}

/// `oa job log JOB_ID [--tail N] [--follow] [--raw]`: its words (a terminal's escapes taken
/// out, unless `--raw`); following, until the job ends, whose exit code it then exits with,
/// as `oa job wait` would.
fn job_log(args: &[String]) -> i32 {
    let Some(job_id) = words(args).into_iter().next() else { return usage() };
    let tail_lines = match number::<u32>(args, "--tail") {
        Ok(n) => n,
        Err(code) => return code,
    };
    let ask = JobLogAsk { job_id, tail_lines, follow: has(args, "--follow"), resume: None };
    read_job_log(ask, has(args, "--raw")).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        1
    })
}

/// A close can mean the job ended or the daemon updated. Ask for the
/// remaining bytes until the reply itself says the job has ended. This
/// also catches output written between the close and the next request.
fn read_job_log(mut ask: JobLogAsk, raw: bool) -> std::io::Result<i32> {
    use std::io::{Error, ErrorKind};
    let sock = socket();
    let mut strip = olo_armada_proto::job_log::Stripper::default();
    let mut out = std::io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    let mut next = None;
    let mut told = false;
    let mut stalled = false;
    loop {
        let (said, mut reader) = open_job_log(&sock, &ask, next.is_some(), &mut told)?;
        let job = said.job.ok_or_else(|| Error::other(format!("the daemon gave no record for job `{}`.", ask.job_id)))?;
        let running = matches!(job.status, JobStatus::Queued | JobStatus::Running);
        if next.is_some() && running && !told {
            eprintln!("oa: the connection closed. Following job {} again.", ask.job_id);
            told = true;
        }
        let mut at = said.from;
        let wanted = next.unwrap_or(at);
        if at > wanted || next.is_some() && said.end.is_some_and(|end| end.offset < wanted) {
            return Err(Error::other(format!("the log for job `{0}` changed. Check it with `oa job log {0}`.", ask.job_id)));
        }
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if ask.follow && matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => break,
                Err(e) => return Err(e),
            };
            // A daemon that predates resume sends the whole file. Count raw
            // bytes before stripping escapes, including an unfinished line.
            let skip = wanted.saturating_sub(at).min(n as u64) as usize;
            at += n as u64;
            if skip == n {
                continue;
            }
            let written = if raw { out.write_all(&buf[skip..n]) } else { out.write_all(&strip.feed(&buf[skip..n])) };
            if written.and_then(|()| out.flush()).is_err() {
                return Ok(1);
            }
        }
        if !ask.follow || (!running && said.end.is_none_or(|end| at >= end.offset)) {
            if at < wanted {
                return Err(Error::other(format!("the log for job `{0}` is shorter now. Check it with `oa job log {0}`.", ask.job_id)));
            }
            if !raw && out.write_all(&strip.finish()).and_then(|()| out.flush()).is_err() {
                return Ok(1);
            }
            if !ask.follow {
                return Ok(0);
            }
            let (code, words) = how_it_stands(&job, 0);
            eprintln!("oa: job {} [{}] {words}", job.job_id, job.name);
            return Ok(code);
        }
        // A listener that accepts and drops the same request repeatedly
        // must not spin the client.
        if stalled && at <= wanted {
            std::thread::sleep(Duration::from_secs(2));
        }
        stalled = next.is_some() && at <= wanted;
        let offset = at.max(wanted);
        next = Some(offset);
        ask.tail_lines = None;
        ask.resume = said.end.map(|end| JobLogPosition { offset, ..end });
    }
}

/// The listener normally survives exec. Watch its folder only while
/// reconnecting, in case the next build needs to bind it again.
fn open_job_log(sock: &Path, ask: &JobLogAsk, reconnect: bool, told: &mut bool) -> std::io::Result<(JobLogSaid, BufReader<UnixStream>)> {
    use std::io::{Error, ErrorKind};
    let line = format!("{JOB_LOG_HEADER} {}\n", serde_json::to_string(ask)?);
    let mut retry = reconnect;
    loop {
        let watch = if retry { sock.parent().and_then(FolderWatch::new) } else { None };
        let conn = match UnixStream::connect(sock) {
            Ok(conn) => conn,
            Err(e) if retry && matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
                let pause = Duration::from_secs(2);
                if !matches!(watch.map(|w| w.wait(Some(pause))), Some(Watched::Changed | Watched::Quiet)) {
                    std::thread::sleep(pause);
                }
                continue;
            }
            Err(e) => return Err(Error::other(connect_failed(sock, &e))),
        };
        let mut first = String::new();
        conn.set_read_timeout(Some(Duration::from_secs(75)))?;
        let mut reader = BufReader::new(conn);
        let result = reader.get_mut().write_all(line.as_bytes()).and_then(|()| reader.by_ref().take(1 << 20).read_line(&mut first));
        match result {
            Ok(_) if first.ends_with('\n') => reader.get_ref().set_read_timeout(None)?,
            Ok(_) if first.len() == 1 << 20 => return Err(Error::other("the daemon's job log header is too long")),
            Err(e) if !matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => return Err(e),
            _ if ask.follow => {
                if !*told {
                    eprintln!("oa: the daemon closed the connection. Trying again.");
                    *told = true;
                }
                if retry {
                    std::thread::sleep(Duration::from_secs(2));
                }
                retry = true;
                continue;
            }
            _ => return Err(Error::other("the daemon closed the connection")),
        }
        match serde_json::from_str::<JobLogSaid>(&first) {
            Ok(JobLogSaid { refused: Some(why), .. }) => return Err(Error::other(why)),
            Ok(said) if said.job.as_ref().is_some_and(|j| j.job_id == ask.job_id) => return Ok((said, reader)),
            _ if serde_json::from_str::<RpcReply>(&first).is_ok() => return Err(Error::other("this daemon is older than `oa job log`: update it")),
            _ => return Err(Error::other(format!("the daemon gave no log for job `{}`. Check the host and job id.", ask.job_id))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `oa slot set NAME PLACES`: a size that is none, too many or no number, or a name of
    /// another form, is refused here in words naming it, never sent (a word was "missing
    /// CAPACITY", and 0 became 1). A tree's own slot takes 0, which takes it away.
    #[test]
    fn a_slots_size_is_a_number_of_places() {
        let set = |rest: &[&str]| slot_set_request(&rest.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        match set(&["build", "32"]) {
            Ok(Request::SlotConfigure { name, capacity }) => assert_eq!((name.as_str(), capacity), ("build", 32)),
            other => panic!("{other:?}"),
        }
        for (given, said) in [("abc", "`abc` isn't a number"), ("-1", "`-1` isn't a number"), ("0", "no places"), ("1001", "more than a slot may have"), ("99999999999", "more than a slot may have")] {
            let refused = set(&["build", given]).expect_err(given);
            assert!(refused.contains(said), "{given}: {refused}");
        }
        // (A name every tree would read: of its form, or refused here.)
        for name in ["gpu box", "gpu\nstop"] {
            let refused = set(&[name, "2"]).expect_err(name);
            assert!(refused.contains("a slot's name is"), "{name:?}: {refused}");
        }
        match set(&["build", "0", "--tree", "site"]) {
            Ok(Request::SlotConfigureTree { tree_id, name, capacity }) => assert_eq!((tree_id.as_str(), name.as_str(), capacity), ("site", "build", 0)),
            other => panic!("{other:?}"),
        }
    }
}
