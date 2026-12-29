//! One sample at a time, on the worker of the window the person approved.

use std::{
    cmp::Reverse,
    collections::HashMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use olo_kit::{WindowHandle, widgets::Alert};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Serialize;

use super::{Cancellation, Choices, PendingPermission};

const READ: &str = "activity:snapshot";
const READ_LABEL: &str = "CPU, memory and process readings";
const INTERVAL: Duration = Duration::from_millis(200);
const MAX_ROWS: usize = 512;
const MAX_PROCESSES: usize = 4096;
const MAX_ENTRIES: usize = 16384;
const UNAVAILABLE: &str = "Couldn’t read CPU or memory use.";

#[derive(Default)]
pub(super) struct Samples {
    approved: Option<u64>,
    previous: Option<Reading>,
}

#[derive(Serialize, Default)]
struct Snapshot {
    cpu: u64,
    memory: u64,
    total: u64,
    rows: Vec<Row>,
    partial: bool,
    error: &'static str,
    cancelled: bool,
}

#[derive(Serialize)]
struct Row {
    pid: u32,
    name: String,
    cpu: u64,
    memory: u64,
}

struct Reading {
    at: Instant,
    cpu: Cpu,
    // The start tick distinguishes two uses of the same PID.
    ticks: HashMap<(u32, u64), u64>,
}

#[derive(Clone, Copy)]
struct Cpu {
    total: u64,
    busy: u64,
}

struct Process {
    name: String,
    started: u64,
    ticks: u64,
    memory: u64,
}

impl Cancellation {
    // The worker is waiting for this alert and cannot handle a queued
    // refresh. A different permission must leave the question alone.
    pub(crate) fn activity_access_changed(&self, access: &olo_kit::app_access::RememberedAccess) {
        if let Ok(slot) = self.permission.lock()
            && let Some(PendingPermission { handle, activity_epoch: Some(epoch) }) = slot.as_ref()
            && (access.epoch(READ) != *epoch || access.allows(READ))
        {
            handle.close();
        }
    }
}

// Closing the otalk window closes its permission question or countdown.
pub(super) struct Prompt<'a> {
    cancel: &'a Cancellation,
    pub handle: WindowHandle<Alert>,
    pub reply: mpsc::Receiver<Option<usize>>,
}

impl<'a> Prompt<'a> {
    pub fn open(cancel: &'a Cancellation, title: &str, icon: &str, message: &str, buttons: &[&str], activity_epoch: Option<u64>) -> Result<Self, &'static str> {
        let pending = || cancel.permission.lock().map_err(|_| "The permission window closed.");
        if cancel.stop.load(Ordering::Acquire) || pending()?.is_some() {
            return Err("Another question is still open.");
        }
        let parent = cancel.parent.ok_or("The permission window closed.")?;
        let (send, reply) = mpsc::channel();
        let handle = olo_kit::widgets::alert::open_protected_alert_over(parent, title, icon, message, buttons, move |choice| {
            let _ = send.send(choice);
        });
        // The window looper can cancel while the alert opens.
        let prompt = Self { cancel, handle, reply };
        let mut slot = pending()?;
        if cancel.stop.load(Ordering::Acquire) || slot.is_some() {
            return Err("The permission window closed.");
        }
        *slot = Some(PendingPermission { handle: prompt.handle.clone(), activity_epoch });
        Ok(prompt)
    }
}

impl Drop for Prompt<'_> {
    fn drop(&mut self) {
        self.handle.close();
        if let Ok(mut slot) = self.cancel.permission.lock()
            && slot.as_ref().is_some_and(|p| p.handle.id() == self.handle.id())
        {
            slot.take();
        }
    }
}

pub(super) fn snapshot(choices: &mut Choices) -> Result<String, String> {
    snapshot_at(choices, Path::new("/proc"), std::thread::sleep)
}

