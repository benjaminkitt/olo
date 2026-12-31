//! What Activity Monitor can do to processes and the system: send a
//! signal, change a process's priority, the cores it may use, its limits
//! and how readily the kernel kills it when memory runs out; set a kernel
//! tunable or a CPU cluster's frequency governor. Done here when this
//! account may, else by the privileged helper (helper.rs), which runs
//! these same functions as root and only for the tunables Olo lists.
//!
//! What a window showed a while ago, or an administrator's password was
//! asked for, may have ended by the time it is done, and another process
//! have its number. So an action names its process by when it started too,
//! and is done to that one or to none (`olo_system::process`).

use std::{io, io::Write as _, path::Path};

use olo_system::process::{Held, Id};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Signal {
        #[serde(flatten)]
        process: Id,
        signal: i32,
    },
    /// Every thread's nice value.
    Nice {
        #[serde(flatten)]
        process: Id,
        nice: i32,
    },
    Affinity {
        #[serde(flatten)]
        process: Id,
        cores: Vec<usize>,
    },
    /// A limit (`details::resource`'s name); None is unlimited.
    Limit {
        #[serde(flatten)]
        process: Id,
        resource: String,
        soft: Option<u64>,
        hard: Option<u64>,
    },
    OomAdjust {
        #[serde(flatten)]
        process: Id,
        value: i32,
    },
    /// One of `sample::TUNABLES`.
    Sysctl {
        name: String,
        value: String,
    },
    /// A cpufreq policy's governor (one it offers).
    Governor {
        policy: usize,
        governor: String,
    },
}

/// Why an action failed, and whether full access would do it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Refusal {
    pub message: String,
    pub needs_access: bool,
}

/// The signals the Signal menu offers: (number, name, what it asks).
pub const SIGNALS: &[(i32, &str, &str)] = &[
    (libc::SIGHUP, "SIGHUP", "Hang Up (reload)"),
    (libc::SIGINT, "SIGINT", "Interrupt"),
    (libc::SIGQUIT, "SIGQUIT", "Quit and Dump Core"),
    (libc::SIGTERM, "SIGTERM", "Terminate"),
    (libc::SIGKILL, "SIGKILL", "Kill"),
    (libc::SIGSTOP, "SIGSTOP", "Pause"),
    (libc::SIGCONT, "SIGCONT", "Continue"),
    (libc::SIGUSR1, "SIGUSR1", "User Signal 1"),
    (libc::SIGUSR2, "SIGUSR2", "User Signal 2"),
];

fn quit() -> Refusal {
    Refusal { message: olo_kit::words::tr("The process has quit.").to_owned(), needs_access: false }
}

/// Takes hold of the process that something (`what`) is about.
pub(crate) fn hold(process: Id, what: &str) -> Result<Held, Refusal> {
    if !process.is_known() {
        // (The number alone is from an Activity Monitor or a supervisor that
        // an upgrade has replaced since. If no process has it, the one meant
        // quit.)
        let free = process.pid > 0 && process.start.is_none() && matches!(olo_protocol::program::started(process.pid), Ok(None));
        let unknown = || Refusal { message: olo_kit::words::tr("The process couldn’t be verified. Reopen Activity Monitor and try again.").to_owned(), needs_access: false };
        return Err(if free { quit() } else { unknown() });
    }
    process.hold().map_err(|e| refusal(what, &e))?.ok_or_else(quit)
}

/// Does what the kernel does by a number alone. It could be another
/// process's from one moment to the next, so that `held` still has it is
/// asked right before.
fn by_number(held: &Held, what: &str, act: impl FnOnce() -> libc::c_int) -> Result<(), Refusal> {
    if !held.has_its_number().map_err(|e| refusal(what, &e))? {
        return Err(quit());
    }
    if act() == 0 { Ok(()) } else { Err(refusal(what, &io::Error::last_os_error())) }
}

