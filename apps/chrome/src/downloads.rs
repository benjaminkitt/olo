//! Chrome's downloads in Olo, as the extension tells of them
//! (background.js): `{downloads: [...]}` with the ones under way, every
//! half second while there are any (and two empty lists once there are
//! none), and `{downloaded: {...}}` when one finishes or fails. Deskbar
//! shows how far along they are on Chrome's entry (a
//! `com.canonical.Unity.LauncherEntry` update, as Chrome itself would send
//! through libunity), the file being written is marked with the size it
//! will be (`olo_kit_base::files::EXPECTED_SIZE`, which Tracker shows it
//! by), and a finished one is an Olo notification: Open, Open in Tracker.
//!
//! Where Chrome's own download UI is off (Slack's window: `Whose::shown`)
//! each one under way is a notification too, from the moment Chrome knows
//! its file: its name, how much has come and a bar that fills, with
//! Cancel. It stays while the download goes, is told again only when what
//! it says changed, and what the download ends as takes its place (Ben,
//! 2026-12-01: "in slack when i click a download it works but there is no
//! indication a download is happening"). One the person puts away stays
//! away; one whose download is stopped goes, and one whose Chrome quits
//! goes with this program (Olo's notifications take down a progress note
//! whose sender has left).

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use olo_kit_base::{
    notify::{Note, NoteEvent, NoteId, NoteKind, Notifier},
    words::tr,
};
use serde::Deserialize;
use zbus::zvariant::Value;

/// One download, as the extension tells it (`downloadOf`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Download {
    pub id: u64,
    /// Where it goes once done.
    pub file: PathBuf,
    #[serde(default)]
    pub received: u64,
    pub total: Option<u64>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub url: String,
    /// Why it stopped (Chrome's `InterruptReason`), for a finished one.
    #[serde(default)]
    pub error: Option<String>,
}

/// Whose downloads they are: Chrome's, or Slack's (olo-slack's Chrome),
/// whose Deskbar count is its unread messages, so its downloads show only
/// how far along they are there.
#[derive(Debug, Clone, Copy)]
pub struct Whose {
    /// The name its notifications go by.
    pub name: &'static str,
    /// Its desktop entry (Deskbar's row).
    pub entry: &'static str,
    /// Whether Deskbar's count is the downloads'.
    pub counted: bool,
    /// Whether each one under way is a notification with its progress:
    /// where Chrome's own download UI is off, nothing else on the screen
    /// says one has begun.
    pub shown: bool,
}

pub const CHROME: Whose = Whose { name: "Google Chrome", entry: "google-chrome", counted: true, shown: false };
pub const SLACK: Whose = Whose { name: "Slack", entry: "olo-slack", counted: false, shown: true };

/// What a notification is about, for its actions.
#[derive(Debug, Clone)]
enum About {
    /// A file downloaded: Open, Open in Tracker.
    File(PathBuf),
    /// One Chrome holds: Show Downloads (Chrome's page, where it's kept or
    /// deleted).
    Held,
    /// One under way (Chrome's id for it): Cancel. Here while its note is
    /// on the screen: put away by the person, it is taken out.
    Going(u64),
}

/// A download under way that is shown: its note, and what it last said.
struct Going {
    note: NoteId,
    said: Note,
}

pub struct Downloads {
    whose: Whose,
    notes: Notifier,
    /// What each notification is about, for its actions.
    shown: std::sync::Arc<olo_sync::Mutex<HashMap<NoteId, About>>>,
    /// Those held told of already (by id).
    held: Vec<u64>,
    bus: Option<zbus::blocking::Connection>,
    /// Those whose partial is marked with the size it will be
    /// (`EXPECTED_SIZE`), by id, till Chrome says the download ended or
    /// it is let go (`going`).
    marked: HashMap<u64, Mark>,
    /// The marks being taken off finished downloads' files: each says
    /// when it is off.
    #[cfg(test)]
    unmarking: Vec<std::sync::mpsc::Receiver<()>>,
    /// What Deskbar was last told (count, progress), to tell it only
    /// changes.
    told: Option<(usize, Option<f64>)>,
    /// Those under way that are shown (`Whose::shown`), by id.
    going: HashMap<u64, Going>,
}

