//! Linux accounts the engine family in a single content group when the
//! session delegates memory. The Browser window stays in the desktop group.
//! With no delegation we read our descendants on demand, never all of /proc.

use olo_protocol::browser::MemoryLimits;
use olo_system::session_groups;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process,
    sync::{Arc, Mutex},
};

pub const MIB: u64 = 1024 * 1024;
pub const RECOVERY: u64 = MemoryLimits::RECOVERY_BYTES;
const UI_ALLOWANCE: u64 = MemoryLimits::UI_BYTES;

#[derive(Debug, Clone)]
pub struct Process {
    pub pid: u32,
    pub born: u64,
    pub parent: u32,
    pub name: String,
    pub pss: Option<u64>,
    pub rss: u64,
    pub ticks: u64,
    pub handles: Option<usize>,
}

#[derive(Default, Debug)]
pub struct Usage {
    pub processes: BTreeMap<u32, Process>,
    pub charged: Option<u64>,
    pub peak: Option<u64>,
    pub limit: u64,
    pub page_mib: u32,
    pub psi: bool,
}

impl Usage {
    /// Show PSS only when every member supplied one. RSS is an upper
    /// estimate for admission on kernels that withhold smaps_rollup.
    pub fn pss(&self) -> Option<u64> {
        self.processes.values().map(|p| p.pss).sum()
    }

    pub fn cost(&self) -> u64 {
        if let Some(content) = self.charged {
            let ui = self.processes.get(&process::id()).map_or(UI_ALLOWANCE, |p| p.pss.unwrap_or(p.rss));
            return content.saturating_add(ui);
        }
        self.processes.values().map(|p| p.pss.unwrap_or(p.rss)).sum()
    }
}

fn number(path: &Path, key: &str) -> Option<u64> {
    fs::read_to_string(path.join(key)).ok()?.trim().parse().ok()
}

fn field(lines: &str, key: &str) -> Option<u64> {
    lines.lines().find_map(|s| s.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok())?.checked_mul(1024)
}

fn stat(dir: &Path) -> Option<(u32, u64, u64, String)> {
    let stat = fs::read_to_string(dir.join("stat")).ok()?;
    let (name, data) = stat.rsplit_once(") ")?;
    let mut fields = data.split_ascii_whitespace();
    let parent = fields.nth(1)?.parse().ok()?;
    let user: u64 = fields.nth(9)?.parse().ok()?;
    let kernel: u64 = fields.next()?.parse().ok()?;
    let born = fields.nth(6)?.parse().ok()?;
    Some((parent, born, user.saturating_add(kernel), name.split_once('(')?.1.to_owned()))
}

fn members(cgroup: &Path) -> BTreeSet<u32> {
    fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default().split_ascii_whitespace().filter_map(|p| p.parse().ok()).collect()
}

fn children(dir: &Path) -> Vec<u32> {
    let mut result = Vec::new();
    if let Ok(tasks) = fs::read_dir(dir.join("task")) {
        for task in tasks.flatten() {
            if let Ok(list) = fs::read_to_string(task.path().join("children")) {
                result.extend(list.split_ascii_whitespace().filter_map(|s| s.parse::<u32>().ok()));
            }
        }
    }
    result
}

