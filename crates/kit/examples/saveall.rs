//! The question about several unsaved documents (`ask_to_save_all`) in
//! each of its states, for pictures and a look by eye. Its saves are made
//! up: nothing is written, and each row is answered as its scene says.
//!
//! `saveall SCENE`, where SCENE is one of
//! - asking: `ask` (some never saved), `one-new` (one never saved),
//!   `in-place` (every one has a file), `missing` (the chosen folder is
//!   gone), `many` (the list scrolls), `long` (long names), `viewer` (a
//!   picture saved beside its original), `mail` (messages saved as
//!   drafts), `close` (before closing);
//! - saving: `saving` (the third row held, the bar with sizes),
//!   `saving-failed` (the second row failed, the third held);
//! - the report: `failed` (two of five), `failed-all`, `failed-one`,
//!   `stopped` (Stop pressed after a failure, the rest never tried).
//!
//! The rows' folders are under `$HOME` (Documents, Desktop and Plans):
//! make them in the test desktop's home first, so Documents is named in
//! the person's language. `OLO_LANGUAGE=de` says it in German, the
//! documents' names too.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use olo_kit::{
    SharedString,
    app_kit::Messenger,
    save_folder::SaveFolder,
    widgets::{
        Goes, Kind, Leaving, Report, SaveAll, SaveAllEvent, UnsavedDoc, ask_to_save_all,
        alert::save_all::{Choice, SaveAllMessage},
    },
};

