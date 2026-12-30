//! StyledEdit: the folder its new documents are saved in.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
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
    let usable = there(ui, chosen.as_deref());
    let missing = chosen.as_deref().filter(|_| usable == Some(false)).map(name);
    let own_name = folders.as_ref().map_or_else(|| tr("Documents").to_owned(), |f| f.usual.name(&f.own));
    // (The page's Defaults puts the folder back. A Reset on its one box
    // would say the same thing twice.)
    ui.bbox_with_reset("Saving", false, |ui| {
        let label = "Save new documents in:";
        let divider = crate::form::divider_for(&[label]);
        // Edit ▸ Undo names the control, as it does for every labelled one.
        let step = format!("“{}”", olo_kit::words::label_name(tr(label)));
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
    fn read() -> Folders {
        Folders { usual: Usual::read(), own: save_folder::documents() }
    }
}

// The menu can open before the first read. Hold on to the previous
// contents during a refresh, including the folder used as a fallback.
struct MenuRead {
    folders: Option<Folders>,
    at: Instant,
    reading: bool,
}

static FOLDERS: Mutex<Option<MenuRead>> = Mutex::new(None);
#[cfg(test)]
static CHECKED: Mutex<Option<(PathBuf, bool)>> = Mutex::new(None);

fn folders() -> Option<Folders> {
    let mut stored = FOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    let folders = stored.as_ref().and_then(|stored| stored.folders.clone());
    if stored.as_ref().is_some_and(|s| s.reading || s.at.elapsed() < LOOK_AGAIN) {
        return folders;
    }
    let at = Instant::now();
    *stored = Some(MenuRead { folders: folders.clone(), at, reading: true });
    drop(stored);
    std::thread::spawn(move || {
        let folders = Folders::read();
        let mut stored = FOLDERS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(read) = stored.as_mut().filter(|s| s.at == at) else { return };
        let changed = read.folders.as_ref() != Some(&folders);
        *read = MenuRead { folders: Some(folders), at: Instant::now(), reading: false };
        drop(stored);
        if changed {
            crate::prefs().redraw();
        }
    });
    folders
}

/// Starts reading the folders as Preferences opens, so the page has them
/// by the time it is shown.
pub fn look_ahead() {
    let _ = folders();
}

/// The window owns the only lasting reference. Changing the choice or closing
/// the window ends the watch. An old read can only answer for its own choice.
struct Choice {
    path: PathBuf,
    usable: Mutex<Option<bool>>,
    check: mpsc::SyncSender<()>,
}

fn there(ui: &mut Ui, folder: Option<&Path>) -> Option<bool> {
    let panel = ui.cx.messenger();
    let slot = ui.cx.window_state::<Option<Arc<Choice>>>();
    if slot.as_ref().map(|c| c.path.as_path()) != folder {
        *slot = folder.map(|path| {
            let (check, changes) = mpsc::sync_channel(1);
            #[cfg(not(test))]
            let initial = None;
            #[cfg(test)]
            let initial = CHECKED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(p, _)| p == path).map(|(_, usable)| *usable);
            let choice = Arc::new(Choice { path: path.to_owned(), usable: Mutex::new(initial), check });
            let current = Arc::downgrade(&choice);
            let path = choice.path.clone();
            std::thread::spawn(move || {
                // Moving a disk's folder can leave every folder inside it intact.
                // Follow the components before looking up the complete path.
                let dirs = path.ancestors().take_while(|p| p.parent().is_some()).map(Path::to_owned);
                let target = path.clone();
                let notify = current.clone();
                let _watch = olo_kit::watch::watch_dir_entries(dirs, &[], move |paths| {
                    if paths.contains(&target)
                        && let Some(choice) = notify.upgrade()
                    {
                        let _ = choice.check.try_send(());
                    }
                });
                loop {
                    let usable = save_folder::usable(&path);
                    let Some(choice) = current.upgrade() else { return };
                    let before = choice.usable.lock().unwrap_or_else(|e| e.into_inner()).replace(usable);
                    drop(choice);
                    if before != Some(usable) && !panel.send(crate::PanelMsg::Redraw) {
                        return;
                    }
                    if changes.recv().is_err() {
                        return;
                    }
                }
            });
            choice
        });
    }
    *slot.as_ref()?.usable.lock().unwrap_or_else(|e| e.into_inner())
}