fn family(group: Option<&Path>, inspect: bool, charged: bool) -> BTreeMap<u32, Process> {
    let mut result = BTreeMap::new();
    let mut queue = VecDeque::from([(process::id(), None)]);
    if let Some(dir) = group {
        queue.extend(members(dir).into_iter().map(|pid| (pid, None)));
    }
    while let Some((pid, expected)) = queue.pop_front() {
        if result.contains_key(&pid) {
            continue;
        }
        let dir = PathBuf::from(format!("/proc/{pid}"));
        let Some((parent, born, ticks, name)) = stat(&dir) else { continue };
        if expected.is_some_and(|p| p != parent) {
            continue;
        }
        // The content group's charge already includes all of its workers.
        // Only the task list needs their individual PSS in that case.
        let rollup = if charged && !inspect && pid != process::id() { String::new() } else { fs::read_to_string(dir.join("smaps_rollup")).unwrap_or_default() };
        let pss = field(&rollup, "Pss:");
        let rss = field(&rollup, "Rss:").or_else(|| field(&fs::read_to_string(dir.join("status")).ok()?, "VmRSS:")).unwrap_or_default();
        let handles = if inspect { fs::read_dir(dir.join("fd")).ok().map(Iterator::count) } else { None };
        let descendants = if group.is_none() { children(&dir) } else { Vec::new() };
        // A short-lived decoder may have exited while we were reading it.
        if stat(&dir).is_none_or(|(p, b, ..)| (parent, born) != (p, b)) {
            continue;
        }
        result.insert(pid, Process { pid, parent, born, name, pss, rss, ticks, handles });
        queue.extend(descendants.into_iter().map(|child| (child, Some(pid))));
    }
    result
}

pub struct Group {
    path: Option<PathBuf>,
    pub limits: MemoryLimits,
    page_limit: Published,
    pub pressure: Option<File>,
    events: Option<File>,
}

/// The limit this copy of Browser enforces, for Preferences to read.
///
/// One file name on a display holds the number. Preferences uses it only
/// while a running Browser holds the file's lock, so a file left by a
/// crash or an upgrade cannot suggest a restart. Several copies of
/// Browser can run on one display, each with the limit of its own
/// launch. The copy that has the name keeps it, and another copy takes
/// the name when that one exits.
struct Reading {
    path: PathBuf,
    mib: u32,
    held: Mutex<Option<File>>,
}

// The reading, and the watch that publishes it again.
struct Published {
    reading: Arc<Reading>,
    watch: Mutex<Option<olo_kit::watch::Watch>>,
}

impl Published {
    // An engine starts on a worker. Retry a refused watch there so a copy
    // that missed the holder's exit can publish its own limit.
    fn ensure_watch(&self) {
        let mut watch = self.watch.lock().unwrap();
        if !watch.as_ref().is_some_and(|w| w.covers(&self.reading.path)) {
            *watch = self.reading.watch();
        }
    }
}

impl Reading {
    fn follow(path: PathBuf, mib: u32) -> Published {
        let reading = Arc::new(Self { path, mib, held: Mutex::default() });
        let watch = reading.watch();
        if !watch.as_ref().is_some_and(|watch| watch.covers(&reading.path)) {
            eprintln!("Browser could not watch {} for page limit changes. It will try again when the next engine starts.", reading.path.display());
        }
        Published { reading, watch: Mutex::new(watch) }
    }

    /// Watch the name before checking it so no copy's exit is missed between the two.
    fn watch(self: &Arc<Self>) -> Option<olo_kit::watch::Watch> {
        let again = self.clone();
        let watch = olo_kit::watch::watch([self.path.clone()], move |_| again.publish());
        self.publish();
        watch
    }

    /// Puts this copy's limit under the name unless a running copy has
    /// its own there. Runs at launch and whenever the file under the
    /// name changes or its holder closes it.
    fn publish(&self) {
        let mut held = self.held.lock().unwrap();
        let ours = held.as_ref().and_then(|file| file.metadata().ok()).map(|data| (data.dev(), data.ino()));
        match holder(&self.path) {
            Some(file) if Some(file) == ours => {}
            // Another copy has the name. Close a file of ours that lost it.
            Some(_) => *held = None,
            None => *held = write(&self.path, self.mib).ok(),
        }
    }
}

// The file under the name while a running Browser holds its lock.
// Preferences applies the same test before it uses the number.
fn holder(path: &Path) -> Option<(u64, u64)> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY;
    let file = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path).ok()?;
    let data = file.metadata().ok()?;
    (data.is_file() && matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))).then_some((data.dev(), data.ino()))
}