/// How a row's save is answered.
#[derive(Clone, Copy)]
enum Then {
    /// Saved where its row says.
    Saved,
    /// Saved as the untitled document of this number, with this ending:
    /// its own name was taken meanwhile.
    SavedAs(usize, &'static str),
    /// Failed, as the system says.
    Fails(io::ErrorKind),
    /// Failed: its folder is on a share that isn't connected.
    Gone(&'static str),
    /// Failed: the file isn't the one its window read.
    Changed,
    /// Never answered: the run waits on it, so the window shows it saving.
    Held,
    /// Stop is pressed while it saves, and then it is saved.
    StopThenSaved,
}

struct Scene {
    app: &'static str,
    leaving: Leaving,
    kind: Kind,
    docs: Vec<UnsavedDoc>,
    folder: Option<SaveFolder>,
    note: Option<SharedString>,
    /// How each row's save is answered; none: the scene only asks.
    answers: Vec<Then>,
}

fn german() -> bool {
    std::env::var("OLO_LANGUAGE").is_ok_and(|l| l == "de")
}

/// A document's or a folder's name in the picture's language: data, as a
/// person's own names are.
fn n(en: &'static str, de: &'static str) -> &'static str {
    if german() { de } else { en }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn documents() -> PathBuf {
    home().join("Documents")
}

fn plans() -> PathBuf {
    home().join(n("Plans", "Pläne"))
}

fn doc(id: u64, name: &str, goes: Goes, bytes: u64) -> UnsavedDoc {
    UnsavedDoc { id, name: name.to_owned().into(), goes, bytes: Some(bytes) }
}

/// A document with a file, at `path`.
fn in_place(id: u64, path: PathBuf, bytes: u64) -> UnsavedDoc {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    doc(id, &name, Goes::InPlace(path), bytes)
}

/// A document never saved, “Untitled N”, saved in Documents as `file`.
fn untitled(id: u64, number: usize, ending: &str, bytes: u64) -> UnsavedDoc {
    let name = olo_kit::save_folder::untitled(number);
    let file = documents().join(format!("{name}.{ending}"));
    doc(id, &name, Goes::NewFile(file), bytes)
}

fn notes() -> UnsavedDoc {
    in_place(1, documents().join(n("Notes for the Week.txt", "Notizen der Woche.txt")), 120_000)
}

fn budget() -> UnsavedDoc {
    in_place(2, plans().join("budget-2027.md"), 90_000)
}

/// Five documents, three never saved: picture 1.
fn five() -> Vec<UnsavedDoc> {
    vec![notes(), budget(), untitled(3, 3, "md", 400_000), untitled(4, 4, "md", 150_000), untitled(5, 5, "rtf", 120_000)]
}

fn styled_edit(docs: Vec<UnsavedDoc>, answers: Vec<Then>) -> Scene {
    Scene { app: "StyledEdit", leaving: Leaving::Quitting, kind: Kind::Documents, docs, folder: Some(SaveFolder { dir: documents(), missing: None }), note: None, answers }
}

fn scene(name: &str) -> Option<Scene> {
    use Then::*;
    Some(match name {
        "ask" => styled_edit(five(), Vec::new()),
        "one-new" => styled_edit(vec![notes(), budget(), untitled(3, 3, "md", 400_000)], Vec::new()),
        "in-place" => styled_edit(vec![notes(), budget(), in_place(3, home().join("Desktop").join("standup.txt"), 2_000)], Vec::new()),
        "missing" => Scene { folder: Some(SaveFolder { dir: documents(), missing: Some(home().join("Scratch")) }), ..styled_edit(five(), Vec::new()) },
        "many" => {
            let mut docs = five();
            docs.extend((6..=14).map(|i| untitled(i, i as usize, "md", 10_000)));
            styled_edit(docs, Vec::new())
        }
        "long" => {
            let garden = n("Budget for the community garden, spring and summer 2027.md", "Budget für den Gemeinschaftsgarten, Frühjahr und Sommer 2027.md");
            let minutes = n("Minutes of the residents’ association, November 2026", "Protokoll der Eigentümerversammlung, November 2026");
            let docs = vec![
                notes(),
                in_place(2, plans().join(garden), 40_000),
                doc(3, &format!("{minutes}.txt"), Goes::Beside(documents().join(format!("{minutes}.rtf"))), 40_000),
            ];
            // (StyledEdit's own sentence for a document its file can't
            // hold, which it gives whole from stage 1b. Here its words
            // are data.)
            let note = n(
                "StyledEdit can’t save 1 document in its own file, so it is saved beside the original as the Rich Text file shown.",
                "StyledEdit kann 1 Dokument nicht in seiner eigenen Datei sichern, daher wird es neben dem Original unter dem gezeigten Namen als Rich Text gesichert.",
            );
            Scene { note: Some(note.into()), ..styled_edit(docs, Vec::new()) }
        }
        "close" => Scene { leaving: Leaving::Closing, ..styled_edit(vec![notes(), budget(), untitled(3, 3, "md", 400_000)], Vec::new()) },
        "viewer" => {
            let pictures = home().join(n("Pictures", "Bilder"));
            let harbour = pictures.join(n("Harbour at dusk.heic", "Hafen am Abend.heic"));
            let copy = pictures.join(n("Harbour at dusk copy.png", "Hafen am Abend Kopie.png"));
            let docs = vec![in_place(1, pictures.join("IMG_2041.jpg"), 3_000_000), doc(2, &harbour.file_name().unwrap().to_string_lossy(), Goes::Beside(copy), 9_000_000)];
            Scene {
                app: "Viewer",
                leaving: Leaving::Quitting,
                kind: Kind::Files,
                docs,
                folder: None,
                // (Viewer's own sentence, which it gives whole: Viewer
                // asks this way in stage 2. Here its words are data.)
                note: Some(n("Viewer can’t write HEIC, so that picture is saved beside the original as the PNG shown.", "Viewer kann HEIC nicht schreiben, daher wird dieses Bild neben dem Original unter dem gezeigten Namen als PNG gesichert.").into()),
                answers: Vec::new(),
            }
        }
        "mail" => {
            let drafts: SharedString = olo_kit::words::tr("Drafts").into();
            let docs = vec![
                UnsavedDoc { id: 1, name: n("Minutes for Thursday", "Protokoll für Donnerstag").into(), goes: Goes::To(drafts.clone()), bytes: None },
                UnsavedDoc { id: 2, name: olo_kit::words::tr("New Message").into(), goes: Goes::To(drafts.clone()), bytes: None },
                UnsavedDoc { id: 3, name: n("Re: The boiler", "Re: Die Heizung").into(), goes: Goes::To(drafts), bytes: None },
            ];
            Scene { app: "Mail", leaving: Leaving::Quitting, kind: Kind::Messages, docs, folder: None, note: None, answers: Vec::new() }
        }
        "saving" => styled_edit(five(), vec![Saved, Saved, Held]),
        "saving-failed" => styled_edit(five(), vec![Saved, Fails(io::ErrorKind::StorageFull), Held]),
        "failed" => styled_edit(five(), vec![Saved, Gone("Shared"), Saved, Fails(io::ErrorKind::StorageFull), SavedAs(6, "rtf")]),
        "failed-all" => styled_edit(vec![notes(), budget()], vec![Changed, Gone("Shared")]),
        "failed-one" => styled_edit(five(), vec![Saved, Saved, Saved, Saved, Fails(io::ErrorKind::PermissionDenied)]),
        "stopped" => styled_edit(five(), vec![Saved, Gone("Shared"), StopThenSaved]),
        _ => return None,
    })
}

/// The question's window, to tell it what a person or a failing disk
/// would.
static QUESTION: OnceLock<Messenger<SaveAllMessage>> = OnceLock::new();
/// Saves held open: dropped, a report says its row was left.
static HELD: Mutex<Vec<Report>> = Mutex::new(Vec::new());

fn tell(said: SaveAllMessage) {
    if let Some(question) = QUESTION.get() {
        question.send(said);
    }
}

/// Answers a row's save as its scene says.
fn answer(report: Report, then: Then, goes: &Goes) {
    let path = match goes {
        Goes::InPlace(p) | Goes::NewFile(p) | Goes::Beside(p) => p.clone(),
        Goes::To(_) => PathBuf::new(),
    };
    match then {
        Then::Saved => report.saved(path),
        Then::SavedAs(number, ending) => report.saved(path.with_file_name(format!("{}.{ending}", olo_kit::save_folder::untitled(number)))),
        Then::Fails(kind) => {
            let at = if matches!(goes, Goes::InPlace(_)) { path.clone() } else { path.parent().map_or_else(PathBuf::new, Path::to_owned) };
            report.failed(&at, &io::Error::from(kind))
        }
        // (Which share a folder is on is read from the system's mounts,
        // which a made-up folder isn't on: worded as `Report::failed`
        // words it for a folder on that share.)
        Then::Gone(share) => {
            let folder = olo_kit::save_folder::name(path.parent().unwrap_or(&path));
            report.failed_as(olo_kit::tr!("“{0}” is on “{1}”, which isn’t connected.", folder, share));
        }
        Then::Changed => report.failed_because(olo_kit::widgets::Reason::ChangedOutside),
        Then::Held => {
            report.wrote(200_000);
            HELD.lock().unwrap_or_else(|e| e.into_inner()).push(report);
        }
        Then::StopThenSaved => {
            tell(SaveAllMessage::ShowSaving);
            tell(SaveAllMessage::Choose(Choice::Stop));
            report.saved(path);
        }
    }
}

fn main() {
    let wanted = std::env::args().nth(1).unwrap_or_else(|| "ask".to_owned());
    olo_kit::run("olo.saveall-example", move |app| {
        // (Made here, once the kit has the language: “Untitled 3” and
        // “Drafts” in the person's words.)
        let Some(scene) = scene(&wanted) else {
            eprintln!("saveall: no scene “{wanted}”");
            std::process::exit(2);
        };
        let press = !scene.answers.is_empty();
        let rows: Vec<(u64, Goes, Then)> = scene.docs.iter().zip(scene.answers.iter().chain(std::iter::repeat(&Then::Saved))).map(|(d, then)| (d.id, d.goes.clone(), *then)).collect();
        let ask = SaveAll { app: scene.app, leaving: scene.leaving, kind: scene.kind, docs: scene.docs, folder: scene.folder, note: scene.note };
        // What the question tells the app comes to its looper; each save
        // is answered on a worker, as an app's writer would.
        let app = Messenger::new(app.looper().handle(), move |_, event| match event {
            SaveAllEvent::Save(report) => {
                if let Some((_, goes, then)) = rows.iter().find(|(id, ..)| *id == report.id()) {
                    let (then, goes) = (*then, goes.clone());
                    std::thread::spawn(move || answer(report, then, &goes));
                }
            }
            SaveAllEvent::Done(answer) => eprintln!("saveall: {answer:?}"),
        });
        // (Worded on a worker: the words name the usual folders, read
        // from the disk.)
        std::thread::spawn(move || {
            let window = ask_to_save_all(ask, app);
            let _ = QUESTION.set(window.messenger());
            if press {
                tell(SaveAllMessage::Choose(Choice::SaveAll));
            }
        });
    });
}