/// Does `act` to each thread of `process` (a priority or affinity is per
/// thread), but those that have ended since they were listed. Threads that
/// can't be listed are an error: it wouldn't be done to all of them.
fn each_thread(process: Id, what: &str, act: impl Fn(i32) -> libc::c_int) -> Result<(), Refusal> {
    let held = hold(process, what)?;
    let tasks = Path::new("/proc").join(process.pid.to_string()).join("task");
    let listed = std::fs::read_dir(&tasks).and_then(|threads| threads.collect::<io::Result<Vec<_>>>()).map_err(|e| refusal(what, &e))?;
    for thread in listed.iter().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok()) {
        let ended = || match tasks.join(thread.to_string()).try_exists() {
            Ok(true) => Ok(false),
            Ok(false) if held.has_its_number().map_err(|e| refusal(what, &e))? => Ok(true),
            Ok(false) => Err(quit()),
            Err(e) => Err(refusal(what, &e)),
        };
        // (Asked before too: its number may be another process's thread's by
        // now, and the call would be done to that one and succeed.)
        if ended()? {
            continue;
        }
        let done = by_number(&held, what, || act(thread));
        if done.is_err() && !ended()? {
            return done;
        }
    }
    Ok(())
}

impl Action {
    /// What it does, for an error ("Changing the priority of 1234").
    pub fn describe(&self) -> String {
        match self {
            Action::Signal { process, signal } => {
                let name = SIGNALS.iter().find(|(n, ..)| n == signal).map_or("a signal", |(_, n, _)| *n);
                olo_kit::tr!("Sending {} to process {}", name, process.pid)
            }
            Action::Nice { process, .. } => olo_kit::tr!("Changing the priority of process {}", process.pid),
            Action::Affinity { process, .. } => olo_kit::tr!("Changing the cores process {} may use", process.pid),
            Action::Limit { process, .. } => olo_kit::tr!("Changing a limit of process {}", process.pid),
            Action::OomAdjust { process, .. } => olo_kit::tr!("Changing how process {} fares when memory runs out", process.pid),
            Action::Sysctl { name, .. } => format!("Setting {name}"),
            Action::Governor { .. } => olo_kit::words::tr("Changing the CPU governor").into(),
        }
    }

    pub fn run(&self) -> Result<(), Refusal> {
        let what = self.describe();
        match self {
            Action::Signal { process, signal } => {
                if !hold(*process, &what)?.signal(*signal).map_err(|e| refusal(&what, &e))? {
                    return Err(quit());
                }
            }
            Action::Nice { process, nice } => {
                // SAFETY: setpriority on a thread id.
                each_thread(*process, &what, |tid| unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, (*nice).clamp(-20, 19)) })?;
            }
            Action::Affinity { process, cores } => {
                if cores.is_empty() {
                    return Err(Refusal { message: olo_kit::words::tr("A process needs at least one core.").into(), needs_access: false });
                }
                // SAFETY: a zeroed cpu_set_t is empty; CPU_SET writes within it.
                let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
                for &c in cores.iter().filter(|&&c| c < libc::CPU_SETSIZE as usize) {
                    unsafe { libc::CPU_SET(c, &mut set) };
                }
                // SAFETY: the set is ours, its size given.
                each_thread(*process, &what, |tid| unsafe { libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &set) })?;
            }
            Action::Limit { process, resource, soft, hard } => {
                let Some(r) = crate::details::resource(resource) else {
                    return Err(Refusal { message: olo_kit::tr!("There is no limit “{}”.", resource), needs_access: false });
                };
                let lim = libc::rlimit { rlim_cur: soft.unwrap_or(libc::RLIM_INFINITY), rlim_max: hard.unwrap_or(libc::RLIM_INFINITY) };
                let held = hold(*process, &what)?;
                // SAFETY: prlimit with a limit to set and none to read back.
                by_number(&held, &what, || unsafe { libc::prlimit(process.pid, r, &lim, std::ptr::null_mut()) })?;
            }
            Action::OomAdjust { process, value } => {
                let held = hold(*process, &what)?;
                // (The file is the process's for good once it is open.)
                let file = std::fs::File::options().write(true).open(format!("/proc/{}/oom_score_adj", process.pid));
                let mut file = file.map_err(|e| refusal(&what, &e))?;
                if !held.has_its_number().map_err(|e| refusal(&what, &e))? {
                    return Err(quit());
                }
                file.write_all((*value).clamp(-1000, 1000).to_string().as_bytes()).map_err(|e| refusal(&what, &e))?;
            }
            Action::Sysctl { name, value } => {
                if !crate::sample::TUNABLES.iter().any(|(n, _)| n == name) {
                    return Err(Refusal { message: olo_kit::tr!("Activity Monitor doesn’t change {}.", name), needs_access: false });
                }
                if value.contains(['\n', '\0']) {
                    return Err(Refusal { message: olo_kit::words::tr("That isn’t a value.").into(), needs_access: false });
                }
                std::fs::write(crate::sample::sysctl_path(name), value.trim()).map_err(|e| refusal(&what, &e))?;
            }
            Action::Governor { policy, governor } => {
                let dir = format!("/sys/devices/system/cpu/cpufreq/policy{policy}");
                let offered = std::fs::read_to_string(format!("{dir}/scaling_available_governors")).unwrap_or_default();
                if !offered.split_whitespace().any(|g| g == governor) {
                    return Err(Refusal { message: olo_kit::tr!("The CPU doesn’t offer “{}”.", governor), needs_access: false });
                }
                std::fs::write(format!("{dir}/scaling_governor"), governor).map_err(|e| refusal(&what, &e))?;
            }
        }
        Ok(())
    }
}

