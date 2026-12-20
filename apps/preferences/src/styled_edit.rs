//! StyledEdit: the folder its new documents are saved in.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    file_panel::{self, FilePanel, PanelResult},
    places,
    save_folder::{self, FolderMenu, Picked, Usual},
    words::tr,
};
use olo_protocol::Settings;

use crate::form::Ui;

/// StyledEdit's desktop entry: its key among the save folders.
const ENTRY: &str = "olo-styled-edit";

pub fn ui(ui: &mut Ui) {
    let chosen = save_folder::chosen(ui.s, ENTRY);
    // (Read on a worker: until they are, the menu is shown turned off
    // with the folder in use in it, as wide as it will be.)
    let folders = folders();
    let menu = match &folders {
        Some(f) => FolderMenu::new(chosen.as_deref(), &f.own, &f.usual, save_folder::DOCUMENT_FOLDERS),
        None => FolderMenu::reading(chosen.as_deref()),
    };
    let name = |dir: &Path| folders.as_ref().map_or_else(|| places::label(dir), |f| f.usual.name(dir));
    let missing = chosen.as_deref().filter(|folder| there(folder) == Some(false)).map(name);
    let own_name = folders.as_ref().map_or_else(|| tr("Documents").to_owned(), |f| f.usual.name(&f.own));
    // (The page's Defaults puts the folder back. A Reset on its one box
    // would say the same thing twice.)
    ui.bbox_with_reset("Saving", false, |ui| {
        let label = "Save new documents in:";
        let divider = crate::form::divider_for(&[label]);
        // Edit ▸ Undo names the control, as it does for every labelled one.
        let step = format!("“{}”", tr(label).trim_end_matches(':').trim());
        let own_folder = folders.as_ref().map(|f| f.own.clone()).unwrap_or_default();
        let (picks, at) = (menu.clone(), chosen.clone().unwrap_or_else(|| own_folder.clone()));
        let field = menu.field("save-folder").label(label).divider(divider).enabled(ui.enabled() && !menu.waiting()).on_change(move |index: &usize, _| match picks.picked(*index) {
            Picked::Folder(folder) => set(&step, &own_folder, folder),
            Picked::Choose => {
                // (The panel answers on its own looper.)
                let (step, own_folder) = (step.clone(), own_folder.clone());
                file_panel::show("Choose a Folder", FilePanel::folder(at.clone()), move |answer| {
                    if let PanelResult::Chosen(folder) = answer.result {
                        set(&step, &own_folder, folder);
                    }
                });
            }
        });
        ui.add(field);
        if let Some(missing) = missing {
            ui.problem_note(olo_kit::tr!("“{0}” can’t be found. New documents go to {1} until that folder is back.", missing, own_name));
        }
        ui.note("When you choose Save All, documents that were never saved go to this folder, and the Save panel opens there for new documents.");
    });
}

/// The person chose `folder`. StyledEdit's own folder is kept as no
/// choice, so the page is at its defaults again.
fn set(step: &str, own: &Path, folder: PathBuf) {
    let folder = (folder != own).then_some(folder);
    // (A folder the settings can't hold is refused there, and nothing
    // changes: no step for Undo either.)
    crate::prefs().edit_as("", step, |s| {
        save_folder::choose(s, ENTRY, folder.as_deref());
    });
}

/// Defaults and Revert: StyledEdit's entry as `from` has it, where it
/// differs. Other apps' folders stay as they are.
pub fn reset(settings: &mut Settings, from: &Settings) {
    let was = save_folder::chosen(from, ENTRY);
    if save_folder::chosen(settings, ENTRY) != was {
        save_folder::choose(settings, ENTRY, was.as_deref());
    }
}

/// How long an answer read from the disk stands before the page, drawn
/// again, has it read once more.
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// What the page shows of the folders: the usual ones by their names,
/// and StyledEdit's own (Documents, or Home).
#[derive(Debug, Clone, PartialEq)]
struct Folders {
    usual: Usual,
    own: PathBuf,
}

impl Folders {
    fn read(_: &()) -> Folders {
        Folders { usual: Usual::read(), own: save_folder::documents() }
    }
}

/// An answer read from the disk on a worker (a folder on a host that went
/// away can take long to answer), about `about`.
struct Kept<K, T> {
    about: K,
    /// The read the answer waits for, numbered as reads are started: an
    /// answer to an older read about the same thing (A, then B, then A
    /// again) is not kept.
    asked: u64,
    /// None: not known yet.
    answer: Option<T>,
    at: Instant,
    looking: bool,
}

type Cell<K, T> = Mutex<Option<Kept<K, T>>>;

/// The reads started so far ([`Kept::asked`]).
static ASKED: AtomicU64 = AtomicU64::new(0);

