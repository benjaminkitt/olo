//! Hub owns the files. Every window in its profile sees the same list.
//! Deskbar can block on D-Bus, so one worker sends the latest totals.
//! The worker belongs to the app and ends with it, because Deskbar has
//! one badge for Browser and a notice must outlive the profile whose
//! file it shows.

use olo_browser_engine::Download;
use olo_kit::{
    files,
    notify::{Note, NoteEvent, NoteKind, Notifier},
    words::tr,
};
use olo_protocol::notifications::{REVEAL, REVEAL_ACTION};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, mpsc},
};
use zbus::zvariant::Value;

pub type List = Arc<BTreeMap<u64, Arc<Download>>>;

pub struct Transfers {
    current: Mutex<Current>,
    // The profile's number names its part of the badge to the worker.
    profile: u64,
    reports: Arc<Reports>,
}

/// The downloads of the profile's engine run. The run begins and ends
/// under the engine's lock, and its list is emptied there as it ends,
/// so the list is empty whenever no engine runs.
#[derive(Default)]
struct Current {
    list: List,
    // The engine run whose downloads these are. 0 while no engine runs.
    run: u64,
    // How many transfers this run has started. A window compares it
    // with the number at its last look.
    started: u64,
}

/// One window's copy of its profile's downloads.
#[derive(Default)]
pub struct Seen {
    list: List,
    run: u64,
    started: u64,
}

impl std::ops::Deref for Seen {
    type Target = List;

    fn deref(&self) -> &List {
        &self.list
    }
}

impl Seen {
    /// The engine run these downloads belong to. 0 while none runs.
    pub fn run(&self) -> u64 {
        self.run
    }

    /// Takes the profile's downloads as they are now. True when the
    /// engine run they belong to has started a transfer since this
    /// window last looked. Each start is told once, at the first look
    /// after it. A refresh that was queued before the transfer began
    /// therefore cannot hide it, whether progress on another download
    /// sent it or an engine run that has since ended. The count ends
    /// with its run, so a transfer whose engine has ended, which has
    /// no row left, is told to no one. Two runs can give a download
    /// the same number, so the numbers are not compared.
    pub fn refresh(&mut self, transfers: &Transfers) -> bool {
        let now = transfers.seen();
        // A run's count begins at zero.
        let started = if now.run == self.run { now.started != self.started } else { now.started != 0 };
        *self = now;
        started
    }
}

/// The app's worker for Deskbar's badge and the download notices. It
/// starts at the first download in a profile that is neither private
/// nor an agent's.
#[derive(Default)]
pub struct Reports(OnceLock<Option<Worker>>);

impl Drop for Transfers {
    fn drop(&mut self) {
        self.leave();
    }
}

const RECENT: usize = 100;
// How many notices' files Browser keeps for a notification service
// that sends Show in Tracker to Browser. An older Olo's does, and so
// would a service from outside Olo. It gets the file of one of
// Browser's latest 100 notices, as v2026.12.17 answered. This release's
// Notifications shows the file itself, so the list decides nothing
// there.
const ANSWERED: usize = 100;