impl Downloads {
    /// `out` is the way to the extension (Show Downloads asks it to open
    /// Chrome's Downloads page).
    pub fn new(whose: Whose, out: std::sync::Arc<olo_sync::Mutex<std::io::Stdout>>) -> Downloads {
        let shown: std::sync::Arc<olo_sync::Mutex<HashMap<NoteId, About>>> = Default::default();
        let about = shown.clone();
        // (The person's language, for what the notes say: this program has
        // no window to have chosen it.)
        if let Some(language) = language() {
            olo_kit_base::words::start(&language);
        }
        let notes = Notifier::with_events(whose.name, whose.entry, move |e| {
            let (id, key) = match e {
                NoteEvent::Action { id, key, .. } => (id, key),
                // One under way put away (or gone with its Cancel): no
                // longer on the screen, and not put back there (`going`).
                NoteEvent::Closed { id } => {
                    let mut about = about.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(about.get(&id), Some(About::Going(_))) {
                        about.remove(&id);
                    }
                    return;
                }
                NoteEvent::Replied { .. } => return,
            };
            let Some(what) = about.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned() else { return };
            let file = match what {
                About::File(file) => file,
                About::Held => {
                    crate::host::send(&out, &serde_json::json!({ "show_downloads": true }));
                    return;
                }
                About::Going(download) => {
                    if key == "cancel" {
                        crate::host::send(&out, &serde_json::json!({ "cancel_download": download }));
                    }
                    return;
                }
            };
            let done = match key.as_str() {
                "reveal" => olo_kit_base::tracker::open(&file),
                _ => {
                    olo_kit_base::settings::refresh_app_visibility();
                    olo_xdg::open::open(&olo_xdg::open::Target::Path(file))
                }
            };
            if let Err(e) = done {
                eprintln!("olo-chrome: {e}");
            }
        });
        Downloads::with(whose, notes, shown, zbus::blocking::Connection::session().ok())
    }

    fn with(whose: Whose, notes: Notifier, shown: std::sync::Arc<olo_sync::Mutex<HashMap<NoteId, About>>>, bus: Option<zbus::blocking::Connection>) -> Downloads {
        Downloads {
            whose,
            notes,
            shown,
            held: Vec::new(),
            bus,
            marked: HashMap::new(),
            #[cfg(test)]
            unmarking: Vec::new(),
            told: None,
            going: HashMap::new(),
        }
    }

    /// One for a test: its notes go nowhere, and it tells no bus.
    #[cfg(test)]
    fn unconnected(whose: Whose) -> Downloads {
        Downloads::with(whose, Notifier::unconnected(), Default::default(), None)
    }

    /// One Chrome holds until the person keeps or deletes it, thinking it
    /// may be harmful, where Chrome's own download UI is off (Slack's
    /// Chrome): said once, with the way to Chrome's Downloads page.
    pub fn held(&mut self, d: &Download) {
        if self.held.contains(&d.id) {
            return;
        }
        self.held.push(d.id);
        let name = d.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let note = Note::new(name)
            .body(tr("Chrome holds it, as it may be harmful: keep it or delete it in Chrome’s Downloads."))
            .kind(NoteKind::Error)
            .action("default", tr("Show Downloads"))
            .action("downloads", tr("Show Downloads"));
        let id = self.notes.show(None, note);
        self.shown.lock().unwrap_or_else(|e| e.into_inner()).insert(id, About::Held);
    }