fn refusal(what: &str, e: &io::Error) -> Refusal {
    match e.kind() {
        io::ErrorKind::PermissionDenied => Refusal { message: olo_kit::tr!("{} needs full access.", what), needs_access: true },
        io::ErrorKind::NotFound => quit(),
        _ if e.raw_os_error() == Some(libc::ESRCH) => quit(),
        _ => Refusal { message: format!("{what} failed: {e}."), needs_access: false },
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acts_on_a_child() {
        use std::{
            os::unix::process::ExitStatusExt as _,
            process::{Command, Stdio},
            time::Instant,
        };
        let mut child = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        let pid = child.id() as i32;
        let process = Id::now(pid);
        // Lowered from where it starts (ours: cargo, kept long busy, may run
        // niced by Olo's supervisor, and its tests with it).
        // SAFETY: getpriority of ourselves.
        let base = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let low = (base + 5).min(19);
        Action::Nice { process, nice: low }.run().unwrap();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let close = stat.rfind(')').unwrap();
        assert_eq!(stat[close + 1..].split_whitespace().nth(16), Some(low.to_string().as_str()));
        let cpu = olo_system::cores::affinity(pid).unwrap()[0];
        Action::Affinity { process, cores: vec![cpu] }.run().unwrap();
        assert_eq!(crate::details::affinity(pid), Some(vec![cpu]));
        Action::Limit { process, resource: "nofile".into(), soft: Some(64), hard: Some(128) }.run().unwrap();
        // A lower priority can't be raised back without full access.
        let back = Action::Nice { process, nice: base - 5 }.run();
        assert!(back.is_err_and(|r| r.needs_access));
        Action::Signal { process, signal: libc::SIGKILL }.run().unwrap();
        assert_eq!(test_child::wait(&mut child, Instant::now() + olo_kit::lint::HANG_GUARD).signal(), Some(libc::SIGKILL));
        assert!(Action::Signal { process, signal: libc::SIGTERM }.run().is_err_and(|r| !r.needs_access));
    }

    /// A thread ends after its process's threads were listed, and the
    /// process goes on. Its number is another process's thread by the time it
    /// comes up, for all this can tell, so nothing is done to it.
    #[test]
    fn a_thread_that_ended_since_is_passed_over() {
        use std::{
            cell::{Cell, RefCell},
            sync::mpsc,
            time::{Duration, Instant},
        };
        let (end, ends) = mpsc::channel::<()>();
        let (tell, told) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: gettid has no preconditions.
            tell.send(unsafe { libc::gettid() }).unwrap();
            let _ = ends.recv();
        });
        let ended = told.recv().unwrap();
        let (worker, reached) = (Cell::new(Some((end, worker))), RefCell::new(Vec::new()));
        let act = |thread| {
            if let Some((end, worker)) = worker.take() {
                drop(end);
                worker.join().unwrap();
                // (It is listed for a moment after it was joined.)
                let guard = Instant::now() + Duration::from_secs(75);
                while Path::new("/proc/self/task").join(ended.to_string()).exists() {
                    assert!(Instant::now() < guard, "hang guard waiting for the thread to go");
                    std::thread::yield_now();
                }
            }
            reached.borrow_mut().push(thread);
            0
        };
        let me = std::process::id() as i32;
        each_thread(Id::now(me), "", act).unwrap();
        let reached = reached.into_inner();
        assert!(reached.contains(&me) && !reached.contains(&ended), "{ended} had ended: {reached:?}");
    }

    #[test]
    fn only_listed_tunables() {
        let r = Action::Sysctl { name: "kernel.core_pattern".into(), value: "|/tmp/x".into() }.run();
        assert!(r.is_err_and(|r| !r.needs_access));
        let r = Action::Governor { policy: 0, governor: "made-up".into() }.run();
        assert!(r.is_err());
    }
}