// Earlier engine sets could save direction controls in a file name.
// Keep the actual path for Tracker and show the complete name to agents.
pub fn file_name(path: &str) -> String {
    let name = Path::new(path).file_name().and_then(|s| s.to_str()).unwrap_or_default();
    name.replace(|c: char| c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'), "_")
}

impl Transfers {
    pub fn new(profile: u64, reports: Arc<Reports>) -> Self {
        Self { current: Mutex::default(), profile, reports }
    }

    /// The engine run the downloads belong to. 0 while none runs.
    pub fn run(&self) -> u64 {
        self.current.lock().unwrap().run
    }

    /// The unfinished downloads, with the engine run they belong to.
    pub fn pending(&self) -> (u64, Vec<u64>) {
        let current = self.current.lock().unwrap();
        (current.run, current.list.values().filter(|item| item.status <= 1).map(|item| item.download).collect())
    }

    /// The downloads as they are now, for a window to keep.
    pub fn seen(&self) -> Seen {
        let current = self.current.lock().unwrap();
        Seen { list: current.list.clone(), run: current.run, started: current.started }
    }

    /// Engine run `run` begins. Its updates carry its number.
    pub fn begin(&self, run: u64) {
        self.current.lock().unwrap().run = run;
    }

    /// Takes an update from engine run `run` and says whether a download's status changed.
    /// The profile's receiver can still hold an update after its run has ended. That one is
    /// refused with `None`: it changes neither the list nor the badge, and no window is
    /// told of it.
    pub fn update(&self, run: u64, download: Download, public: bool) -> Option<bool> {
        let item = Arc::new(download);
        let mut current = self.current.lock().unwrap();
        if current.run != run {
            return None;
        }
        let current = &mut *current;
        let entries = Arc::make_mut(&mut current.list);
        let previous = entries.insert(item.download, item.clone());
        if previous.is_none() && !item.restored && item.status <= 1 {
            current.started += 1;
        }
        let changed = previous.is_none_or(|old| old.status != item.status);
        while entries.len() > RECENT {
            let Some(id) = entries.iter().find(|(_, d)| d.status > 1).map(|(id, _)| *id) else {
                break;
            };
            entries.remove(&id);
        }
        if public
            && (!item.restored || item.status <= 1)
            && let Some(worker) = self.reports.0.get_or_init(Worker::start)
        {
            let done = changed && crate::preferences::options().download_notifications && !item.restored && matches!(item.status, 2 | 4);
            worker.post(self.profile, Active::count(entries.values()), done.then_some(item));
        }
        Some(changed)
    }

    /// The engine run has ended. Its downloads leave the list and the badge.
    pub fn end(&self) {
        *self.current.lock().unwrap() = Current::default();
        self.leave();
    }

    // Take this profile's downloads out of the badge. The other profiles keep theirs.
    fn leave(&self) {
        if let Some(Some(worker)) = self.reports.0.get() {
            worker.post(self.profile, Active::NONE, None);
        }
    }
}

/// One profile's unfinished downloads. `total` is `None` when any of them has no known size.
#[derive(Copy, Clone)]
struct Active {
    count: i64,
    received: u128,
    total: Option<u128>,
}

impl Active {
    const NONE: Self = Self { count: 0, received: 0, total: Some(0) };

    fn count<'a>(downloads: impl Iterator<Item = &'a Arc<Download>>) -> Self {
        downloads.filter(|d| d.status <= 1).fold(Self::NONE, |sum, item| sum.with(Self { count: 1, received: u128::from(item.received), total: item.total.map(u128::from) }))
    }

    fn with(self, other: Self) -> Self {
        Self { count: self.count + other.count, received: self.received + other.received, total: self.total.zip(other.total).map(|(a, b)| a + b) }
    }

    fn progress(self) -> Progress {
        let thousandths = self.total.filter(|n| *n != 0).map(|n| ((1000 * self.received.min(n) + n / 2) / n) as u16);
        Progress { active: self.count, thousandths }
    }
}

/// Every profile's unfinished downloads together, as Deskbar shows them on Browser's one badge.
#[derive(Default, PartialEq, Copy, Clone)]
struct Progress {
    active: i64,
    thousandths: Option<u16>,
}

impl Progress {
    fn publish(self, bus: &zbus::blocking::Connection) {
        let props = HashMap::from([
            ("count", Value::from(self.active)),
            ("count-visible", Value::from(self.active != 0)),
            ("progress", Value::from(f64::from(self.thousandths.unwrap_or(0)) / 1000.)),
            ("progress-visible", Value::from(self.thousandths.is_some())),
        ]);
        let _ = bus.emit_signal(None::<&str>, "/com/olodesktop/browser/downloads", "com.canonical.Unity.LauncherEntry", "Update", &("application://olo-browser.desktop", props));
    }
}

#[derive(Default)]
struct Pending {
    profiles: BTreeMap<u64, Active>,
    progress: Progress,
    done: VecDeque<Arc<Download>>,
}

struct Worker {
    pending: Arc<Mutex<Pending>>,
    signal: mpsc::SyncSender<()>,
}

impl Worker {
    fn post(&self, profile: u64, active: Active, done: Option<Arc<Download>>) {
        let mut pending = self.pending.lock().unwrap();
        if active.count == 0 {
            pending.profiles.remove(&profile);
        } else {
            pending.profiles.insert(profile, active);
        }
        let progress = pending.profiles.values().fold(Active::NONE, |sum, part| sum.with(*part)).progress();
        if let Some(item) = done {
            // The worker is behind, which it is only while the session bus takes nothing from
            // it. The oldest finished download then gets no notice, whichever profile's it was.
            if pending.done.len() == RECENT {
                pending.done.pop_front();
            }
            pending.done.push_back(item);
        } else if pending.progress == progress {
            return;
        }
        pending.progress = progress;
        let _ = self.signal.try_send(());
    }