    /// The ones under way now.
    pub fn going(&mut self, list: &[Download]) {
        // (Each mark counted as left out, then found again in the list:
        // one pass over each.)
        for mark in self.marked.values_mut() {
            mark.missed = mark.missed.saturating_add(1);
        }
        for d in list {
            if let Some(mark) = self.marked.get_mut(&d.id) {
                mark.missed = 0;
                // (Its name as Chrome has it now: the file to unmark when
                // it is let go.)
                mark.file.clone_from(&d.file);
            } else if let Some(total) = d.total
                && let Some(marked) = olo_kit_base::files::set_expected_size(&partial_of(&d.file), total)
            {
                self.marked.insert(d.id, Mark { file: d.file.clone(), marked, missed: 0 });
            }
        }
        // One left out of a list has ended, and Chrome says so in `done`,
        // which can come after that list. One left out of two lists in a
        // row ended with no word (taken off Chrome's own list first; the
        // extension sends a second empty list before it stops): it is let
        // go, and its file unmarked as `done` would.
        let ended: Vec<u64> = self.marked.iter().filter(|(_, mark)| mark.missed >= 2).map(|(id, _)| *id).collect();
        for id in ended {
            if let Some(Mark { file, marked, .. }) = self.marked.remove(&id) {
                self.unmark(file, marked);
            }
        }
        let told = (list.len(), progress(list));
        if self.told != Some(told) {
            self.told = Some(told);
            self.tell_deskbar(told);
        }
        if self.whose.shown {
            self.show_going(list);
        }
    }

    /// Each one under way as its note: shown when it is first told of,
    /// and again only when what it says changed (a tenth of a megabyte
    /// more, a whole one in a big file: twice a second at most, as the
    /// extension tells).
    fn show_going(&mut self, list: &[Download]) {
        // One no longer told of, with no word of its end (taken out of
        // Chrome's list): its note goes with it.
        if !self.going.is_empty() {
            let active: HashSet<_> = list.iter().map(|d| d.id).collect();
            self.going.retain(|id, was| {
                if active.contains(id) {
                    return true;
                }
                if self.shown.lock().unwrap_or_else(|e| e.into_inner()).remove(&was.note).is_some() {
                    self.notes.close(was.note);
                }
                false
            });
        }
        for d in list {
            let note = going_note(d);
            match self.going.get_mut(&d.id) {
                Some(was) if was.said == note => {}
                Some(was) => {
                    // (Put away by the person: it stays away.)
                    if self.shown.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&was.note) {
                        self.notes.show(Some(was.note), note.clone());
                    }
                    was.said = note;
                }
                None => {
                    let id = self.notes.show(None, note.clone());
                    self.shown.lock().unwrap_or_else(|e| e.into_inner()).insert(id, About::Going(d.id));
                    self.going.insert(d.id, Going { note: id, said: note });
                }
            }
        }
    }

    /// One finished, or stopped for good.
    pub fn done(&mut self, d: &Download) {
        let mark = self.marked.remove(&d.id);
        if d.error.is_none()
            && let Some(mark) = mark
        {
            // (At the name Chrome gives it now, which can differ from the
            // last list's.)
            self.unmark(d.file.clone(), mark.marked);
        }
        // Its note while it went, if that is still on the screen: what it
        // ends as takes its place there.
        let was = self.going.remove(&d.id).map(|g| g.note).filter(|id| self.shown.lock().unwrap_or_else(|e| e.into_inner()).remove(id).is_some());
        let name = d.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let from = host_of(&d.url);
        let note = match d.error.as_deref() {
            None => {
                let mut note = Note::new(name).body(match &from {
                    Some(h) => olo_kit_base::tr!("Downloaded from {}", h),
                    None => tr("Downloaded").to_owned(),
                });
                if is_picture(&d.file) {
                    note = note.image(&d.file);
                }
                note.action("default", tr("Open")).action("open", tr("Open")).action("reveal", tr(olo_kit_base::tracker::LABEL))
            }
            // Stopped by the person (or by Chrome quitting): nothing to
            // say, and its note goes.
            Some("USER_CANCELED" | "USER_SHUTDOWN") => {
                if let Some(id) = was {
                    self.notes.close(id);
                }
                return;
            }
            Some(why) => Note::new(olo_kit_base::tr!("Couldn’t download {}", name)).body(reason(why)).kind(NoteKind::Error),
        };
        let id = self.notes.show(was, note);
        if d.error.is_none() {
            self.shown.lock().unwrap_or_else(|e| e.into_inner()).insert(id, About::File(d.file.clone()));
        }
    }

    fn tell_deskbar(&self, (count, progress): (usize, Option<f64>)) {
        let Some(bus) = &self.bus else { return };
        let mut props: HashMap<&str, Value> = HashMap::new();
        if self.whose.counted {
            props.insert("count", Value::from(count as i64));
            props.insert("count-visible", Value::from(count > 0));
        }
        props.insert("progress", Value::from(progress.unwrap_or(0.0)));
        props.insert("progress-visible", Value::from(progress.is_some()));
        let app = format!("application://{}.desktop", self.whose.entry);
        if let Err(e) = bus.emit_signal(None::<&str>, "/com/olodesktop/chrome/downloads", "com.canonical.Unity.LauncherEntry", "Update", &(app, props)) {
            eprintln!("olo-chrome: can't tell Deskbar about downloads: {e}");
        }
    }
}