pub(crate) fn snapshot_at(choices: &mut Choices, root: &Path, wait: impl FnOnce(Duration)) -> Result<String, String> {
    let cancel = &choices.cancel;
    let access = &choices.remembered;
    let epoch = access.epoch(READ);
    let stopped = || cancel.stop.load(Ordering::Acquire) || cancel.stop_desktop.load(Ordering::Acquire) || access.epoch(READ) != epoch;
    let result = if choices.private {
        Err("Activity is unavailable in a private window.")
    } else if stopped() {
        Ok(Snapshot { cancelled: true, ..Default::default() })
    } else {
        choices.activity.try_lock().map_err(|_| "An activity sample is already in progress.").and_then(|mut samples| {
            if samples.approved != Some(epoch) {
                *samples = Samples::default();
                if !access.allows(READ) {
                    let enabled = access.enabled();
                    let (message, buttons): (String, &[&str]) = if enabled {
                        let question = olo_kit::tr!("“{}” can read CPU and memory use and the names and IDs of your processes.", choices.app);
                        (format!("{}\n\n{}", question, olo_kit::tr!("Always Allow applies to all current and future windows of this app.")), &["Allow in This Window", "Always Allow", "Cancel"])
                    } else {
                        (
                            format!("The otalk app “{}” can read CPU and memory use and the names and IDs of your processes. It can take more readings until you close this window.", choices.app),
                            &["Allow", "Cancel"],
                        )
                    };
                    let prompt = Prompt::open(cancel, "Allow activity readings?", "activity", &message, buttons, enabled.then_some(epoch))?;
                    // Another window may have answered during registration.
                    cancel.activity_access_changed(access);
                    let reply = prompt.reply.recv();
                    drop(prompt);
                    match reply {
                        Ok(Some(0)) => {}
                        // Closing an obsolete alert drops its sender. An
                        // explicit Cancel or tab close still sends a reply.
                        Err(_) if enabled && !stopped() && access.allows(READ) => {}
                        Ok(Some(1)) if enabled && !stopped() => {
                            access.remember_at(READ, READ_LABEL, epoch).map_err(|_| "Couldn’t save this permission.")?;
                        }
                        _ => return Ok(Snapshot { cancelled: true, ..Default::default() }),
                    }
                }
                if stopped() {
                    return Ok(Snapshot { cancelled: true, ..Default::default() });
                }
                choices.used_desktop.store(true, Ordering::Release);
                samples.approved = Some(epoch);
            }
            let sample = samples.read(root, &stopped, wait);
            if stopped() {
                *samples = Samples::default();
            }
            sample
        })
    };
    let report = if stopped() { Snapshot { cancelled: true, ..Default::default() } } else { result.unwrap_or_else(|error| Snapshot { error, ..Default::default() }) };
    serde_json::to_string(&report).map_err(|e| e.to_string())
}

impl Samples {
    fn read(&mut self, root: &Path, stopped: &dyn Fn() -> bool, wait: impl FnOnce(Duration)) -> Result<Snapshot, &'static str> {
        let uid = rustix::process::getuid();
        if self.approved.is_none() || stopped() || uid != rustix::process::geteuid() {
            return Err(UNAVAILABLE);
        }
        let uid = uid.as_raw();
        let before = match self.previous.take() {
            Some(previous) if previous.at.elapsed() <= Duration::from_secs(3) => previous,
            _ => scan(root, uid, stopped, None)?.0,
        };
        // A first reading needs an interval too. No timer runs between requests.
        wait(INTERVAL.saturating_sub(before.at.elapsed()));
        let (now, mut sample) = scan(root, uid, stopped, Some(&before))?;
        let info = prefix(File::open(root.join("meminfo")).map_err(|_| UNAVAILABLE)?, 4096).map_err(|_| UNAVAILABLE)?;
        (sample.total, sample.memory) = memory(&info).ok_or(UNAVAILABLE)?;
        self.previous = Some(now);
        Ok(sample)
    }
}

fn prefix(file: File, limit: u64) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn processor(stat: &str) -> Option<Cpu> {
    // Linux already counts guest time in user and nice.
    let mut fields = stat.lines().next()?.strip_prefix("cpu ")?.split_whitespace();
    let mut total = 0u64;
    let mut idle = 0u64;
    for i in 0..8 {
        let ticks = fields.next()?.parse().ok()?;
        total = total.checked_add(ticks)?;
        if i == 3 || i == 4 {
            idle += ticks;
        }
    }
    Some(Cpu { total, busy: total - idle })
}

fn memory(info: &str) -> Option<(u64, u64)> {
    let kb = |key: &str| info.lines().find_map(|line| line.strip_prefix(key))?.split_whitespace().next()?.parse::<u64>().ok();
    let total = kb("MemTotal:")?;
    let used = total.checked_sub(kb("MemAvailable:")?)?;
    (total > 0).then_some((total / 1024, used / 1024))
}