/// For the lint: reads the folders and looks at `folder` here and now,
/// so the page is drawn with the answers.
#[cfg(test)]
pub(crate) fn look_now(folder: &Path) {
    *FOLDERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(MenuRead { folders: Some(Folders::read()), at: Instant::now(), reading: false });
    *CHECKED.lock().unwrap_or_else(|e| e.into_inner()) = Some((folder.to_owned(), save_folder::usable(folder)));
}

/// For the lint: leaves the folders unread for as long as the guard it
/// gives is kept, so the page is drawn as it is while they are read.
#[cfg(test)]
pub(crate) fn hold_folders() -> Held {
    *FOLDERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(MenuRead { folders: None, at: Instant::now(), reading: true });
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
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{WindowOptions, lint};
    use std::fs;

    fn in_private_home(language: &str) -> bool {
        let mut scratch = None;
        lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(test_dir::new("saving-folder-")).path();
            child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_LANGUAGE", language).current_dir(home);
            if let Some(package) = std::env::var_os("CARGO_MANIFEST_DIR") {
                child.env("CARGO_MANIFEST_DIR", package);
            }
        })
        .is_none()
    }

    #[test]
    fn undo_names_the_save_folder_and_other_fields_without_their_colons() {
        if !in_private_home("fr") {
            return;
        }
        let _lint = lint::Lint::new();
        fs::create_dir("Documents").unwrap();
        look_now(&std::env::current_dir().unwrap());
        let undo = |panel: crate::Panel, field| {
            crate::set_for_tests(crate::lint::fresh_prefs());
            let (w, h) = panel.design();
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| crate::PanelView::new(panel, Settings::default(), cx));
            lint::settle(&window);
            crate::lint::click(&window, "ComboBox", field);
            assert!(lint::drawn(&window, |cx| olo_kit::menu::choose_shown(cx, "1")), "{field}");
            window.close();
            crate::prefs().history.undo_label()
        };
        for (lang, folder, mode) in [("fr", "Enregistrer les nouveaux documents dans", "Mode par défaut"), ("zh-Hans", "新文档保存到", "默认模式")] {
            olo_kit::words::set(lang);
            let labels = [undo(crate::Panel::StyledEdit, folder), undo(crate::Panel::Windows, mode)];
            assert_eq!(labels, [folder, mode].map(|name| olo_kit::tr!("Undo {}", format!("“{name}”"))));
        }
    }

    #[test]
    fn saving_follows_the_chosen_folder_while_the_pane_is_open() {
        if !in_private_home("en") {
            return;
        }
        let _lint = lint::Lint::new();
        let home = std::env::current_dir().unwrap();
        let disk = home.join("Disk");
        let away = home.join("Away");
        let folder = disk.join("Projects/Papers");
        let mut settings = Settings::default();
        assert!(save_folder::choose(&mut settings, ENTRY, Some(&folder)));
        crate::set_for_tests(crate::Prefs { settings: Some(settings.clone()), ..crate::lint::fresh_prefs() });
        let panel = crate::Panel::StyledEdit;
        let at = panel.sections().iter().position(|s| s.name == "Saving").unwrap();
        let (w, h) = panel.design();
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| crate::PanelView::at(panel, at, settings, cx));
        crate::prefs().windows.push(crate::Shown::Panel(panel, window.clone()));
        window.messenger().send(crate::PanelMsg::Redraw);
        let warning = |missing: Option<&'static str>| {
            let what = if missing.is_some() { "the missing folder warning" } else { "the warning to clear" };
            lint::until_drawn(&window, what, move |_, cx| {
                let tree = olo_kit::agent::tree(cx);
                let shown = tree.nodes.iter().filter_map(|n| n.name.as_deref()).find_map(|s| s.strip_prefix('“')?.split_once("” can’t be found"));
                shown.map(|(name, _)| name) == missing
            });
        };
        warning(Some("Papers"));
        fs::create_dir_all(&folder).unwrap();
        warning(None);
        fs::rename(&disk, &away).unwrap();
        warning(Some("Papers"));
        fs::rename(&away, &disk).unwrap();
        warning(None);
        fs::remove_dir(&folder).unwrap();
        warning(Some("Papers"));

        let choose = |path: &Path| {
            let mut prefs = crate::prefs();
            assert!(save_folder::choose(prefs.settings.as_mut().unwrap(), ENTRY, Some(path)));
            prefs.redraw();
        };
        choose(&home.join("Letters"));
        warning(Some("Letters"));
        choose(&folder);
        warning(Some("Papers"));
        fs::create_dir(&folder).unwrap();
        warning(None);
        window.close();
    }
}