/// The person's language, as the window server has it.
fn language() -> Option<String> {
    use olo_protocol::{Client, Reply, Request};
    match Client::connect().ok()?.request(&Request::GetSettings).ok()? {
        Reply::Settings { settings } => Some(settings.language),
        _ => None,
    }
}

/// What a download under way says: its file's name, how much of it has
/// come ("3.1 of 10 MB"; what has come alone, where the server didn't say
/// how big it is, and then no bar), and Cancel. It stays until the
/// download ends, isn't kept in the history, and makes no sound.
fn going_note(d: &Download) -> Note {
    let name = d.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let total = d.total.filter(|total| *total > 0);
    let come = match total {
        Some(total) => olo_kit_base::files::format_progress(d.received.min(total), total),
        None => olo_kit_base::files::format_size(d.received),
    };
    let mut note = match total {
        Some(total) => Note::progress(name, (d.received.min(total) as f64 / total as f64) as f32),
        None => Note { summary: name, kind: NoteKind::Progress, transient: true, silent: true, ..Default::default() },
    };
    note = note.body(if d.paused { olo_kit_base::tr!("Paused: {}", come) } else { olo_kit_base::tr!("Downloading: {}", come) });
    note.sticky(true).action("cancel", tr("Cancel"))
}

/// How far along they are all together, if every one knows its size.
fn progress(list: &[Download]) -> Option<f64> {
    if list.is_empty() || list.iter().any(|d| d.total.is_none()) {
        return None;
    }
    let total: u64 = list.iter().filter_map(|d| d.total).sum();
    let received: u64 = list.iter().map(|d| d.received).sum();
    // (Rounded to a thousandth, so Deskbar hears of real changes only.)
    (total > 0).then(|| ((received as f64 / total as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0)
}

/// A download marked with the size it will be.
struct Mark {
    /// Its file, once whole, as the last list named it.
    file: PathBuf,
    /// The partial marked, whose device and inode its file keeps through
    /// Chrome's rename.
    marked: olo_kit_base::files::Marked,
    /// How many lists of those under way left it out, in a row.
    missed: u8,
}

impl Downloads {
    /// A download that finished: its `file`, renamed from the partial that
    /// carried [`olo_kit_base::files::EXPECTED_SIZE`] (`marked`), has the
    /// mark taken off, on a thread of its own (a slow disk holds up nothing
    /// Chrome tells meanwhile). Only off that file: not through a link put
    /// at its name since, nor off another file there, nor off a partial
    /// left where it was (a download that failed, which may go on).
    fn unmark(&mut self, file: PathBuf, marked: olo_kit_base::files::Marked) {
        #[cfg(test)]
        let (off, unmarking) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new().name("download-done".into()).spawn(move || {
            olo_kit_base::files::clear_expected_size(&file, marked);
            #[cfg(test)]
            let _ = off.send(());
        });
        #[cfg(test)]
        self.unmarking.push(unmarking);
    }
}

/// The file Chrome writes `file` to until it is done.
pub fn partial_of(file: &Path) -> PathBuf {
    let mut p = file.as_os_str().to_owned();
    p.push(olo_kit_base::files::DOWNLOADING);
    PathBuf::from(p)
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    let host = host.split(':').next()?.trim_start_matches("www.");
    (!host.is_empty()).then(|| host.to_owned())
}

fn is_picture(file: &Path) -> bool {
    olo_xdg::mime::for_path(file).starts_with("image/")
}

/// Chrome's reason, in words.
fn reason(why: &str) -> String {
    match why {
        "FILE_NO_SPACE" => tr("The disk is full."),
        "FILE_ACCESS_DENIED" => tr("The folder can’t be written to."),
        "FILE_NAME_TOO_LONG" => tr("Its name is too long."),
        "FILE_TOO_LARGE" => tr("It’s too big for the disk."),
        "FILE_VIRUS_INFECTED" | "FILE_BLOCKED" | "FILE_SECURITY_CHECK_FAILED" => tr("Chrome blocked it."),
        "NETWORK_FAILED" | "NETWORK_TIMEOUT" | "NETWORK_DISCONNECTED" => tr("The network failed."),
        "NETWORK_SERVER_DOWN" | "SERVER_FAILED" => tr("The server failed."),
        "SERVER_UNAUTHORIZED" | "SERVER_FORBIDDEN" => tr("The server refused it."),
        "SERVER_BAD_CONTENT" => tr("The server doesn’t have it."),
        _ => tr("It stopped before it was done."),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(id: u64, received: u64, total: Option<u64>) -> Download {
        Download { id, file: "/tmp/x.zip".into(), received, total, paused: false, url: String::new(), error: None }
    }

    #[test]
    fn progress_of_all() {
        assert_eq!(progress(&[]), None);
        assert_eq!(progress(&[d(1, 25, Some(100)), d(2, 50, Some(100))]), Some(0.375));
        // One of unknown size: no bar, just the count.
        assert_eq!(progress(&[d(1, 25, Some(100)), d(2, 50, None)]), None);
    }

    /// All the files can have the same name. Cancel must follow Chrome's
    /// download ID through reordering, updates and removal from the list.
    #[test]
    fn progress_notes_keep_their_cancel_targets_across_refreshes() {
        let mut downloads = Downloads::unconnected(SLACK);
        let shown = downloads.shown.clone();
        let cancel_targets = || {
            shown
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(&note, about)| {
                    let About::Going(id) = about else { panic!("no Cancel for {note:?}") };
                    (*id, note)
                })
                .collect::<HashMap<_, _>>()
        };
        downloads.going(&[d(1, 0, None), d(2, 0, None), d(3, 0, None)]);
        let before = cancel_targets();
        downloads.going(&[d(3, 1024, None), d(4, 0, None), d(1, 512, None)]);
        let after = cancel_targets();
        assert_eq!((before.len(), after.len()), (3, 3));
        assert!(!after.contains_key(&2));
        assert_eq!((after[&3], after[&1]), (before[&3], before[&1]));
        assert!(after.contains_key(&4));
        downloads.going(&[]);
        assert!(cancel_targets().is_empty());
    }

    /// A finished download's file doesn't keep the mark of a file still
    /// coming: the mark its partial carried goes with the rename, and is
    /// taken off when Chrome says it is done, after a list without it too.
    /// Not off a file another put at its name since, nor through a link
    /// there to one still coming, nor off one that failed, whose partial
    /// may go on. One renamed since the last list loses it at the name
    /// `done` gives. The last download, taken off Chrome's list before it
    /// said it was done, is let go at the extension's last two lists, both
    /// empty, and so is one renamed by a list in between, at its new name.
    #[test]
    fn a_finished_download_loses_its_expected_size() {
        use olo_kit_base::files::expected_size;
        const UNMARK_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let dir = crate::test_dir::new("downloads-");
        let download = |id, name: &str| Download { id, file: dir.path().join(name), received: 0, total: Some(4096), paused: false, url: String::new(), error: None };
        let list = [
            download(1, "done.zip"),
            download(2, "going.iso"),
            download(3, "other.pdf"),
            download(4, "linked.pdf"),
            download(5, "coming.mp4"),
            download(6, "erased.tar"),
            download(7, "a.zip"),
            download(8, "first.zip"),
        ];
        for d in &list {
            std::fs::write(partial_of(&d.file), b"part").unwrap();
        }
        let mut downloads = Downloads::unconnected(CHROME);
        downloads.going(&list);
        for d in &list {
            assert_eq!(expected_size(&partial_of(&d.file)), Some(4096), "TMPDIR must keep user attributes");
        }
        // A later list names the last one's file otherwise.
        let mut later = list.clone();
        later[7].file = dir.path().join("second.zip");
        downloads.going(&later);
        let [done, going, other, linked, coming, erased, renamed, moved] = list;
        let unmarked = |downloads: &mut Downloads| {
            for unmarking in downloads.unmarking.drain(..) {
                unmarking.recv_timeout(UNMARK_HANG_GUARD).expect("the hang guard expired waiting for a mark to come off");
            }
        };
        let finish = |downloads: &mut Downloads, d: &Download| {
            downloads.done(d);
            unmarked(downloads);
        };
        // Chrome renames the partial when it is whole, then says so, after
        // a list without it.
        std::fs::rename(partial_of(&done.file), &done.file).unwrap();
        downloads.going(&[]);
        finish(&mut downloads, &done);
        assert_eq!(expected_size(&done.file), None, "the mark stayed on a finished download told of after a list without it");
        // Another file at its name by then, still coming: it keeps its mark.
        std::fs::rename(partial_of(&coming.file), &other.file).unwrap();
        finish(&mut downloads, &other);
        assert_eq!(expected_size(&other.file), Some(4096), "the mark came off another file at the download’s name");
        // A link at its name to one still coming: nothing through it.
        std::os::unix::fs::symlink(partial_of(&going.file), &linked.file).unwrap();
        finish(&mut downloads, &linked);
        assert_eq!(expected_size(&partial_of(&going.file)), Some(4096), "the mark came off through a link");
        // One that failed leaves its partial as it is.
        finish(&mut downloads, &Download { error: Some("NETWORK_FAILED".into()), ..going.clone() });
        assert_eq!(expected_size(&partial_of(&going.file)), Some(4096));
        // Renamed by Chrome since the last list: `done` gives the name.
        let b = dir.path().join("b.zip");
        std::fs::rename(partial_of(&renamed.file), &b).unwrap();
        finish(&mut downloads, &Download { file: b.clone(), ..renamed });
        assert_eq!(expected_size(&b), None, "the mark stayed on a download renamed before its end");
        // The last ones whole, then the extension's second empty list,
        // with no word from Chrome.
        std::fs::rename(partial_of(&erased.file), &erased.file).unwrap();
        let second = dir.path().join("second.zip");
        std::fs::rename(partial_of(&moved.file), &second).unwrap();
        downloads.going(&[]);
        unmarked(&mut downloads);
        assert_eq!(expected_size(&erased.file), None, "one Chrome never said was done kept its mark");
        assert_eq!(expected_size(&second), None, "one let go kept its mark at the name a later list gave");
        assert!(downloads.marked.is_empty(), "downloads that ended were kept: {:?}", downloads.marked.keys().collect::<Vec<_>>());
        assert_eq!(expected_size(&other.file), Some(4096), "letting go of one took the mark off another file");
    }

    #[test]
    fn names_and_hosts() {
        assert_eq!(partial_of(Path::new("/home/a/Downloads/x.zip")), Path::new("/home/a/Downloads/x.zip.crdownload"));
        assert_eq!(host_of("https://www.example.com:8080/a/b?c").as_deref(), Some("example.com"));
        assert_eq!(host_of("https://user@dl.example.org/f").as_deref(), Some("dl.example.org"));
        assert_eq!(host_of("blob:null"), None);
        let m: Download = serde_json::from_str(r#"{"id":3,"file":"/a/b.pdf","received":10,"total":null,"url":"https://x.org/b.pdf"}"#).unwrap();
        assert_eq!((m.total, m.error), (None, None));
    }
}