fn process(stat: &str, pid: u32, page: u64) -> Option<Process> {
    // The kernel's short name may itself contain spaces and parentheses.
    let (number, rest) = stat.split_once(" (")?;
    if number.parse::<u32>().ok()? != pid {
        return None;
    }
    let (comm, rest) = rest.rsplit_once(") ")?;
    let mut fields = rest.split_whitespace();
    // State is field 3. Read utime, stime, starttime and rss (14, 15, 22, 24).
    let ticks = fields.nth(11)?.parse::<u64>().ok()?.checked_add(fields.next()?.parse().ok()?)?;
    let started = fields.nth(6)?.parse().ok()?;
    let pages = fields.nth(1)?.parse::<u64>().ok()?;
    let name: String = comm.chars().filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(32).collect();
    let name = if name.trim().is_empty() { "?".into() } else { name };
    Some(Process { name, ticks, started, memory: pages.checked_mul(page)? / (1024 * 1024) })
}

fn owned(path: &Path, uid: u32, pid: u32, page: u64) -> io::Result<Option<Process>> {
    // Pin the process directory across both reads. Reject setuid processes
    // even if the proc entry belongs to the current account.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let dir = File::from(open(path, flags | OFlags::DIRECTORY, Mode::empty())?);
    if dir.metadata()?.uid() != uid {
        return Ok(None);
    }
    let read = |name: &str| -> io::Result<String> {
        let file = File::from(openat(&dir, name, flags, Mode::empty())?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != uid {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        prefix(file, 4096)
    };
    let status = read("status")?;
    let ids = status.lines().find_map(|line| line.strip_prefix("Uid:")).ok_or(io::ErrorKind::InvalidData)?;
    if !ids.split_whitespace().map(|s| s.parse::<u32>().ok()).eq([Some(uid); 4]) {
        return Ok(None);
    }
    process(&read("stat")?, pid, page).map(Some).ok_or(io::ErrorKind::InvalidData.into())
}

fn percent(ticks: u64, elapsed: u64) -> u64 {
    if elapsed == 0 {
        return 0;
    }
    ((u128::from(ticks.min(elapsed)) * 100 + u128::from(elapsed / 2)) / u128::from(elapsed)) as u64
}

fn scan(root: &Path, uid: u32, stopped: &dyn Fn() -> bool, before: Option<&Reading>) -> Result<(Reading, Snapshot), &'static str> {
    if stopped() {
        return Err(UNAVAILABLE);
    }
    let at = Instant::now();
    let stat = prefix(File::open(root.join("stat")).map_err(|_| UNAVAILABLE)?, 1024).map_err(|_| UNAVAILABLE)?;
    let cpu = processor(&stat).ok_or(UNAVAILABLE)?;
    let mut reading = Reading { at, cpu, ticks: HashMap::new() };
    let mut report = Snapshot::default();
    let elapsed = before.map_or(0, |old| cpu.total.saturating_sub(old.cpu.total));
    if let Some(old) = before {
        if elapsed == 0 {
            return Err(UNAVAILABLE);
        }
        report.cpu = percent(cpu.busy.saturating_sub(old.cpu.busy), elapsed);
    }
    let page = rustix::param::page_size() as u64;
    for (index, entry) in fs::read_dir(root).map_err(|_| UNAVAILABLE)?.enumerate() {
        if stopped() {
            return Err(UNAVAILABLE);
        }
        if index >= MAX_ENTRIES || reading.ticks.len() >= MAX_PROCESSES || at.elapsed() >= Duration::from_secs(1) {
            report.partial = true;
            break;
        }
        let Ok(entry) = entry else {
            report.partial = true;
            continue;
        };
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let p = match owned(&entry.path(), uid, pid, page) {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(e) => {
                report.partial |= e.kind() != io::ErrorKind::NotFound;
                continue;
            }
        };
        let id = (pid, p.started);
        reading.ticks.insert(id, p.ticks);
        if let Some(old) = before {
            let ticks = old.ticks.get(&id).map_or(0, |t| p.ticks.saturating_sub(*t));
            report.rows.push(Row { pid, name: p.name, cpu: percent(ticks, elapsed), memory: p.memory });
        }
    }
    report.rows.sort_unstable_by_key(|p| (Reverse(p.cpu), Reverse(p.memory), p.pid));
    report.partial |= report.rows.len() > MAX_ROWS;
    report.rows.truncate(MAX_ROWS);
    Ok((reading, report))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(pid: u32, ticks: u64, start: u64) -> String {
        format!("{pid} (worker ) #\n2) S 1 2 3 4 5 6 7 8 9 10 {ticks} 5 0 0 0 0 0 0 {start} 0 512 0\n")
    }

    #[test]
    fn ticks_and_memory_use_machine_units() {
        let cpu = processor("cpu  11 2 3 40 10 4 5 6 7 8\ncpu0  1 2").unwrap();
        assert_eq!((cpu.total, cpu.busy), (81, 31));
        assert_eq!(memory("MemTotal: 4096 kB\nMemAvailable: 1024 kB"), Some((4, 3)));
        assert_eq!(memory("MemTotal: 1024 kB\nMemAvailable: 2048 kB"), None);
        let p = process(&stat(321, 10, 50), 321, 16384).unwrap();
        assert_eq!((p.name.as_str(), p.ticks, p.started, p.memory), ("worker ) #2", 15, 50, 8));
        assert!(process(&stat(321, 10, 50), 123, 4096).is_none());
        assert_eq!(percent(2, 3), 67);
        assert_eq!(percent(4, 3), 100);
    }

    #[test]
    fn two_readings_omit_other_accounts_and_distinguish_reused_pids() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o700)).tempdir_in("/var/tmp").unwrap();
        let root = dir.path();
        let uid = rustix::process::getuid().as_raw();
        for pid in 10..=12 {
            let d = root.join(pid.to_string());
            fs::create_dir(&d).unwrap();
            let effective = if pid == 12 { uid ^ 1 } else { uid };
            fs::write(d.join("status"), format!("Uid:\t{uid} {effective} {uid} {uid}\n")).unwrap();
            fs::write(d.join("stat"), stat(pid, 8, 7)).unwrap();
            fs::write(d.join("cmdline"), "private arguments").unwrap();
        }
        fs::write(root.join("stat"), "cpu  20 0 0 80 0 0 0 0").unwrap();
        fs::write(root.join("meminfo"), "MemTotal: 4096 kB\nMemAvailable: 1024 kB").unwrap();
        let access = olo_kit::app_access::RememberedAccess::open(root, "test", "monitor", "example");
        let mut choices = Choices::new(Cancellation::default());
        choices.remembered = access.clone();
        let value = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
        // No parent window can answer. A grant for the native inspector
        // cannot authorize an app to read process names.
        access.remember("activity:live", "Live process monitoring").unwrap();
        let denied = value(snapshot_at(&mut choices, root, |_| panic!("unapproved read")).unwrap());
        assert_eq!(denied["rows"], serde_json::json!([]));
        access.remember(READ, READ_LABEL).unwrap();
        let sample = snapshot_at(&mut choices, root, |_| {
            fs::write(root.join("stat"), "cpu  60 0 0 140 0 0 0 0").unwrap();
            fs::write(root.join("10/stat"), stat(10, 90, 9)).unwrap();
            fs::write(root.join("11/stat"), stat(11, 28, 7)).unwrap();
        })
        .unwrap();
        assert!(!sample.contains("private arguments"));
        let report = value(sample);
        assert_eq!(report["cpu"], 40);
        let rows = report["rows"].as_array().unwrap();
        assert_eq!(rows.iter().map(|r| (r["pid"].as_u64().unwrap(), r["cpu"].as_u64().unwrap())).collect::<Vec<_>>(), [(11, 20), (10, 0)]);

        let interrupted = value(
            snapshot_at(&mut choices, root, |_| {
                fs::write(root.join("stat"), "cpu  90 0 0 210 0 0 0 0").unwrap();
                access.revoke(READ).unwrap();
            })
            .unwrap(),
        );
        assert_eq!(interrupted["cancelled"], true);
        assert_eq!(interrupted["rows"], serde_json::json!([]));
        let denied = value(snapshot_at(&mut choices, root, |_| panic!("revoked read")).unwrap());
        assert!(!denied["error"].as_str().unwrap().is_empty());
        assert_eq!(denied["rows"], serde_json::json!([]));
        assert!(access.allows("activity:live"));
    }

    #[test]
    fn cancelled_and_private_choices_never_request_activity() {
        let mut choices = Choices::new(Cancellation::default()).private(true);
        let value = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
        let denied = value(snapshot(&mut choices).unwrap());
        assert!(!denied["error"].as_str().unwrap().is_empty());
        assert_eq!(denied["rows"], serde_json::json!([]));
        choices.cancel.cancel();
        let mut choices = choices.private(false);
        let stopped = value(snapshot(&mut choices).unwrap());
        assert_eq!(stopped["cancelled"], true);
        assert_eq!(stopped["error"], "");
        assert!(choices.activity.lock().unwrap().approved.is_none());
    }
}
