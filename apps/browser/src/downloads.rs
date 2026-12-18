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
    current: Mutex<List>,
    // The profile's number names its part of the badge to the worker.
    profile: u64,
    reports: Arc<Reports>,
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

    pub fn snapshot(&self) -> List {
        self.current.lock().unwrap().clone()
    }

    pub fn update(&self, download: Download, public: bool) -> bool {
        let item = Arc::new(download);
        let mut list = self.current.lock().unwrap();
        let entries = Arc::make_mut(&mut list);
        let previous = entries.insert(item.download, item.clone());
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
        changed
    }

    pub fn disconnected(&self) {
        *self.current.lock().unwrap() = List::default();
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