    fn start() -> Option<Self> {
        let (signal, receiver) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let queue = pending.clone();
        std::thread::Builder::new()
            .name("Browser saves".into())
            .spawn(move || {
                let bus = zbus::blocking::Connection::session().ok();
                // A notice says which file its Show in Tracker shows, and Notifications shows
                // it whether Browser runs or not. Browser keeps nothing for that. These are
                // the files it answers with when a service sends the action here instead.
                // It answers Show in Tracker alone. A click on the notice, or any other
                // action a service sends for it, shows no file.
                let shown = Arc::new(Mutex::new(VecDeque::<(_, PathBuf)>::new()));
                let files = shown.clone();
                let notes = Notifier::with_events(tr("Browser"), "olo-browser", move |event| match event {
                    NoteEvent::Action { id, key, .. } if key == REVEAL_ACTION => {
                        let path = files.lock().unwrap().iter().find(|(note, _)| *note == id).map(|(_, path)| path.clone());
                        if let Some(file) = path {
                            let _ = olo_kit::tracker::open(&file);
                        }
                    }
                    NoteEvent::Closed { id } => files.lock().unwrap().retain(|(note, _)| *note != id),
                    NoteEvent::Action { .. } | NoteEvent::Replied { .. } => {}
                });
                let mut last = Progress::default();
                while receiver.recv().is_ok() {
                    let (progress, done) = {
                        let mut queue = queue.lock().unwrap();
                        (queue.progress, std::mem::take(&mut queue.done))
                    };
                    if let Some(connection) = &bus
                        && progress != last
                    {
                        progress.publish(connection);
                        last = progress;
                    }
                    for item in done {
                        let file = Path::new(&item.path);
                        let name = file_name(&item.path);
                        if item.status == 2 {
                            let note = Note::new(name)
                                .body(format!("{} · {}", tr("Download complete"), files::format_size(item.received)))
                                .action(REVEAL_ACTION, tr("Show in Tracker"))
                                .runs(REVEAL_ACTION, [REVEAL, item.path.as_str()]);
                            // The lock is held from before the notice is shown, so its closing is
                            // never handled before its file is kept.
                            let mut saved = shown.lock().unwrap();
                            if saved.len() == ANSWERED {
                                saved.pop_front();
                            }
                            saved.push_back((notes.show(None, note), file.to_owned()));
                        } else {
                            notes.show(None, Note::new(tr("Download failed")).kind(NoteKind::Error).body(name));
                        }
                    }
                }
                // The app has ended. Leave no count on its badge.
                if let Some(connection) = bus
                    && last.active > 0
                {
                    Progress::default().publish(&connection);
                }
            })
            .ok()?;
        Some(Self { pending, signal })
    }
}

#[cfg(test)]
impl Reports {
    /// Reports with a worker that publishes nothing. The function gives the count the worker
    /// would put on Deskbar's badge.
    pub fn held() -> (Arc<Self>, impl Fn() -> i64) {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (signal, _) = mpsc::sync_channel(1);
        let reports = Arc::new(Self(OnceLock::from(Some(Worker { pending: pending.clone(), signal }))));
        (reports, move || pending.lock().unwrap().progress.active)
    }
}

#[cfg(test)]
pub fn under_way(download: u64) -> Download {
    Download { download, restored: false, url: String::new(), path: String::new(), status: 0, received: 0, total: None, rate: None, resumable: false, error: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a window's handler of `Msg::DownloadsChanged` does with each refresh. A window
    /// whose looper is busy handles its queued refreshes after the list has moved on.
    #[test]
    fn a_window_is_told_once_of_each_transfer_that_starts() {
        let (reports, badge) = Reports::held();
        let transfers = Transfers::new(1, reports);
        let mut window = transfers.seen();
        transfers.begin(7);
        assert_eq!(transfers.update(7, under_way(4), true), Some(true));
        assert!(window.refresh(&transfers));
        // Progress on that download queues one refresh. A second download then starts and
        // queues another. The window handles neither until both are in the list.
        assert_eq!(transfers.update(7, Download { received: 9, ..under_way(4) }, true), Some(false));
        assert_eq!(transfers.update(7, under_way(5), true), Some(true));
        assert!(window.refresh(&transfers), "the refresh for progress hid the download that started after it");
        assert!(!window.refresh(&transfers));
        assert_eq!((window.len(), badge()), (2, 2));
        // A second window looks now, and its looper is held from here on.
        let mut held = transfers.seen();
        // A third download starts, and the engine ends before either window handles the
        // refresh for it. Nothing of that transfer is left to show.
        assert_eq!(transfers.update(7, under_way(6), true), Some(true));
        transfers.end();
        assert_eq!((badge(), transfers.run()), (0, 0));
        assert!(!window.refresh(&transfers), "a transfer whose engine had ended opened an empty list");
        assert!(window.is_empty());
        // Another engine run begins. The first run's receiver still held an update. It is
        // refused, so no window is told.
        transfers.begin(8);
        assert_eq!(transfers.run(), 8);
        assert_eq!(transfers.update(7, Download { received: 20, ..under_way(4) }, true), None);
        assert_eq!((transfers.seen().len(), badge()), (0, 0));
        // The new run shows a download from an earlier session again. That is no transfer
        // starting, for the held window either.
        assert_eq!(transfers.update(8, Download { restored: true, status: 2, ..under_way(9) }, true), Some(true));
        assert!(!held.refresh(&transfers), "a transfer whose engine had ended opened the next run's old downloads");
        assert_eq!((held.len(), badge()), (1, 0));
        // The new run then starts a download with a number the first run used.
        assert_eq!(transfers.update(8, under_way(4), true), Some(true));
        assert!(window.refresh(&transfers), "the next run's first download was hidden");
        assert!(held.refresh(&transfers));
        assert!(!window.refresh(&transfers) && !held.refresh(&transfers));
        assert_eq!((window.keys().collect::<Vec<_>>(), badge()), (vec![&4, &9], 1));
    }
}