static FOLDERS: Cell<(), Folders> = Mutex::new(None);
static THERE: Cell<PathBuf, bool> = Mutex::new(None);

/// The answer about `about`, as far as it is known. It is read on a
/// worker when there is none yet or it is older than [`LOOK_AGAIN`], and
/// the page is drawn again when it changes. Nothing reads while the page
/// isn't being drawn.
fn kept<K, T>(cell: &'static Cell<K, T>, about: &K, read: fn(&K) -> T) -> Option<T>
where
    K: Clone + PartialEq + Send + 'static,
    T: Clone + PartialEq + Send + 'static,
{
    let (answer, due) = due(cell, about);
    if let Some(asked) = due {
        let about = about.clone();
        std::thread::spawn(move || {
            if note(cell, asked, read(&about)) {
                crate::prefs().redraw();
            }
        });
    }
    answer
}

/// The answer about `about`, as far as it is known, and the number of a
/// read to start for it when one is due.
fn due<K: Clone + PartialEq, T: Clone>(cell: &Cell<K, T>, about: &K) -> (Option<T>, Option<u64>) {
    let mut kept = cell.lock().unwrap_or_else(|e| e.into_inner());
    let known = kept.as_ref().filter(|k| k.about == *about);
    let answer = known.and_then(|k| k.answer.clone());
    if known.is_some_and(|k| k.looking || k.at.elapsed() < LOOK_AGAIN) {
        return (answer, None);
    }
    let asked = ASKED.fetch_add(1, Ordering::Relaxed) + 1;
    *kept = Some(Kept { about: about.clone(), asked, answer: answer.clone(), at: Instant::now(), looking: true });
    (answer, Some(asked))
}

/// Keeps `answer` from read `asked`, if that is the read still waited
/// for. Whether the answer is news.
fn note<K, T: PartialEq>(cell: &Cell<K, T>, asked: u64, answer: T) -> bool {
    let mut kept = cell.lock().unwrap_or_else(|e| e.into_inner());
    match kept.as_mut().filter(|k| k.asked == asked) {
        Some(k) => {
            let news = k.answer.as_ref() != Some(&answer);
            (k.answer, k.at, k.looking) = (Some(answer), Instant::now(), false);
            news
        }
        None => false,
    }
}

/// The folders, once read.
fn folders() -> Option<Folders> {
    kept(&FOLDERS, &(), Folders::read)
}

/// Starts reading the folders as Preferences opens, so the page has them
/// by the time it is shown.
pub fn look_ahead() {
    let _ = folders();
}

/// Whether `folder` can be saved to, as far as is known.
fn there(folder: &Path) -> Option<bool> {
    kept(&THERE, &folder.to_owned(), |folder| save_folder::usable(folder))
}

/// For the lint: reads the folders and looks at `folder` here and now,
/// so the page is drawn with the answers.
#[cfg(test)]
pub(crate) fn look_now(folder: &Path) {
    *FOLDERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Kept { about: (), asked: 0, answer: Some(Folders::read(&())), at: Instant::now(), looking: false });
    *THERE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Kept { about: folder.to_owned(), asked: 0, answer: Some(save_folder::usable(folder)), at: Instant::now(), looking: false });
}

/// For the lint: leaves the folders unread for as long as the guard it
/// gives is kept, so the page is drawn as it is while they are read.
#[cfg(test)]
pub(crate) fn hold_folders() -> Held {
    *FOLDERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Kept { about: (), asked: 0, answer: None, at: Instant::now(), looking: true });
    Held
}

/// The folders held unread ([`hold_folders`]); dropped, they are read
/// again when next drawn.
#[cfg(test)]
pub(crate) struct Held;

#[cfg(test)]
impl Drop for Held {
    fn drop(&mut self) {
        *FOLDERS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer to a read about a folder asked about again since (A,
    /// then B, then A) is not kept: the newer read's is. Kept, a folder
    /// found missing by the first read would stay marked missing.
    #[test]
    fn a_late_answer_about_a_folder_asked_about_again_is_not_kept() {
        static CELL: Cell<PathBuf, bool> = Mutex::new(None);
        let (a, b) = (PathBuf::from("/media/ada/Scratch Disk"), PathBuf::from("/home/ada/Papers"));
        let first = due(&CELL, &a).1.expect("a read of A");
        due(&CELL, &b).1.expect("a read of B");
        let again = due(&CELL, &a).1.expect("a read of A again");
        assert!(!note(&CELL, first, false), "the first read's answer kept");
        assert_eq!(due(&CELL, &a), (None, None), "still waiting for the newer read");
        assert!(note(&CELL, again, true));
        assert_eq!(due(&CELL, &a), (Some(true), None));
    }
}