fn write(path: &Path, mib: u32) -> io::Result<File> {
    let mut reading = tempfile::NamedTempFile::new_in(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    reading.as_file().try_lock()?;
    reading.write_all(&mib.to_le_bytes())?;
    Ok(reading.persist(path)?)
}

fn create_content(own: &Path, limit: u64) -> Option<PathBuf> {
    let hard = limit.checked_sub(RECOVERY + UI_ALLOWANCE)?;
    if hard < 64 * MIB {
        return None;
    }
    // A populated leaf cannot enable the memory controller. Its parent
    // may already delegate it. Do not move any other desktop processes.
    let parent = own.parent()?.strip_prefix(session_groups::MOUNT).ok()?;
    let parent = Path::new(session_groups::MOUNT).join(parent);
    if !fs::read_to_string(parent.join("cgroup.subtree_control")).ok()?.split_whitespace().any(|s| s == "memory") {
        return None;
    }
    let path = parent.join(format!("olo-browser-{}", process::id()));
    fs::create_dir(&path).ok()?;
    let high = (limit * 85 / 100).saturating_sub(UI_ALLOWANCE).min(hard * 9 / 10);
    if fs::write(path.join("memory.max"), hard.to_string()).is_err()
        || fs::write(path.join("memory.high"), high.to_string()).is_err()
        || fs::write(path.join("memory.oom.group"), "1").is_err()
        || OpenOptions::new().write(true).open(path.join("cgroup.procs")).is_err()
    {
        let _ = fs::remove_dir(&path);
        return None;
    }
    Some(path)
}

fn trigger(path: &Path) -> Option<File> {
    let mut pressure = OpenOptions::new().read(true).write(true).open(path).ok()?;
    // Unprivileged PSI triggers require a multiple of two seconds.
    // A brief reclaim in another desktop program must not evict tabs.
    pressure.write_all(b"some 1000000 10000000\0").ok()?;
    Some(pressure)
}

impl Group {
    pub fn new() -> Self {
        let own = session_groups::own_directory();
        let ceiling = session_groups::memory_ceiling(own.as_deref());
        // The pressure fixture lowers Browser's allowance without putting
        // the rest of the desktop under memory pressure.
        #[cfg(any(debug_assertions, feature = "development"))]
        let ceiling = std::env::var("OLO_BROWSER_MEMORY_MIB").ok().and_then(|s| s.parse::<u64>().ok()).filter(|&n| n >= 256).map_or(ceiling, |n| ceiling.min(n.saturating_mul(2 * MIB)));
        // All profiles share the limits from the first launch. Lowering
        // a preference must never stop a page that is already open.
        let settings = olo_kit::settings::current().map_or_else(crate::preferences::options, |s| s.browser);
        let limits = MemoryLimits::new(ceiling, settings.page_limit_mib);
        let path = own.as_deref().and_then(|dir| create_content(dir, limits.browser_bytes));
        let pressure = path.iter().chain(&own).find_map(|p| trigger(&p.join("memory.pressure"))).or_else(|| trigger(Path::new("/proc/pressure/memory")));
        let events = path.as_ref().and_then(|p| File::open(p.join("memory.events")).ok());
        Self { path, limits, pressure, events, page_limit: Reading::follow(MemoryLimits::path(), limits.page_mib) }
    }

    /// The new worker is blocked on its launch packet. Every service
    /// it creates inherits membership before parsing any page.
    pub fn attach(&self, pid: u32) -> io::Result<()> {
        if let Some(dir) = &self.path {
            fs::write(dir.join("cgroup.procs"), pid.to_string())?;
            if !members(dir).contains(&pid) {
                return Err(io::Error::other("Browser worker left its content group"));
            }
        }
        self.page_limit.ensure_watch();
        Ok(())
    }

    pub fn sample(&self, inspect: bool) -> Usage {
        let dir = self.path.as_deref();
        let charged = dir.and_then(|d| number(d, "memory.current"));
        Usage {
            processes: family(dir, inspect, charged.is_some()),
            charged,
            peak: dir.and_then(|d| number(d, "memory.peak")),
            limit: self.limits.browser_bytes,
            page_mib: self.limits.page_mib,
            psi: self.pressure.is_some(),
        }
    }

    pub fn events(&self) -> Option<&File> {
        self.events.as_ref()
    }

    pub fn counters(&self) -> Option<[u64; 4]> {
        let mut file = self.events()?;
        let mut values = String::new();
        file.rewind().ok()?;
        file.read_to_string(&mut values).ok()?;
        let get = |key: &str| values.lines().find_map(|line| line.strip_prefix(key)?.parse::<u64>().ok());
        Some([get("high ")?, get("max ")?, get("oom ")?, get("oom_kill ")?])
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_dir(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What Preferences shows: the number, while a running Browser holds the file's lock.
    fn shown(path: &Path) -> Option<u32> {
        let mut file = File::open(path).ok()?;
        let mut number = [0; 4];
        matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)).then_some(())?;
        file.read_exact(&mut number).ok()?;
        Some(u32::from_le_bytes(number))
    }

    // Each handoff test runs alone. When another test spawns a child,
    // that child can hold the previous copy's lock between fork and exec,
    // even with close-on-exec set. Dropping our file must release the last
    // handle before we check the value shown in Preferences.
    fn copy(path: &Path, mib: u32) -> Reading {
        let reading = Reading { path: path.into(), mib, held: Mutex::default() };
        reading.publish();
        reading
    }

    #[test]
    fn the_next_engine_recovers_a_page_limit_handoff_missed_while_watches_were_refused() {
        if olo_kit::lint::own_program("memory::tests::the_next_engine_recovers_a_page_limit_handoff_missed_while_watches_were_refused").is_some() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::geteuid().is_root() {
            // Root can watch a folder with mode 000.
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("browser.limit");
        let first = copy(&path, 512);
        assert_eq!(shown(&path), Some(512));
        // Refuse the second copy's watch without using up the account's watches.
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o000)).unwrap();
        let limits = MemoryLimits::new(4096 * MIB, Some(1024));
        let reading = Reading::follow(path.clone(), limits.page_mib);
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let second = Group { path: None, limits, pressure: None, events: None, page_limit: reading };
        drop(first);
        assert_eq!(shown(&path), None);
        second.attach(process::id()).unwrap();
        assert_eq!(shown(&path), Some(1024));
        // An older Browser takes the name. Its exit must trigger the next handoff
        // without another engine startup.
        let older = write(&path, 2048).unwrap();
        assert_eq!(shown(&path), Some(2048));
        // An inherited handle keeps the reading live until the child
        // starts its program. The last close must wake this Browser.
        let inherited = older.try_clone().unwrap();
        drop(older);
        assert_eq!(shown(&path), Some(2048));
        drop(inherited);
        let deadline = std::time::Instant::now() + olo_kit::lint::HANG_GUARD;
        while shown(&path) != Some(1024) {
            assert!(std::time::Instant::now() < deadline, "Preferences did not get the page limit after the older Browser quit");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Two copies of Browser run on one display. The preference changed between their launches.
    #[test]
    fn a_second_copy_of_browser_leaves_the_first_copys_limit_for_preferences() {
        if olo_kit::lint::own_program("memory::tests::a_second_copy_of_browser_leaves_the_first_copys_limit_for_preferences").is_some() {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("browser.limit");
        let first = copy(&path, 512);
        let second = copy(&path, 1024);
        assert_eq!(shown(&path), Some(512), "a second copy replaced the limit of the copy that still runs");
        drop(second);
        assert_eq!(shown(&path), Some(512), "the first copy's limit went with the second copy");
        // The first copy quits while another runs. That copy is told the file closed.
        let third = copy(&path, 1024);
        drop(first);
        assert_eq!(shown(&path), None);
        third.publish();
        assert_eq!(shown(&path), Some(1024));
        // A copy from an older release always takes the name. This copy lets it, and takes
        // the name back when that copy quits.
        let older = write(&path, 2048).unwrap();
        third.publish();
        assert_eq!(shown(&path), Some(2048));
        drop(older);
        third.publish();
        assert_eq!(shown(&path), Some(1024));
    }
}
