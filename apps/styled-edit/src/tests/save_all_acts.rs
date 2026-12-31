//! Quit and Close All with several documents unsaved: one question, the
//! rows saved where they say, and nothing written over a file StyledEdit
//! didn't write. Each test runs StyledEdit as a program of its own, with
//! a folder for new documents and a state folder of the test's own, and
//! presses the question's buttons by name, where an agent finds them.

use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

use olo_kit::{WindowHandle, notify::NoteEvent, widgets::SaveAllQuestion};

use super::*;
use crate::{Panel, file_name, lock, save_all::tests_seam};

/// Run each test in English. The child keeps save receipts and the file
/// panel's recent folders in private state and settings directories.
fn own_program(test: &str) -> bool {
    let mut config = None;
    olo_kit::lint::own_program_in_own_state(&format!("tests::save_all_acts::{test}"), |child| {
        let dir = config.insert(crate::test_dir::new("se-places-"));
        child.env("OLO_LANGUAGE", "en").env("XDG_CONFIG_HOME", dir.path());
    })
}

/// StyledEdit running, and what a test hears of it.
struct App {
    ended: mpsc::Receiver<()>,
    questions: mpsc::Receiver<WindowHandle<SaveAllQuestion>>,
    acts: mpsc::Receiver<&'static str>,
    notes: mpsc::Receiver<tests_seam::Shown>,
    folders: mpsc::Receiver<(PathBuf, &'static str)>,
    /// Each document's own question, by its name.
    own: mpsc::Receiver<String>,
    /// The folder for new documents, where the test's files are.
    dir: PathBuf,
    _scratch: tempfile::TempDir,
}

impl App {
    fn start() -> App {
        let questions = tests_seam::listen(&tests_seam::ASKED);
        let acts = tests_seam::listen(&tests_seam::ENDED);
        let notes = tests_seam::listen(&tests_seam::NOTES);
        let folders = tests_seam::listen(&tests_seam::FOLDERS);
        let own = tests_seam::listen(&tests_seam::ASKED_ONE);
        let ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().canonicalize().unwrap();
        let app = App { ended, questions, acts, notes, folders, own, dir, _scratch: scratch };
        app.new_documents_in(&app.dir);
        app
    }

    /// New documents go to `dir` from now, once the app has read it: the
    /// language its numbers were read in.
    fn new_documents_in(&self, dir: &Path) -> &'static str {
        to_hub(ToHub::FolderChosen(Some(dir.to_owned())));
        self.folder_read(dir)
    }

    fn folder_read(&self, dir: &Path) -> &'static str {
        loop {
            let (read, language) = self.folders.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the folder for new documents to be read");
            if read == dir {
                return language;
            }
        }
    }

    /// The question the act asks, drawn.
    fn question(&self) -> WindowHandle<SaveAllQuestion> {
        let question = self.questions.recv_timeout(HANG_GUARD).expect("StyledEdit asked no question");
        olo_kit::lint::settle(&question);
        question
    }

    /// A document's own question is up, about `name`, saying `asks`.
    fn asked_about(&self, name: &str, asks: &str) {
        let asked = self.own.recv_timeout(HANG_GUARD).expect("no document asked about its changes");
        assert_eq!(asked, name);
        assert!(says(asks), "{:?}", said());
    }

    /// How the act ended.
    fn act_ended(&self) -> &'static str {
        self.acts.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the act to end")
    }

    /// The run's failure report is up, and the act waits for it.
    fn reported(&self) {
        assert_eq!(self.act_ended(), "reported", "the act didn’t wait for its failure report");
    }

    /// The notice of saved files, and its receipt.
    fn notice(&self) -> tests_seam::Shown {
        self.notes.recv_timeout(HANG_GUARD).expect("StyledEdit sent no notice")
    }

    /// StyledEdit has quit.
    fn quit_done(&self) {
        self.ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t quit");
    }

    /// A file of the test's, with `text`.
    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    /// A Rich Text file StyledEdit saved, `text` in it, and its window,
    /// which read nothing else.
    fn saved_rich(&self, name: &str, text: &'static str) -> (PathBuf, WindowHandle<DocView>) {
        let path = self.dir.join(name);
        let before = documents().len();
        to_hub(ToHub::NewRich);
        let window = documents().into_iter().nth(before).expect("File ▸ New Rich Text opened no window").1;
        let to = path.clone();
        on(&window, move |d, cx| {
            typed(d, text);
            d.save(Some(to), After::Nothing, cx);
        });
        settled(&window, "saved as Rich Text");
        (path, window)
    }
}

/// Another program's file, put at `at` whole, as an editor saves.
fn put_bytes(at: &Path, bytes: Vec<u8>) {
    let new = at.with_extension("new");
    std::fs::write(&new, bytes).unwrap();
    std::fs::rename(&new, at).unwrap();
}

/// Opens a file the app reads on a worker first (Rich Text, Word,
/// OpenDocument), as the app does, and returns its window: the file's
/// own when it opens as itself, else the copy's.
fn opened_rich(path: &Path) -> WindowHandle<DocView> {
    let before = documents().len();
    let (release, answered) = hold_import();
    to_hub(ToHub::Open(path.to_owned()));
    imported(release, answered);
    let window = documents().into_iter().nth(before).expect("the app opened no document").1;
    settled(&window, "read");
    window
}

/// The question's close box, which stops the saves while they run.
fn stop(question: &WindowHandle<SaveAllQuestion>) {
    question.with(|cx| cx.request_close());
    olo_kit::lint::nodes(question);
}

/// Every name the question shows, as agents read it.
fn shown(question: &WindowHandle<SaveAllQuestion>) -> Vec<String> {
    olo_kit::lint::settle(question);
    olo_kit::lint::nodes(question).into_iter().flat_map(|n| [n.name.map(|s| s.to_string()), n.value.map(|s| s.to_string())]).flatten().collect()
}

fn shows(question: &WindowHandle<SaveAllQuestion>, text: &str) -> bool {
    shown(question).iter().any(|line| line.contains(text))
}

/// Presses the question's button named `name` as a person would, where
/// agents find it: the pointer there, the button down and up.
fn press(question: &WindowHandle<SaveAllQuestion>, name: &str) {
    olo_kit::lint::settle(question);
    let nodes = olo_kit::lint::nodes(question);
    let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no button named {name} in {:?}", shown(question)));
    assert!(button.enabled, "{name} can’t be pressed");
    let at = olo_kit::point(olo_kit::px(button.x + button.width / 2.0), olo_kit::px(button.y + button.height / 2.0));
    let queued = |ask: fn(&mut olo_kit::WindowCx, olo_kit::Point<olo_kit::Pixels>) -> mpsc::Receiver<()>| {
        let (tx, rx) = mpsc::channel();
        question.with(move |cx| {
            let _ = tx.send(ask(cx, at));
        });
        let taken = rx.recv_timeout(HANG_GUARD).expect("the question answers");
        taken.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the display to take the input");
    };
    queued(|cx, at| cx.headless_move(at, None, Default::default()));
    queued(|cx, at| cx.headless_button(at, olo_kit::MouseButton::Left, true));
    queued(|cx, at| cx.headless_button(at, olo_kit::MouseButton::Left, false));
    // (Anything asked of the question from here comes after the press.)
    olo_kit::lint::nodes(question);
}

/// Presses button `b` of the window `cx` is, as a person would: the
/// pointer there, the button down and up. Told once the display has put
/// each of them on the looper's queue (`pressed`).
fn press_node(cx: &mut olo_kit::WindowCx, b: &olo_kit::commands::UiNode) -> Vec<mpsc::Receiver<()>> {
    let at = olo_kit::point(olo_kit::px(b.x + b.width / 2.0), olo_kit::px(b.y + b.height / 2.0));
    vec![cx.headless_move(at, None, Default::default()), cx.headless_button(at, olo_kit::MouseButton::Left, true), cx.headless_button(at, olo_kit::MouseButton::Left, false)]
}

/// The press of `name` in the one window that took it, waited for: what
/// is asked of any window from here comes after it.
fn pressed(presses: Vec<Vec<mpsc::Receiver<()>>>, name: &str) {
    assert_eq!(presses.len(), 1, "no one window shows {name}: {:?}", said());
    for taken in presses.into_iter().flatten() {
        taken.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the display to take the input");
    }
}

/// Presses the button named `name` in the one window of the program
/// that has one (a document's own question), as a person would.
fn press_in_alert(name: &'static str) {
    // (Drawn first: a button is found where it is drawn.)
    said();
    let presses = olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
        cx.flush_then(move |cx| {
            let tree = olo_kit::agent::tree(cx);
            if let Some(b) = tree.nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)) {
                let _ = reply.send(press_node(cx, b));
            }
        });
    });
    pressed(presses, name);
}

/// Presses the button named `name` in the one window that says `text`
/// (an alert, beside a question with buttons of the same names).
pub(super) fn press_in_alert_saying(text: String, name: &'static str) {
    said();
    let presses = olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
        let text = text.clone();
        cx.flush_then(move |cx| {
            let tree = olo_kit::agent::tree(cx);
            if tree.nodes.iter().any(|n| n.name.as_deref().is_some_and(|said| said.contains(&text)))
                && let Some(b) = tree.nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name))
            {
                let _ = reply.send(press_node(cx, b));
            }
        });
    });
    pressed(presses, name);
}

/// Presses the button named `name` in a document's own question: the
/// one window that shows Don’t Save too (a document's toolbar has a Save
/// of its own).
fn press_in_own_question(name: &'static str) {
    said();
    let presses = olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
        cx.flush_then(move |cx| {
            let tree = olo_kit::agent::tree(cx);
            let button = |n: &str| tree.nodes.iter().find(|b| b.role == "Button" && b.name.as_deref() == Some(n));
            if button("Don’t Save").is_some()
                && let Some(b) = button(name)
            {
                let _ = reply.send(press_node(cx, b));
            }
        });
    });
    pressed(presses, name);
}

#[test]
fn clicking_bold_keeps_typing_in_the_document() {
    if !own_program("clicking_bold_keeps_typing_in_the_document") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.txt", ""));
    let click = olo_kit::lint::drawn(&window, |cx| {
        let tree = olo_kit::agent::tree(cx);
        let bold = tree.nodes.iter().find(|n| n.role == "ToggleButton" && n.name.as_deref() == Some("Bold")).expect("the Bold tool");
        press_node(cx, bold)
    });
    pressed(vec![click], "Bold");
    olo_kit::lint::drawn(&window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("Notes".into())));
    assert_eq!(on(&window, |d, _| (d.doc.text().to_owned(), d.doc.style_at(0).bold)), ("Notes".into(), true));
    close_what_is_left();
    app.quit_done();
}

/// A new document's window, made as File ▸ New makes it, with `text`.
fn new_document(text: &'static str) -> WindowHandle<DocView> {
    let before = documents().len();
    to_hub(ToHub::New);
    let window = documents().into_iter().nth(before).expect("File ▸ New opened no window").1;
    if !text.is_empty() {
        on(&window, move |d, _| typed(d, text));
    }
    window
}

#[test]
fn pasting_text_has_its_own_undo_and_redo() {
    if !own_program("pasting_text_has_its_own_undo_and_redo") {
        return;
    }
    let app = App::start();
    let window = new_document("");
    let type_text = |text: &'static str| olo_kit::lint::drawn(&window, move |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(text.into())));
    let label = |command: &'static str| {
        on(&window, move |d, _| {
            let menus = crate::doc_menus(&d.shared.common(), d, crate::style::c(crate::theme::palette().document_text));
            menus.iter().find_map(|m| m.find_action(command)).unwrap().label.to_string()
        })
    };
    type_text("a");
    on(&window, |d, cx| olo_kit::editor::paste_read(d, 0, ClipboardItem::new_string("b".into()), cx));
    let undo = label("undo");
    type_text("c");
    let step = |command: &'static str| {
        on(&window, move |d, cx| {
            d.command(command, cx);
            d.doc.text().to_owned()
        })
    };
    let back = [step("undo"), step("undo")];
    let redo = label("redo");
    let forward = [step("redo"), step("redo")];
    close_what_is_left();
    app.quit_done();
    assert_eq!((undo.as_str(), redo.as_str()), ("Undo Paste", "Redo Paste"));
    assert_eq!(back, ["ab", "a"]);
    assert_eq!(forward, ["ab", "abc"]);
}

#[test]
fn typing_across_a_save_keeps_the_saved_revision_reachable() {
    if !own_program("typing_across_a_save_keeps_the_saved_revision_reachable") {
        return;
    }
    let app = App::start();
    let path = app.file("Notes.txt", "Ready");
    let window = opened(&path);
    on(&window, |d, _| d.editor.select(d.doc.text(), 5..5));
    let insert = |s: &'static str| olo_kit::lint::drawn(&window, move |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(s.into())));
    let step = |command: &'static str| {
        on(&window, move |d, cx| {
            assert!(d.command(command, cx));
            (d.doc.text().to_owned(), d.may_run("save"))
        })
    };

    insert("A");
    let release = hold_next(&window);
    on(&window, |d, cx| assert!(d.command("save", cx)));
    insert("B");
    release.send(()).unwrap();
    settled(&window, "saving the first letter");
    assert_eq!(text_in(&path), "ReadyA");
    assert_eq!(on(&window, |d, _| (d.doc.text().to_owned(), d.may_run("save"))), ("ReadyAB".into(), true));
    assert_eq!(step("undo"), ("ReadyA".into(), false));
    assert_eq!(step("undo"), ("Ready".into(), true));
    assert_eq!(step("redo"), ("ReadyA".into(), false));
    assert!(on(&window, |d, cx| d.close_requested(cx)), "Close asked to save the file already on disk");

    // Save an earlier revision while the user moves forward again.
    step("undo");
    let release = hold_next(&window);
    on(&window, |d, cx| assert!(d.command("save", cx)));
    step("redo");
    release.send(()).unwrap();
    settled(&window, "saving after Undo");
    assert_eq!(text_in(&path), "Ready");
    assert!(on(&window, |d, _| d.may_run("save")));
    assert_eq!(step("undo"), ("Ready".into(), false));
    close_what_is_left();
    app.quit_done();
}

#[test]
fn undo_back_to_a_new_document_keeps_only_real_unsaved_changes() {
    if !own_program("undo_back_to_a_new_document_keeps_only_real_unsaved_changes") {
        return;
    }
    let app = App::start();
    let fresh = new_document("");
    let wrapped = new_document("");
    on(&wrapped, |d, cx| assert!(d.command("wrap", cx)));
    to_hub(ToHub::NewRich);
    let paragraph = documents().last().unwrap().1.clone();
    on(&paragraph, |d, cx| assert!(d.command("align-center", cx)));
    let header = new_document("");
    on(&header, |d, _| {
        d.doc.page = Some(doc::Page { header: ["Notes".into(), String::new(), String::new()], ..Default::default() });
        d.doc.layout_changed();
    });
    let (go, done) = hold_import();
    to_hub(ToHub::Import(app.file("Empty.md", "")));
    imported(go, done);
    let imported = documents().last().unwrap().1.clone();
    let closes = [&fresh, &wrapped, &paragraph, &header, &imported].map(|window| {
        on(window, |d, cx| {
            typed(d, "x");
            assert!(d.command("undo", cx));
            assert!(d.doc.text().is_empty());
            d.close_requested(cx)
        })
    });
    close_what_is_left();
    app.quit_done();
    assert_eq!(closes, [true, false, false, false, false]);
}

/// The names in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// The text of a Rich Text file, as StyledEdit reads it.
fn rich_text_in(path: &Path) -> String {
    crate::convert::from_rich(olo_richtext::read_rtf(&std::fs::read(path).unwrap()).unwrap()).unwrap().0
}

/// A file's extended attributes, by name.
fn attributes_of(path: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut names = vec![0u8; 4096];
    // SAFETY: a valid C string and a buffer of the length given.
    let len = unsafe { libc::listxattr(c.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    assert!(len >= 0, "{:?}", std::io::Error::last_os_error());
    names.truncate(len as usize);
    let mut all: Vec<(Vec<u8>, Vec<u8>)> = names
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|name| {
            let cname = std::ffi::CString::new(name).unwrap();
            let mut value = vec![0u8; 65536];
            // SAFETY: valid C strings and a buffer of the length given.
            let len = unsafe { libc::getxattr(c.as_ptr(), cname.as_ptr(), value.as_mut_ptr().cast(), value.len()) };
            assert!(len >= 0, "{:?}", std::io::Error::last_os_error());
            value.truncate(len as usize);
            (name.to_vec(), value)
        })
        .collect();
    all.sort();
    all
}

/// Another program's Rich Text file, with `text`.
fn theirs_rtf(text: &str) -> Vec<u8> {
    format!("{{\\rtf1\\ansi {text}\\par}}").into_bytes()
}

/// The question names where each document goes: in place, beside its
/// original under the next free name, or as a new file; and the one
/// sentence says why some go beside their own files. Save All writes
/// exactly those files: each original kept beside stays the same byte
/// for byte (an old document's styles too), and StyledEdit quits. Its
/// notice names the new files, and its receipt holds them. Before, Quit
/// asked about each window in turn, and a window over a Rich Text file
/// another program rewrote, or over an old document, was saved over it.
#[test]
fn save_all_writes_each_document_where_its_row_says() {
    if !own_program("save_all_writes_each_document_where_its_row_says") {
        return;
    }
    let app = App::start();
    let dir = app.dir.clone();
    // A new document: in the folder for new documents.
    new_document("Ideas");
    // Its own Markdown file: in place.
    let notes = app.file("Notes.md", "Notes");
    on(&opened(&notes), |d, _| typed(d, " for today"));
    // Its Rich Text file, rewritten by another program since and read
    // again: beside it, numbered (case 1).
    let (report, window) = app.saved_rich("Report.rtf", "Report");
    put_bytes(&report, theirs_rtf("Their report"));
    let again = report.clone();
    on(&window, move |d, cx| d.load(again, cx));
    settled(&window, "read again");
    on(&window, |d, _| typed(d, " for May"));
    // A Markdown window over a Rich Text file, restored from an older
    // build: beside it, as Markdown (case 2).
    let plan = dir.join("Plan.rtf");
    std::fs::write(&plan, theirs_rtf("Their plan")).unwrap();
    let mut state = unsaved_over(&plan, false);
    state["mode"] = "markdown".into();
    state["edited"] = serde_json::json!(["Plan for June", [{ "len": 13, "style": Style::default() }]]);
    hub(move |hub| hub.restore(serde_json::from_value(serde_json::json!([state])).unwrap()));
    settled(&documents().last().unwrap().1, "restored");
    // An old document, its styles taken off and shown as Markdown:
    // beside it, numbered (E15).
    let minutes = styled(&dir, "Minutes.md");
    on(&opened(&minutes), |d, _| {
        d.doc.restyle(0..6, 0..0, |s| s.bold = false);
        d.choose_language("markdown");
        typed(d, " for Monday");
    });
    // A copy of a Word file: beside the file it came from, as Rich Text.
    let letter = dir.join("Letter.docx");
    let words = [super::Run { len: 6, style: Style::default() }];
    std::fs::write(&letter, olo_richtext::write_docx(&crate::convert::to_rich("Letter", &words, &[], Align::Left)).unwrap()).unwrap();
    on(&opened_rich(&letter), |d, _| typed(d, " to the council"));
    let kept: Vec<(PathBuf, Vec<u8>)> = [&report, &plan, &minutes, &letter].into_iter().map(|p| (p.clone(), std::fs::read(p).unwrap())).collect();
    let attributes = attributes_of(&minutes);
    assert!(!attributes.is_empty(), "the old document has no attributes to keep");

    to_hub(ToHub::Quit);
    let question = app.question();
    for row in ["→ Untitled.md", "→ Report 2.rtf", "→ Plan.md", "→ Minutes 2.md", "→ Letter.rtf"] {
        assert!(shows(&question, row), "no row {row} in {:?}", shown(&question));
    }
    assert!(shows(&question, "StyledEdit can’t save 4 documents in their own files, so they are saved beside the originals under the names shown."), "{:?}", shown(&question));
    press(&question, "Save All");
    let (note, receipt) = app.notice();
    app.quit_done();

    assert_eq!(names_in(&dir), ["Letter.docx", "Letter.rtf", "Minutes 2.md", "Minutes.md", "Notes.md", "Plan.md", "Plan.rtf", "Report 2.rtf", "Report.rtf", "Untitled.md"]);
    assert_eq!(text_in(&dir.join("Untitled.md")), "Ideas");
    assert_eq!(text_in(&notes), "Notes for today");
    assert_eq!(rich_text_in(&dir.join("Report 2.rtf")), "Their report for May");
    assert_eq!(text_in(&dir.join("Plan.md")), "Plan for June");
    assert_eq!(text_in(&dir.join("Minutes 2.md")), "Agenda for Monday");
    assert_eq!(rich_text_in(&dir.join("Letter.rtf")), "Letter to the council");
    for (path, bytes) in kept {
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{path:?} was written over");
    }
    assert_eq!(attributes_of(&minutes), attributes, "the old document lost its attributes");
    let receipt = receipt.expect("the notice has no receipt to show");
    let new = ["Untitled.md", "Report 2.rtf", "Plan.md", "Minutes 2.md", "Letter.rtf"].map(|n| dir.join(n)).to_vec();
    assert_eq!(tests_seam::receipt(&receipt), [(dir.clone(), new)]);
    let show = format!("{}{receipt}", olo_protocol::notifications::SHOW_SAVED);
    assert_eq!(note.runs, [("show".to_owned(), vec![show])]);
}

/// A file another program saved over after it was read is never written
/// over: its row says it changed, the other program's bytes stay, the
/// window stays unsaved and StyledEdit stays open, while the other row
/// is saved. Before, Quit's Save replaced whatever was at the name.
#[test]
fn a_file_changed_outside_is_never_written_over() {
    if !own_program("a_file_changed_outside_is_never_written_over") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    on(&window, |d, _| typed(d, " for today"));
    let ideas = new_document("Ideas");
    put_theirs(&notes, "Their notes")();

    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    app.reported();
    assert!(shows(&question, &olo_kit::tr!("“{}” changed outside this window.", "Notes.md")), "{:?}", shown(&question));
    assert_eq!(text_in(&notes), "Their notes");
    assert_eq!(text_in(&app.dir.join("Untitled.md")), "Ideas");
    assert!(on(&window, |d, _| d.doc.edited()), "the window over the changed file was marked saved");
    assert_eq!(documents().len(), 2, "a window closed");
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");

    // The next question should warn about the conflict before we press
    // Save All. Once the other file moves away, the name is free again.
    on(&ideas, |d, _| typed(d, " for June"));
    let warning = olo_kit::tr!("“{}” changed outside this window.", "Notes.md");
    to_hub(ToHub::Quit);
    let again = app.question();
    assert!(shows(&again, &warning), "{:?}", shown(&again));
    press(&again, "Cancel");
    assert_eq!(app.act_ended(), "ended");

    std::fs::rename(&notes, app.dir.join("Theirs.md")).unwrap();
    to_hub(ToHub::Quit);
    let free = app.question();
    assert!(!shows(&free, &warning), "{:?}", shown(&free));
    press(&free, "Cancel");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

#[test]
fn save_all_does_not_guess_untitled_numbers_when_the_folder_cannot_be_listed() {
    use std::os::unix::fs::PermissionsExt as _;
    if !own_program("save_all_does_not_guess_untitled_numbers_when_the_folder_cannot_be_listed") {
        return;
    }
    let app = App::start();
    let folder = app.dir.join("Drafts");
    std::fs::create_dir(&folder).unwrap();
    app.new_documents_in(&folder);
    let ideas = new_document("Ideas");
    let notes = app.file("Notes.md", "Notes");
    on(&opened(&notes), |d, _| typed(d, " for today"));
    std::fs::write(folder.join("Untitled.rtf"), "Another file").unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300)).unwrap();
    let can_list = std::fs::read_dir(&folder).is_ok();
    to_hub(ToHub::Quit);
    let question = app.question();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    if can_list {
        assert!(shows(&question, "→ Untitled 2.md"), "{:?}", shown(&question));
        press(&question, "Don’t Save");
    } else {
        assert!(!shows(&question, "→ Untitled.md"), "{:?}", shown(&question));
        press(&question, "Save All");
        app.reported();
        assert_eq!(names_in(&folder), ["Untitled.rtf"]);
        assert_eq!(text_in(&notes), "Notes for today");
        assert!(on(&ideas, |d, _| d.doc.edited()));
        press(&question, "OK");
        assert_eq!(app.act_ended(), "ended");
        close_what_is_left();
    }
    app.quit_done();
}

#[test]
fn quit_counts_an_exporting_document_after_its_export() {
    if !own_program("quit_counts_an_exporting_document_after_its_export") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    let plans = app.file("Plans.md", "Plans");
    let other = opened(&plans);
    on(&other, |d, _| typed(d, " for Friday"));
    let copy = app.dir.join("Export.md");
    let destination = copy.clone();
    let release = hold_next(&window);
    on(&window, move |d, cx| {
        typed(d, " for Monday");
        d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx);
    });
    hub(|hub| hub.quit());
    assert!(on(&window, |d, _| d.pending_count.is_some()), "Quit counted a window whose export was still held");
    release.send(()).unwrap();
    let question = app.question();
    press(&question, "Save All");
    app.quit_done();
    assert_eq!(text_in(&notes), "Notes for Monday");
    assert_eq!(text_in(&plans), "Plans for Friday");
    assert_eq!(text_in(&copy), "Notes for Monday");
}

#[test]
fn a_save_answer_to_quit_waits_for_an_export_started_after_the_question() {
    if !own_program("a_save_answer_to_quit_waits_for_an_export_started_after_the_question") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    on(&window, |d, _| typed(d, " for Monday"));
    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md"));

    let copy = app.dir.join("Export.md");
    let destination = copy.clone();
    let release = hold_next(&window);
    on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    press_in_own_question("Save");
    assert_eq!(answer(&window, |d| d.saving() || !d.doc.edited()), Some(false), "Quit started saving or closed over a held export");
    assert_eq!(text_in(&notes), "Notes");

    release.send(()).unwrap();
    app.quit_done();
    assert_eq!(text_in(&notes), "Notes for Monday");
    assert_eq!(text_in(&copy), "Notes for Monday");
}

#[test]
fn a_failed_export_is_still_said_after_quit_saves_and_closes_the_document() {
    if !own_program("a_failed_export_is_still_said_after_quit_saves_and_closes_the_document") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    on(&window, |d, _| typed(d, " for Monday"));
    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md"));

    let name = "Export.md";
    let copy = app.dir.join(name);
    let destination = copy.clone();
    let release = hold_next(&window);
    on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    press_in_own_question("Save");
    assert_eq!(answer(&window, |d| d.saving()), Some(false));
    std::fs::create_dir(&copy).unwrap();
    release.send(()).unwrap();
    ended(&window, "Quit closing the saved document");
    assert_eq!(app.act_ended(), "closed");

    assert_eq!(text_in(&notes), "Notes for Monday");
    assert!(says(name), "the export failure closed with the document");
    press_in_alert_saying(name.to_owned(), "OK");
    app.quit_done();
}

#[test]
fn an_edit_after_save_was_chosen_during_export_gets_its_own_quit_question() {
    if !own_program("an_edit_after_save_was_chosen_during_export_gets_its_own_quit_question") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    on(&window, |d, _| typed(d, " for Monday"));
    let question = olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md");
    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &question);

    let copy = app.dir.join("Export.md");
    let destination = copy.clone();
    let release = hold_next(&window);
    on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    press_in_own_question("Save");
    let (quiet, rested) = mpsc::channel();
    on(&window, move |d, _| {
        typed(d, " and Tuesday");
        d.at_rest.push(quiet);
    });
    release.send(()).unwrap();
    assert_ne!(rested.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Timeout), "the export and any follow-up did not finish");

    assert_eq!(text_in(&notes), "Notes", "Quit wrote an edit made after the first Save answer");
    assert_eq!(text_in(&copy), "Notes for Monday");
    app.asked_about("Notes.md", &question);
    press_in_own_question("Save");
    app.quit_done();
    assert_eq!(text_in(&notes), "Notes for Monday and Tuesday");
}

#[test]
fn quit_still_closes_a_clean_window_that_starts_an_export_after_the_count() {
    if !own_program("quit_still_closes_a_clean_window_that_starts_an_export_after_the_count") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    let copy = app.dir.join("Export.md");
    let destination = copy.clone();
    let release = hold_next(&window);
    let counted = window.clone();
    hub(move |hub| {
        hub.quit();
        // Count reaches the window first. The hub cannot take its answer
        // and order the close until this call returns.
        on(&counted, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    });
    hub(|_| {});
    on(&window, |_, _| {});
    release.send(()).unwrap();

    assert_eq!(app.act_ended(), "closed", "Quit gave up on the clean window");
    app.quit_done();
    assert_eq!(text_in(&copy), "Notes");
}

#[test]
fn quit_keeps_the_read_error_when_its_last_document_closes() {
    if !own_program("quit_keeps_the_read_error_when_its_last_document_closes") {
        return;
    }
    let app = App::start();
    let name = "Notes.md";
    let path = app.file(name, "Notes");
    let window = opened(&path);
    let release = hold_next(&window);
    let read = path.clone();
    on(&window, move |d, cx| d.load(read, cx));
    hub(|hub| hub.quit());
    assert!(on(&window, |d, _| d.pending_count.is_some()));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    release.send(()).unwrap();

    assert_eq!(app.act_ended(), "closed");
    ended(&window, "the unreadable document closing");
    assert!(says(name), "Quit closed the read error alert");
    press_in_alert_saying(name.to_owned(), "OK");
    app.quit_done();
}

#[test]
fn quit_keeps_a_failed_export_alert_from_a_window_it_already_counted() {
    if !own_program("quit_keeps_a_failed_export_alert_from_a_window_it_already_counted") {
        return;
    }
    let app = App::start();
    let first = opened(&app.file("Notes.md", "Notes"));
    let second = opened(&app.file("Plans.md", "Plans"));
    let copy = app.dir.join("Plans export.md");
    let destination = copy.clone();
    let hold_second = hold_next(&second);
    on(&second, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    hub(|hub| hub.quit());
    on(&first, |_, _| {});
    hub(|_| {});

    let name = "Notes export.md";
    let refused = app.dir.join(name);
    let destination = refused.clone();
    let hold_first = hold_next(&first);
    on(&first, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    std::fs::create_dir(&refused).unwrap();
    released(&first, hold_first, "the export failing while Quit waits for the other window");
    assert!(says(name), "the first export failed without an alert");
    hold_second.send(()).unwrap();

    assert_eq!(app.act_ended(), "closed");
    ended(&first, "Quit closing Notes");
    ended(&second, "Quit closing Plans");
    assert_eq!(text_in(&copy), "Plans");
    assert!(says(name), "Quit closed the export failure alert");
    press_in_alert_saying(name.to_owned(), "OK");
    app.quit_done();
}

#[test]
fn quit_holds_a_save_as_answer_after_the_read_failed() {
    if !own_program("quit_holds_a_save_as_answer_after_the_read_failed") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    reading(&window);
    hub(|hub| hub.quit());
    let to = app.dir.join("Unread.md");
    on(&window, move |d, cx| {
        assert!(d.pending_count.is_some());
        d.work = Work::Closing;
        d.chosen(Purpose::SaveAs(After::Nothing), Some(to), cx);
        cx.close_window();
    });
    assert_eq!(app.act_ended(), "closed");
    assert!(says("Unread.md"), "{:?}", said());
    press_in_alert_saying("Unread.md".into(), "OK");
    app.quit_done();
}

#[test]
fn quit_releases_unanswered_imports_only_after_closing_the_last_document() {
    if !own_program("quit_releases_unanswered_imports_only_after_closing_the_last_document") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    let release = hold_next(&window);
    let copy = app.dir.join("Export.md");
    on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(copy), cx));
    let (early, read) = hold_import();
    to_hub(ToHub::Import(app.file("Draft.md", "Draft")));
    let (late, more) = hold_import();
    to_hub(ToHub::Import(app.file("Plans.md", "Plans")));
    hub(|hub| hub.quit());
    assert!(on(&window, |d, _| d.pending_count.is_some()));
    imported(early, read);
    release.send(()).unwrap();
    app.asked_about("Untitled", "Save changes to");
    press_in_own_question("Cancel");
    assert_eq!(app.act_ended(), "ended");
    let draft = documents().last().unwrap().1.clone();
    assert_eq!(on(&draft, |d, _| d.doc.text().to_owned()), "Draft");
    imported(late, more);
    let plans = documents().last().unwrap().1.clone();
    assert_eq!(on(&plans, |d, _| d.doc.text().to_owned()), "Plans");

    // Keep the test app alive to deliver both replies after Quit.
    let stay = olo_kit::expect_window();
    let (go, done) = hold_import();
    to_hub(ToHub::Import(app.file("Late.md", "Late")));
    let (open, opened) = hold_import();
    to_hub(ToHub::Open(app.dir.join("Late.rtf")));
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Don’t Save");
    ended(&question, "confirmed Quit");
    assert_eq!(app.act_ended(), "closed");
    for document in [&window, &draft, &plans] {
        ended(document, "Quit closed the documents");
    }
    let expected = olo_kit::window_count();
    imported(go, done);
    imported(open, opened);
    let new = documents().len();
    close_what_is_left();
    drop(stay);
    app.quit_done();
    assert_eq!((expected, new), (1, 0), "imports kept the app alive or opened documents after Quit");
}

#[test]
fn quit_holds_import_and_forwarded_folder_errors_until_ok() {
    if !own_program("quit_holds_import_and_forwarded_folder_errors_until_ok") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    let release = hold_next(&window);
    let copy = app.dir.join("Export.md");
    on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(copy), cx));
    let (go, answered) = hold_import();
    to_hub(ToHub::Import(app.file("Broken.docx", "not a Word document")));
    let cwd = app.dir.clone();
    std::fs::create_dir(cwd.join("Plans")).unwrap();
    hub(move |hub| {
        hub.quit();
        hub.handle_args(&["Plans".into()], Some(&cwd));
    });
    assert!(on(&window, |d, _| d.pending_count.is_some()));
    imported(go, answered);
    assert!(says("Broken.docx") && says("Plans"), "{:?}", said());
    release.send(()).unwrap();

    assert_eq!(app.act_ended(), "closed");
    ended(&window, "Quit closing Notes");
    assert_eq!((says("Broken.docx"), says("Plans")), (true, true), "{:?}", said());
    press_in_alert_saying("Broken.docx".into(), "OK");
    press_in_alert_saying("Plans".into(), "OK");
    app.quit_done();
}

#[test]
fn quit_holds_save_as_errors_from_clean_documents_until_ok() {
    if !own_program("quit_holds_save_as_errors_from_clean_documents_until_ok") {
        return;
    }
    use crate::{entry::Refused, saving::Outcome};

    let app = App::start();
    // Hold each writer's reply until Quit has asked for the count.
    let failures = [
        ("Copy.md", Outcome::Failed(crate::saving::failure(&app.dir.join("Copy.md"), &std::io::ErrorKind::PermissionDenied.into(), None))),
        ("Pictures.rtf", Outcome::Unreadable(vec!["Photo.png".into()])),
        ("Draft.md", Outcome::Refused(Refused::Failed { error: std::io::ErrorKind::ReadOnlyFilesystem.into(), kept: None, put: None }, None, Default::default())),
        ("Exchange.md", Outcome::Refused(Refused::Unfinished { displaced: ".displaced".into(), back: false, kept: None }, None, Default::default())),
    ];
    let mut replies = Vec::new();
    for (name, outcome) in failures {
        let window = opened(&app.file(&format!("Original {name}.txt"), "Notes"));
        let path = app.dir.join(name);
        let to = path.clone();
        let generation = on(&window, move |d, _| {
            assert!(!d.doc.edited());
            let generation = d.doc.generation;
            d.work = Work::Writing { to, generation, revision: d.doc.revision_for_save(), after: After::Nothing };
            generation
        });
        replies.push((window, DocMsg::Saved(generation, path, Box::new(outcome))));
    }
    hub(|hub| hub.quit());
    for (window, reply) in replies {
        assert!(on(&window, |d, _| d.pending_count.is_some()));
        window.messenger().send(reply);
    }
    assert_eq!(app.act_ended(), "closed");
    let names = ["Copy.md", "Pictures.rtf", "Draft.md", ".displaced"];
    assert_eq!(names.map(says), [true; 4], "{:?}", said());
    assert!(says("You don’t have permission to change"), "{:?}", said());
    for name in names {
        press_in_alert_saying(name.to_owned(), "OK");
    }
    app.quit_done();
}

#[test]
fn quit_keeps_busy_export_and_save_as_refusals_until_they_are_read() {
    if !own_program("quit_keeps_busy_export_and_save_as_refusals_until_they_are_read") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    let copy = app.dir.join("Export.md");
    let destination = copy.clone();
    let release = hold_next(&window);
    on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    hub(|hub| hub.quit());

    let export = app.dir.join("Other export.md");
    let save_as = app.dir.join("Copy.md");
    let (export_to, save_to) = (export.clone(), save_as.clone());
    on(&window, move |d, cx| {
        d.chosen(Purpose::Export(Format::Markdown), Some(export_to), cx);
        d.chosen(Purpose::SaveAs(After::Nothing), Some(save_to), cx);
    });
    release.send(()).unwrap();
    assert_eq!(app.act_ended(), "closed");
    ended(&window, "Quit closing Notes");

    assert_eq!(text_in(&copy), "Notes");
    assert!(!export.exists() && !save_as.exists());
    assert!(says("Other export.md") && says("Copy.md"), "Quit closed a busy panel refusal");
    press_in_alert_saying("Other export.md".to_owned(), "OK");
    press_in_alert_saying("Copy.md".to_owned(), "OK");
    app.quit_done();
}

fn save_as_behind_an_export(panel_message: file_panel::PanelMsg) {
    let app = App::start();
    let original = app.file("Notes.md", "Notes");
    let copy = app.dir.join("Copy.md");
    let window = opened(&original);
    let export = on(&window, |d, cx| {
        typed(d, " for Monday");
        d.ask_panel(Purpose::SaveAs(After::Nothing), cx);
        d.ask_panel(Purpose::Export(Format::Html), cx);
        let PanelWindow::File(panel) = &d.panels.last().unwrap().window else { unreachable!() };
        panel.clone()
    });
    let save = save_panel(&window);
    to_panel(&window, &save, file_panel::PanelMsg::GoTo(copy.clone()));
    on(&window, |d, cx| {
        assert!(d.command("close", cx));
    });
    let release = hold_next(&window);
    to_panel(&window, &export, file_panel::PanelMsg::Save);
    if matches!(panel_message, file_panel::PanelMsg::Cancel) {
        on(&window, |d, cx| {
            assert!(d.command("close", cx));
        });
    }
    press_in_own_question("Save");
    let refused = matches!(panel_message, file_panel::PanelMsg::Save);
    if !refused {
        on(&window, |d, cx| {
            assert!(d.command("close", cx));
        });
    }
    to_panel(&window, &save, panel_message);
    ended(&save, "Save As answered while Export was held");
    if refused {
        assert!(says("Copy.md"), "the busy Save As answer did not get a refusal");
    }

    let (rest, rested) = mpsc::channel();
    on(&window, move |d, _| d.at_rest.push(rest));
    release.send(()).unwrap();
    assert_ne!(rested.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Timeout));
    assert_eq!(text_in(&original), "Notes", "Save As fell back to overwriting the original");
    assert!(!copy.exists());
    assert_eq!(answer(&window, |d| d.doc.edited()), Some(true));
    assert!(!says("Save changes to"), "Close asked again after Save As was cancelled");
    assert!(app.dir.join("Notes.html").is_file());
    close_what_is_left();
    app.quit_done();
}

#[test]
fn cancelled_save_as_during_export_does_not_save_in_place() {
    if own_program("cancelled_save_as_during_export_does_not_save_in_place") {
        save_as_behind_an_export(file_panel::PanelMsg::Cancel);
    }
}

#[test]
fn refused_save_as_during_export_does_not_save_in_place() {
    if own_program("refused_save_as_during_export_does_not_save_in_place") {
        save_as_behind_an_export(file_panel::PanelMsg::Save);
    }
}

#[test]
fn repeating_close_during_export_keeps_the_open_questions_cancel() {
    if !own_program("repeating_close_during_export_keeps_the_open_questions_cancel") {
        return;
    }
    let app = App::start();
    let original = app.file("Notes.md", "Notes");
    let window = opened(&original);
    on(&window, |d, cx| {
        typed(d, " for Monday");
        assert!(d.command("close", cx));
    });
    let question = olo_kit::tr!("Save changes to “{}” before closing?", "Notes.md");
    app.asked_about("Notes.md", &question);
    let copy = app.dir.join("Export.md");
    let destination = copy.clone();
    let release = hold_next(&window);
    on(&window, move |d, cx| {
        d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx);
        assert!(d.command("close", cx));
    });
    press_in_own_question("Cancel");
    released(&window, release, "the export after the Close question was cancelled");
    assert!(!says(&question), "Close asked again after Cancel");
    assert_eq!(answer(&window, |d| d.doc.edited()), Some(true));
    assert_eq!(text_in(&original), "Notes");
    assert_eq!(text_in(&copy), "Notes for Monday");
    close_what_is_left();
    app.quit_done();
}

#[test]
fn closing_a_document_releases_its_queued_export_answer() {
    if !own_program("closing_a_document_releases_its_queued_export_answer") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    let (panel, shared) = on(&window, |d, cx| {
        d.ask_panel(Purpose::Export(Format::Html), cx);
        let PanelWindow::File(panel) = &d.panels.last().unwrap().window else { unreachable!() };
        d.shared.set_upgrading(true);
        (panel.clone(), d.shared.clone())
    });
    let resume = paused(&window);
    window.close();
    panel.messenger().send(file_panel::PanelMsg::Save);
    ended(&panel, "the Export panel answered before its document could close");
    let queued = shared.upgrade_pending(false);
    resume.send(()).unwrap();
    ended(&window, "the document closed ahead of the accepted Export answer");
    hub(|_| {});
    let holds_upgrade = shared.upgrade_pending(false);
    assert!(says("The document closed before it could be exported."));
    assert!(!app.dir.join("Notes.html").exists());
    press_in_alert_saying("Notes.html".to_owned(), "OK");
    app.quit_done();
    assert!(queued, "a panel answer accepted during upgrade did not hold it");
    assert!(!holds_upgrade, "a closed document still holds the upgrade");
}

fn read_closed_export_refusal(app: &App, path: &Path) {
    assert_eq!(app.act_ended(), "closed");
    hub(|_| {});
    let name = file_name(path);
    assert!(!path.exists());
    assert!(says(&name), "Quit took away the closed-document refusal for {name}");
    press_in_alert_saying(name, "OK");
    app.quit_done();
}

#[test]
fn a_print_answer_for_a_closed_document_reports_the_refusal() {
    if !own_program("a_print_answer_for_a_closed_document_reports_the_refusal") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    let stay = olo_kit::expect_window();
    on(&window, |d, cx| {
        // Use a file panel's answer box so no printer discovery runs.
        d.ask_panel(Purpose::Open, cx);
        let answer = &d.panels.last().unwrap().answer;
        let choice = olo_print::panel::Choice { printer: None, copies: 1, pages: None, paper: olo_print::PAPERS[3] };
        assert!(answer.put(Asked::Print(d.print_for(), Some(choice))).is_none());
        cx.close_window();
    });
    ended(&window, "the document closed before taking the Print answer");
    hub(|_| ());
    let alerts = said_times("“Notes.md” couldn’t be printed.\n\nThe document closed before it could be printed.");
    close_what_is_left();
    drop(stay);
    app.quit_done();
    assert_eq!(alerts, 1);
}

#[test]
fn quit_keeps_an_export_answer_waiting_in_a_closed_documents_panel() {
    if !own_program("quit_keeps_an_export_answer_waiting_in_a_closed_documents_panel") {
        return;
    }
    let app = App::start();
    let first = opened(&app.file("Notes.md", "Notes"));
    let second = opened(&app.file("Plans.md", "Plans"));
    let other = app.dir.join("Plans export.md");
    let destination = other.clone();
    let release = hold_next(&second);
    on(&second, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    hub(|hub| hub.quit());

    let refused = app.dir.join("Notes export.md");
    chosen_as_it_closed(&first, Purpose::Export(Format::Markdown), &refused);
    release.send(()).unwrap();
    read_closed_export_refusal(&app, &refused);
    assert_eq!(text_in(&other), "Plans");
}

/// Holds a panel inside its callback, after a name was chosen and
/// before the answer can reach its document or the app.
fn held_panel_answer(window: &WindowHandle<DocView>, path: &Path) -> (WindowHandle<file_panel::PanelView>, mpsc::Sender<()>) {
    let (started, there) = mpsc::channel();
    let (go, held) = mpsc::channel();
    let name = file_name(path);
    let dir = path.parent().unwrap().to_owned();
    let panel = on(window, move |d, cx| {
        let (id, answer, answered) = d.panel_answer(cx);
        let panel = file_panel::show("Export", file_panel::FilePanel::save(dir, name), move |a| {
            let file = match a.result {
                file_panel::PanelResult::Chosen(path) => {
                    started.send(()).unwrap();
                    held.recv_timeout(HANG_GUARD).expect("the test did not release the panel answer");
                    Some(path)
                }
                _ => None,
            };
            answered(Asked::File(Purpose::Export(Format::Markdown), file));
        });
        d.panels.push(Panel { id, window: PanelWindow::File(panel.clone()), answer });
        panel
    });
    panel.messenger().send(file_panel::PanelMsg::Save);
    there.recv_timeout(HANG_GUARD).expect("the panel did not accept the export name");
    (panel, go)
}

#[test]
fn quit_keeps_a_late_export_panel_answer_from_the_last_document() {
    if !own_program("quit_keeps_a_late_export_panel_answer_from_the_last_document") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    let refused = app.dir.join("Notes export.md");
    let (panel, go) = held_panel_answer(&window, &refused);
    hub(move |hub| {
        hub.quit();
        window.close();
        ended(&window, "the last document closed before its panel answered");
        go.send(()).unwrap();
        ended(&panel, "the panel answered before the hub can sweep");
    });
    read_closed_export_refusal(&app, &refused);
}

#[test]
fn quit_keeps_the_app_for_a_panel_answer_after_its_window_sweep() {
    if !own_program("quit_keeps_the_app_for_a_panel_answer_after_its_window_sweep") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    let refused = app.dir.join("Notes export.md");
    let (panel, go) = held_panel_answer(&window, &refused);
    to_hub(ToHub::Quit);
    assert_eq!(app.act_ended(), "closed");
    go.send(()).unwrap();
    // A hub round trip keeps the test independent of alert drawing speed.
    ended(&panel, "the last panel answered after the sweep");
    hub(|_| {});
    assert!(!refused.exists());
    let name = file_name(&refused);
    assert!(says(&name), "the late panel answer lost its refusal");
    press_in_alert_saying(name, "OK");
    app.quit_done();
}

/// A window restored from an older build knows no file it read: Save
/// All writes nothing at its name, and its row says StyledEdit can’t
/// tell whether the file changed, with no second file made. It stays
/// so through another reload, after a look at its styles too. Its own
/// Save panel says the same. Before, such a Rich Text window went beside
/// its file as if another program had rewritten it, or its panel said
/// the file had changed.
#[test]
fn a_window_that_read_no_file_writes_nothing_at_its_name() {
    if !own_program("a_window_that_read_no_file_writes_nothing_at_its_name") {
        return;
    }
    let app = App::start();
    let report = app.dir.join("Report.rtf");
    let letter = app.dir.join("Letter.rtf");
    for path in [&report, &letter] {
        std::fs::write(path, theirs_rtf("Their words")).unwrap();
    }
    // A P2 build's snapshot: an identity, no `known` and no `unmarked`.
    // (Read as its own file, by a window the app never numbered.)
    let read = {
        let report = report.clone();
        olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| {
            let mut d = DocView::new(u64::MAX, shared(), Some(report.clone()), 1, cx);
            d.load(report, cx);
            d
        })
    };
    settled(&read, "opened");
    on(&read, |d, _| typed(d, " for May"));
    let mut p2: serde_json::Value = serde_json::from_str(&on(&read, |d, cx| d.save_state(cx)).unwrap()).unwrap();
    for field in ["known", "unmarked"] {
        p2.as_object_mut().unwrap().remove(field);
    }
    assert!(p2.get("identity").is_some_and(|i| !i.is_null()), "{p2}");
    // A v2026.12.17 snapshot: no identity at all.
    let state = serde_json::json!([p2, unsaved_over(&letter, false)]);
    hub(move |hub| hub.restore(serde_json::from_value(state).unwrap()));
    // (Closed once the restored windows are open: the app runs on.)
    read.close();
    ended(&read, "closed");
    let windows: Vec<_> = documents().into_iter().map(|(_, w)| w).collect();
    for w in &windows {
        settled(w, "restored");
    }

    to_hub(ToHub::Quit);
    let question = app.question();
    assert!(!shows(&question, "→ "), "a row goes to a new file: {:?}", shown(&question));
    for name in ["Report.rtf", "Letter.rtf"] {
        assert!(shows(&question, &olo_kit::tr!("StyledEdit can’t tell whether “{}” changed outside this window.", name)), "{:?}", shown(&question));
    }
    press(&question, "Save All");
    app.reported();
    for name in ["Report.rtf", "Letter.rtf"] {
        assert!(shows(&question, &olo_kit::tr!("StyledEdit can’t tell whether “{}” changed outside this window.", name)), "{:?}", shown(&question));
    }
    assert_eq!(names_in(&app.dir), ["Letter.rtf", "Report.rtf"]);
    assert_eq!((std::fs::read(&report).unwrap(), std::fs::read(&letter).unwrap()), (theirs_rtf("Their words"), theirs_rtf("Their words")));
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");

    // Reloaded, after its look at the styles: still no file it read.
    for w in &windows {
        let state: serde_json::Value = serde_json::from_str(&on(w, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        assert_eq!(state["known"], false, "{state}");
        let again = restored(serde_json::json!([state]));
        let window = again.docs[0].window.clone();
        settled(&window, "restored again");
        assert!(on(&window, |d, _| d.known.is_none()), "a reload made a looked-at file the window's own");
        window.close();
        ended(&window, "closed");
    }
    // Its own Save says so too.
    on(&windows[1], |d, cx| d.command("save", cx));
    settled(&windows[1], "the Save panel open");
    assert!(says(&olo_kit::tr!("StyledEdit can’t tell whether “{}” changed outside this window. Save it under another name, or replace it.", "Letter.rtf")), "{:?}", said());
    close_what_is_left();
    app.quit_done();
}

/// Two windows on one file, one through a linked folder: the first
/// row's save is the file's, and the second's fails as changed, so the
/// file holds the first window's text. Before, the second wrote over
/// the first.
#[test]
fn two_windows_on_one_file_save_only_the_first() {
    if !own_program("two_windows_on_one_file_save_only_the_first") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let linked = app.dir.join("Linked");
    std::os::unix::fs::symlink(&app.dir, &linked).unwrap();
    let first = opened(&notes);
    let second = opened(&linked.join("Notes.md"));
    on(&first, |d, _| typed(d, " from the first"));
    on(&second, |d, _| typed(d, " from the second"));

    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    app.reported();
    assert_eq!(text_in(&notes), "Notes from the first");
    assert_eq!((on(&first, |d, _| d.doc.edited()), on(&second, |d, _| d.doc.edited())), (false, true));
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A document changed again after its row was saved, while a later row
/// is still saving, keeps its window open: StyledEdit asks about it
/// again, with its own question. Before, the act closed every window
/// listed, the change with it.
#[test]
fn a_document_changed_while_save_all_runs_is_asked_about_again() {
    if !own_program("a_document_changed_while_save_all_runs_is_asked_about_again") {
        return;
    }
    let app = App::start();
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"));
    let (first, second) = (opened(&notes), opened(&plan));
    on(&first, |d, _| typed(d, " for today"));
    on(&second, |d, _| typed(d, " for June"));
    let release = hold_next(&second);
    let first_saved = saved_next(&first);

    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    first_saved.recv_timeout(HANG_GUARD).expect("the first row wasn’t saved");
    on(&first, |d, _| typed(d, " and tomorrow"));
    released(&second, release, "the second row saved");
    app.asked_about("Notes.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md"));
    assert_eq!(documents().len(), 2, "a window closed");
    assert_eq!((text_in(&notes), text_in(&plan)), ("Notes for today".to_owned(), "Plan for June".to_owned()));
    press_in_alert("Cancel");
    assert_eq!(app.act_ended(), "ended");
    assert!(on(&first, |d, _| d.doc.edited()), "the change made meanwhile was lost");
    close_what_is_left();
    app.quit_done();
}

/// Don't Save closes only what the question showed: a window that
/// changed meanwhile, listed or not, is asked about again, and nothing
/// closes. The same of one document's own question, on Quit or at its
/// close box. Before, Don't Save closed every window, and a close box's
/// Don't Save threw away what was typed after it was asked.
#[test]
fn dont_save_closes_nothing_that_changed_since_the_question() {
    if !own_program("dont_save_closes_nothing_that_changed_since_the_question") {
        return;
    }
    let app = App::start();
    let (notes, plan, list) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"), app.file("List.md", "List"));
    let (first, second, third) = (opened(&notes), opened(&plan), opened(&list));
    on(&first, |d, _| typed(d, " for today"));
    on(&second, |d, _| typed(d, " for June"));

    // A window not listed changes while the question is up.
    to_hub(ToHub::Quit);
    let question = app.question();
    assert!(!shows(&question, "List.md"), "{:?}", shown(&question));
    on(&third, |d, _| typed(d, " of things"));
    press(&question, "Don’t Save");
    let again = app.question();
    assert!(shows(&again, "List.md") && shows(&again, "Notes.md") && shows(&again, "Plan.md"), "{:?}", shown(&again));
    assert_eq!(documents().len(), 3, "a window closed");
    press(&again, "Cancel");
    assert_eq!(app.act_ended(), "ended");

    // One document's question on Quit, another window changed under it.
    on(&second, |d, _| d.doc.saved_revision = Some(d.doc.revision_for_save()));
    on(&third, |d, _| d.doc.saved_revision = Some(d.doc.revision_for_save()));
    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md"));
    on(&third, |d, _| typed(d, " again"));
    press_in_alert("Don’t Save");
    let again = app.question();
    assert!(shows(&again, "List.md") && shows(&again, "Notes.md"), "{:?}", shown(&again));
    assert_eq!(documents().len(), 3, "a window closed");
    press(&again, "Cancel");
    assert_eq!(app.act_ended(), "ended");

    // Its close box: typed into while asked, Don't Save asks again.
    let closing = olo_kit::tr!("Save changes to “{}” before closing?", "Notes.md");
    on(&first, |d, cx| d.command("close", cx));
    app.asked_about("Notes.md", &closing);
    on(&first, |d, _| typed(d, " and tomorrow"));
    press_in_alert("Don’t Save");
    app.asked_about("Notes.md", &closing);
    assert!(on(&first, |d, _| d.doc.text().ends_with(" and tomorrow")), "what was typed went");
    press_in_alert("Cancel");
    close_what_is_left();
    app.quit_done();
}

/// A picture whose file went after the question opened stops its row,
/// which says which picture (or how many) can’t be read: nothing is made
/// beside the file, and the Rich Text file there keeps its bytes.
/// Before, the row's failure named no picture.
#[test]
fn a_picture_that_cant_be_read_stops_its_row() {
    if !own_program("a_picture_that_cant_be_read_stops_its_row") {
        return;
    }
    let app = App::start();
    let printer = std::fs::read(PRINTER).unwrap();
    let pictures: Vec<String> = ["photo.png", "logo.png", "chart.png"]
        .iter()
        .map(|name| {
            let path = app.dir.join(name);
            std::fs::write(&path, &printer).unwrap();
            path.to_string_lossy().into_owned()
        })
        .collect();
    let (report, window) = app.saved_rich("Report.rtf", "Report");
    let kept = std::fs::read(&report).unwrap();
    let one = pictures[0].clone();
    on(&window, move |d, _| d.reset(with_pictures(&one, PRINTER), 0..0));
    to_hub(ToHub::NewRich);
    let new = documents().into_iter().nth(1).unwrap().1;
    let (two, three) = (pictures[1].clone(), pictures[2].clone());
    on(&new, move |d, _| d.reset(with_pictures(&two, &three), 0..0));

    to_hub(ToHub::Quit);
    let question = app.question();
    for picture in &pictures {
        std::fs::remove_file(picture).unwrap();
    }
    press(&question, "Save All");
    app.reported();
    assert!(shows(&question, &olo_kit::tr!("The picture “{}” can’t be read.", "photo.png")), "{:?}", shown(&question));
    assert!(shows(&question, &olo_kit::words::count(2, "1 picture in this document can’t be read.", "{n} pictures in this document can’t be read.")), "{:?}", shown(&question));
    assert_eq!(names_in(&app.dir), ["Report.rtf"]);
    assert_eq!(std::fs::read(&report).unwrap(), kept);
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A folder that refuses both a move that can't replace and a second
/// name: a new file can't be made there safely.
struct NoSafeNew;

impl crate::entry::Calls for NoSafeNew {
    fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: crate::entry::How) -> std::io::Result<()> {
        match how {
            crate::entry::How::NoReplace => Err(std::io::Error::from_raw_os_error(libc::EINVAL)),
            _ => crate::entry::System.rename(dir, from, to, how),
        }
    }

    fn link(&self, _: std::os::fd::BorrowedFd, _: &std::ffi::OsStr, _: &std::ffi::OsStr) -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(libc::EPERM))
    }

    fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> std::io::Result<()> {
        crate::entry::System.unlink(dir, name)
    }
}

/// A row whose save couldn't be undone says what is under each name,
/// the other program's file whole under the hidden one, and the next
/// row is tried; Stop pressed meanwhile leaves the reason shown. A
/// folder that can't take a new file safely is said so, with nothing
/// made there.
#[test]
fn a_row_that_cant_finish_says_why_and_the_next_is_tried() {
    if !own_program("a_row_that_cant_finish_says_why_and_the_next_is_tried") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    on(&window, |d, _| typed(d, " for today"));
    let new = new_document("Ideas");
    let to = notes.clone();
    on(&window, move |d, _| d.calls = Some(Meanwhile::new(crate::entry::Step::Put, put_theirs(&to, "Their notes"), true)));
    let release = hold_next(&new);
    let first_done = saved_next(&window);

    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    first_done.recv_timeout(HANG_GUARD).expect("the first row didn’t end");
    stop(&question);
    released(&new, release, "the second row tried");
    app.reported();
    let left: Vec<String> = names_in(&app.dir).into_iter().filter(|n| n != "Notes.md").collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!((text_in(&notes), text_in(&app.dir.join(&left[0]))), ("Notes for today".to_owned(), "Their notes".to_owned()));
    let moved = olo_kit::tr!("“{}” changed while it was being saved, and StyledEdit couldn’t return the file to that name. What was there is now named “{}” in the same folder.", "Notes.md", left[0]);
    assert!(shows(&question, &moved), "{:?}", shown(&question));
    assert!(on(&window, |d, _| d.doc.edited()), "the window was marked saved");
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");

    // No safe new file.
    std::fs::remove_file(app.dir.join(&left[0])).unwrap();
    on(&new, |d, _| d.calls = Some(Box::new(NoSafeNew)));
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    app.reported();
    let folder = app.dir.file_name().unwrap().to_string_lossy().into_owned();
    assert!(shows(&question, &olo_kit::tr!("New files can’t be saved in “{}” without the risk of replacing another file.", folder)), "{:?}", shown(&question));
    assert_eq!(names_in(&app.dir), ["Notes.md"]);
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A name taken after the question opened moves its row on to the next
/// free one, never over the file now there nor onto another row's name;
/// an untitled Rich Text row moves on past its number taken by a
/// Markdown file.
/// An original reached through a link reserves its target's name too.
/// The receipt names the files as they were made.
#[test]
fn a_name_taken_late_moves_its_row_on() {
    if !own_program("a_name_taken_late_moves_its_row_on") {
        return;
    }
    let app = App::start();
    let dir = app.dir.clone();
    let rich = crate::convert::to_rich("Agenda", &[super::Run { len: 6, style: Style::default() }], &[], Align::Left);
    std::fs::write(dir.join("Report.docx"), olo_richtext::write_docx(&rich).unwrap()).unwrap();
    std::fs::write(dir.join("Report.odt"), olo_richtext::write_odt(&rich).unwrap()).unwrap();
    on(&opened_rich(&dir.join("Report.docx")), |d, _| typed(d, " from Word"));
    on(&opened_rich(&dir.join("Report.odt")), |d, _| typed(d, " from Writer"));
    to_hub(ToHub::NewRich);
    let new = documents().into_iter().nth(2).unwrap().1;
    on(&new, |d, _| {
        typed(d, "Ideas");
        d.doc.restyle(0..5, 0..0, |s| s.bold = true);
    });
    // Its Rich Text file through a link, rewritten by another program and
    // read again, then gone: the link's target's name is the original's
    // too.
    let linked = dir.join("Linked");
    std::fs::create_dir(&linked).unwrap();
    let (target, first) = app.saved_rich("Linked/Letter 2.rtf", "Letter");
    first.close();
    ended(&first, "closed");
    std::os::unix::fs::symlink("Letter 2.rtf", linked.join("Letter.rtf")).unwrap();
    let letter = opened_rich(&linked.join("Letter.rtf"));
    put_bytes(&target, theirs_rtf("Their letter"));
    let again = linked.join("Letter.rtf");
    on(&letter, move |d, cx| d.load(again, cx));
    settled(&letter, "read again");
    on(&letter, |d, _| typed(d, " for May"));
    std::fs::remove_file(&target).unwrap();

    to_hub(ToHub::Quit);
    let question = app.question();
    for row in ["→ Report.rtf", "→ Report 2.rtf", "→ Untitled 3.rtf", "→ Letter 3.rtf"] {
        assert!(shows(&question, row), "no row {row} in {:?}", shown(&question));
    }
    std::fs::write(dir.join("Report.rtf"), theirs_rtf("Made meanwhile")).unwrap();
    std::fs::write(dir.join("Untitled 3.md"), "Made meanwhile").unwrap();
    press(&question, "Save All");
    let (_, receipt) = app.notice();
    app.quit_done();

    assert_eq!(names_in(&dir), ["Linked", "Report 2.rtf", "Report 3.rtf", "Report.docx", "Report.odt", "Report.rtf", "Untitled 3.md", "Untitled 4.rtf"]);
    assert_eq!(rich_text_in(&dir.join("Report 3.rtf")), "Agenda from Word");
    assert_eq!(rich_text_in(&dir.join("Report 2.rtf")), "Agenda from Writer");
    assert_eq!(rich_text_in(&dir.join("Untitled 4.rtf")), "Ideas");
    assert_eq!(std::fs::read(dir.join("Report.rtf")).unwrap(), theirs_rtf("Made meanwhile"));
    assert_eq!(names_in(&linked), ["Letter 3.rtf", "Letter.rtf"]);
    assert_eq!(rich_text_in(&linked.join("Letter 3.rtf")), "Their letter for May");
    let receipt = tests_seam::receipt(&receipt.unwrap());
    assert_eq!(receipt, [(dir.clone(), ["Report 3.rtf", "Report 2.rtf", "Untitled 4.rtf"].map(|n| dir.join(n)).to_vec()), (linked.clone(), vec![linked.join("Letter 3.rtf")])]);
}

/// A new document's last look at its folder for its number under
/// another ending, its draft written: held there until the test lets it
/// go.
struct HeldAtLook {
    looking: std::sync::Mutex<Option<mpsc::Sender<()>>>,
    go: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
}

impl crate::entry::Calls for HeldAtLook {
    fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: crate::entry::How) -> std::io::Result<()> {
        crate::entry::System.rename(dir, from, to, how)
    }

    fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> std::io::Result<()> {
        crate::entry::System.link(dir, from, to)
    }

    fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> std::io::Result<()> {
        crate::entry::System.unlink(dir, name)
    }

    fn before(&self, step: crate::entry::Step) {
        if step == crate::entry::Step::Look {
            if let Some(looking) = self.looking.lock().unwrap().take() {
                let _ = looking.send(());
            }
            if let Some(go) = self.go.lock().unwrap().take() {
                let _ = go.recv_timeout(HANG_GUARD);
            }
        }
    }
}

/// The folder synced once the file is under its name: held there until
/// the test lets it go.
struct HeldAtSync {
    synced: std::sync::Mutex<Option<mpsc::Sender<()>>>,
    go: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
}

impl crate::entry::Calls for HeldAtSync {
    fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: crate::entry::How) -> std::io::Result<()> {
        crate::entry::System.rename(dir, from, to, how)
    }

    fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> std::io::Result<()> {
        crate::entry::System.link(dir, from, to)
    }

    fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> std::io::Result<()> {
        crate::entry::System.unlink(dir, name)
    }

    fn fsync(&self, dir: std::os::fd::BorrowedFd) -> std::io::Result<()> {
        if let Some(synced) = self.synced.lock().unwrap().take() {
            let _ = synced.send(());
        }
        if let Some(go) = self.go.lock().unwrap().take() {
            let _ = go.recv_timeout(HANG_GUARD);
        }
        crate::entry::System.fsync(dir)
    }
}

/// Stop before a row's file is under its name: no file, and the window
/// unsaved. Stop once it is: the file, the window saved, the notice
/// naming it, and the next row not started.
#[test]
fn stop_on_either_side_of_a_rows_file() {
    if !own_program("stop_on_either_side_of_a_rows_file") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    on(&window, |d, _| typed(d, " for today"));
    let new = new_document("Ideas");

    // Before.
    let release = hold_next(&window);
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    stop(&question);
    released(&window, release, "stopped before the file");
    assert_eq!(app.act_ended(), "ended");
    assert_eq!(text_in(&notes), "Notes");
    assert_eq!(names_in(&app.dir), ["Notes.md"]);
    assert!(on(&window, |d, _| d.doc.edited()) && on(&new, |d, _| d.doc.edited()), "a window was marked saved");
    ended(&question, "the question gone with nothing to say");

    // After: the first row's file under its name.
    let other = new_document("Plans");
    let (synced, at_sync) = mpsc::channel();
    let (go, held) = mpsc::channel();
    on(&new, move |d, _| d.calls = Some(Box::new(HeldAtSync { synced: std::sync::Mutex::new(Some(synced)), go: std::sync::Mutex::new(Some(held)) })));
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    at_sync.recv_timeout(HANG_GUARD).expect("the row’s file wasn’t put under its name");
    stop(&question);
    let _ = go.send(());
    let (note, _) = app.notice();
    assert_eq!(app.act_ended(), "ended");
    assert_eq!(text_in(&app.dir.join("Untitled.md")), "Ideas");
    assert!(!on(&new, |d, _| d.doc.edited()) && on(&other, |d, _| d.doc.edited()), "the row's file wasn’t taken, or the next row was started");
    assert!(note.body.contains("Untitled.md"), "{note:?}");
    ended(&question, "the question gone");

    // During a new document's last look at its folder, its draft
    // written: no file, the draft gone, and the next row not started.
    let last = new_document("Lists");
    let (looking, at_look) = mpsc::channel();
    let (go, held) = mpsc::channel();
    on(&other, move |d, _| d.calls = Some(Box::new(HeldAtLook { looking: std::sync::Mutex::new(Some(looking)), go: std::sync::Mutex::new(Some(held)) })));
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    at_look.recv_timeout(HANG_GUARD).expect("the row didn’t look at its folder before its file went in");
    stop(&question);
    let _ = go.send(());
    assert_eq!(app.act_ended(), "ended");
    assert_eq!(names_in(&app.dir), ["Notes.md", "Untitled.md"]);
    assert!(on(&other, |d, _| d.doc.edited()) && on(&last, |d, _| d.doc.edited()), "a window was marked saved");
    ended(&question, "the question gone with nothing to say");
    close_what_is_left();
    app.quit_done();
}

/// New documents take the lowest number no open window has and no file
/// in their folder has, in the language chosen: “Untitled”, then
/// “Untitled 3” beside an “Untitled 2.rtf”; in German, once the folder
/// is read again in it, “Unbenannt” (an English “Untitled.rtf” takes no
/// German number) and “Unbenannt 3”. A new document's Save panel starts
/// in that folder. Before, numbers were counted in English from one
/// counter, and the panel started in Home.
#[test]
fn new_documents_are_numbered_by_their_folder_in_the_language_chosen() {
    if !own_program("new_documents_are_numbered_by_their_folder_in_the_language_chosen") {
        return;
    }
    let app = App::start();
    app.file("Untitled 2.rtf", "");
    assert_eq!(app.new_documents_in(&app.dir), "en");
    let title = |w: &WindowHandle<DocView>| on(w, |d, _| d.title());
    let first = new_document("");
    let second = new_document("");
    assert_eq!((title(&first), title(&second)), ("Untitled".to_owned(), "Untitled 3".to_owned()));
    assert_eq!(on(&first, |d, _| d.proposed()), (app.dir.clone(), std::ffi::OsString::from("Untitled.md")));

    // German, with only a named window open.
    let german = app.dir.join("Deutsch");
    std::fs::create_dir(&german).unwrap();
    for name in ["Untitled.rtf", "Unbenannt 2.rtf"] {
        std::fs::write(german.join(name), "").unwrap();
    }
    let named = opened(&app.file("Notes.md", "Notes"));
    for w in [first, second] {
        w.close();
        ended(&w, "an empty new document closed");
    }
    assert_eq!(app.new_documents_in(&german), "en");
    olo_kit::words::set("de");
    // (The language changed: the next drawing has the folder read again.)
    on(&named, |_, cx| cx.invalidate());
    assert_eq!(app.folder_read(&german), "de");
    let first = new_document("");
    assert_eq!(title(&first), "Unbenannt");
    let second = new_document("");
    assert_eq!(title(&second), "Unbenannt 3");
    assert_eq!(on(&second, |d, _| d.proposed()), (german.clone(), std::ffi::OsString::from("Unbenannt 3.md")));
    close_what_is_left();
    app.quit_done();
}

/// Show in Tracker, from a notice clicked while StyledEdit runs or from
/// `--show-saved` after it quit, shows the files its receipt names that
/// are still the files StyledEdit wrote, with one request. A file put
/// there since, or a link, is not shown, but its folder is; a folder
/// that went is left out. An unknown or malformed receipt shows nothing
/// and opens no window, and so does anything at a receipt's name that
/// StyledEdit didn't write: a link, a pipe, or a record of files outside
/// their folder, of a folder with none, or of a name that is no file's
/// (`..`, `.`, a NUL in it).
#[test]
fn show_in_tracker_shows_only_what_save_all_wrote() {
    if !own_program("show_in_tracker_shows_only_what_save_all_wrote") {
        return;
    }
    let app = App::start();
    let reveals = tests_seam::listen(&tests_seam::REVEALS);
    let (a, b) = (app.dir.join("A"), app.dir.join("B"));
    let mut windows = Vec::new();
    for folder in [&a, &b] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("Plan.rtf"), theirs_rtf("Plan")).unwrap();
        let w = opened_rich(&folder.join("Plan.rtf"));
        on(&w, |d, _| {
            d.choose_language("markdown");
            typed(d, " for June");
        });
        windows.push(w);
    }
    let staying = opened(&app.file("Notes.md", "Notes"));
    let ids = windows.iter().map(|w| w.id()).collect();
    to_hub(ToHub::CloseAll(ids));
    let question = app.question();
    assert!(shows(&question, "Save changes to 2 documents before closing?"), "{:?}", shown(&question));
    press(&question, "Save All");
    let (_, receipt) = app.notice();
    let receipt = receipt.expect("no receipt");
    assert_eq!(app.act_ended(), "closed");
    let (pa, pb) = (a.join("Plan.md"), b.join("Plan.md"));

    // Clicked while StyledEdit runs.
    let shown_notes = hub(|hub| hub.notes_shown());
    let [(id, noted)] = shown_notes.as_slice() else { panic!("{shown_notes:?}") };
    assert_eq!(noted, &receipt);
    to_hub(ToHub::Note(NoteEvent::Action { id: *id, key: "default".into(), token: None }));
    assert_eq!(reveals.recv_timeout(HANG_GUARD).unwrap(), [pa.clone(), pb.clone()]);

    // `--show-saved`, as the notice's history runs it.
    let show = |args: Vec<String>| hub(move |hub| hub.show_saved_args(&args));
    let saved = format!("{}{receipt}", olo_protocol::notifications::SHOW_SAVED);
    assert!(show(vec![saved.clone()]));
    assert_eq!(reveals.recv_timeout(HANG_GUARD).unwrap(), [pa.clone(), pb.clone()]);
    // Under receipts' names, what StyledEdit never wrote: nothing, at once.
    {
        use std::os::unix::ffi::OsStrExt as _;
        let named = |c: char| c.to_string().repeat(64);
        let mut outside: serde_json::Value = serde_json::from_slice(&std::fs::read(tests_seam::receipt_at(&receipt)).unwrap()).unwrap();
        outside["folders"][0]["folder"] = b.to_string_lossy().into_owned().into();
        std::os::unix::fs::symlink(tests_seam::receipt_at(&receipt), tests_seam::receipt_at(&named('a'))).unwrap();
        std::fs::write(tests_seam::receipt_at(&named('b')), serde_json::to_vec(&outside).unwrap()).unwrap();
        std::fs::write(tests_seam::receipt_at(&named('c')), serde_json::to_vec(&serde_json::json!({ "folders": [{ "folder": app.dir, "files": [] }] })).unwrap()).unwrap();
        let pipe = std::ffi::CString::new(tests_seam::receipt_at(&named('f')).as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0, "{:?}", std::io::Error::last_os_error());
        // (Each in folder A, as `Path` reads it.)
        for (c, name) in [('d', "A/.."), ('e', "A/Plan.md\0"), ('9', "A/Plan.md/.")] {
            let mut no_file = outside.clone();
            no_file["folders"][0]["folder"] = a.to_string_lossy().into_owned().into();
            no_file["folders"][0]["files"][0]["path"] = app.dir.join(name).to_string_lossy().into_owned().into();
            std::fs::write(tests_seam::receipt_at(&named(c)), serde_json::to_vec(&no_file).unwrap()).unwrap();
        }
        for c in ['a', 'b', 'c', 'f', 'd', 'e', '9'] {
            assert!(show(vec![format!("{}{}", olo_protocol::notifications::SHOW_SAVED, named(c))]));
            assert_eq!(reveals.recv_timeout(HANG_GUARD).unwrap(), Vec::<PathBuf>::new(), "the receipt named {c}… showed what StyledEdit never wrote");
        }
    }
    // Another file at one name, a link at the other: their folders.
    put_theirs(&pa, "Theirs")();
    std::fs::remove_file(&pb).unwrap();
    std::os::unix::fs::symlink(b.join("Plan.rtf"), &pb).unwrap();
    assert!(show(vec![saved.clone()]));
    assert_eq!(reveals.recv_timeout(HANG_GUARD).unwrap(), [a.clone(), b.clone()]);
    // A folder gone: the other alone.
    std::fs::remove_dir_all(&a).unwrap();
    assert!(show(vec![saved.clone()]));
    assert_eq!(reveals.recv_timeout(HANG_GUARD).unwrap(), std::slice::from_ref(&b));
    // Unknown: an empty request.
    assert!(show(vec![format!("{}{}", olo_protocol::notifications::SHOW_SAVED, "0".repeat(64))]));
    assert_eq!(reveals.recv_timeout(HANG_GUARD).unwrap(), Vec::<PathBuf>::new());
    // Malformed, or with a file beside it: nothing, and no window.
    let open = documents().len();
    for args in [vec![format!("{}../../etc/passwd", olo_protocol::notifications::SHOW_SAVED)], vec![saved.clone(), app.dir.join("Notes.md").to_string_lossy().into_owned()]] {
        assert!(show(args));
    }
    assert!(reveals.try_recv().is_err(), "a malformed receipt asked Tracker");
    assert_eq!(documents().len(), open, "a window opened");
    drop(staying);
    close_what_is_left();
    app.quit_done();
}

/// Deskbar's Close All is one act: one question about the unsaved
/// documents “before closing”. Cancel leaves every window open, the
/// clean one and Find too, and a clean window's Save As panel as it was;
/// Save All saves them and closes all of them. Before, Close All closed
/// the clean window and Find behind a Cancel, and put the panel away.
#[test]
fn close_all_is_one_act() {
    if !own_program("close_all_is_one_act") {
        return;
    }
    let app = App::start();
    let (notes, plan, list) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"), app.file("List.md", "List"));
    let (first, second, third) = (opened(&notes), opened(&plan), opened(&list));
    on(&first, |d, _| typed(d, " for today"));
    on(&second, |d, _| typed(d, " for June"));
    on(&third, |d, cx| d.command("find", cx));
    let ideas = opened(&app.file("Ideas.md", "Ideas"));
    on(&ideas, |d, cx| d.command("save-as", cx));
    settled(&ideas, "the Save panel open");
    let panel = on(&ideas, |d, _| d.saving.as_ref().and_then(|s| s.window.clone())).expect("no Save panel");
    let name = || {
        olo_kit::lint::settle(&panel);
        olo_kit::lint::nodes(&panel).into_iter().find(|n| n.role == "TextInput").and_then(|n| n.value).map(|v| v.to_string())
    };
    // (A name typed in: the field clicked, then the keys.)
    let (tx, rx) = mpsc::channel();
    panel.update(move |_, cx| {
        cx.flush_then(move |cx| {
            let tree = olo_kit::agent::tree(cx);
            let field = tree.nodes.iter().find(|n| n.role == "TextInput").map(|f| olo_kit::point(olo_kit::px(f.x + f.width - 4.0), olo_kit::px(f.y + f.height / 2.0)));
            if let Some(at) = field {
                cx.headless_click(at);
            }
            let _ = tx.send(field.is_some());
        });
    });
    assert!(rx.recv_timeout(HANG_GUARD).unwrap(), "the Save panel shows no name field");
    let (tx, rx) = mpsc::channel();
    panel.update(move |_, cx| {
        cx.headless_text_input(olo_kit::TextInputEvent::Insert("plans".into()));
        let _ = tx.send(());
    });
    rx.recv_timeout(HANG_GUARD).expect("the panel didn’t take the name");
    let entered = name();
    assert!(entered.as_deref().is_some_and(|n| n.contains("plans")), "{entered:?}");
    let windows = || {
        olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            let _ = reply.send(cx.window_id());
        })
    };
    let all = windows();

    to_hub(ToHub::CloseAll(all.clone()));
    let question = app.question();
    assert!(shows(&question, "Save changes to 2 documents before closing?"), "{:?}", shown(&question));
    press(&question, "Cancel");
    assert_eq!(app.act_ended(), "ended");
    ended(&question, "the question put away");
    assert_eq!(windows().len(), all.len(), "a window closed behind Cancel");
    assert!(panel.is_open() && name() == entered, "Cancel put the clean window's Save panel away");

    to_hub(ToHub::CloseAll(all));
    let question = app.question();
    press(&question, "Save All");
    assert_eq!(app.act_ended(), "closed");
    app.quit_done();
    assert_eq!((text_in(&notes), text_in(&plan)), ("Notes for today".to_owned(), "Plan for June".to_owned()));
    drop(third);
}

/// A header and footer a row's disk couldn't keep: the row is saved,
/// nothing closes, and each window says so once the question has gone,
/// so the person can read why. Before, Quit closed the window over the
/// only copy of the header and footer.
#[test]
fn a_header_and_footer_a_row_couldnt_keep_are_said_after_the_question() {
    if !own_program("a_header_and_footer_a_row_couldnt_keep_are_said_after_the_question") {
        return;
    }
    let app = App::start();
    doc::testing::refuse_attributes_in(&app.dir);
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"));
    for path in [&notes, &plan] {
        on(&opened(path), |d, _| {
            typed(d, " for today");
            d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
        });
    }
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    assert_eq!(app.act_ended(), "alerts");
    ended(&question, "the question gone");
    // (Each window has taken the act's end.)
    for (_, window) in documents() {
        on(&window, |_, _| ());
    }
    for name in ["Notes.md", "Plan.md"] {
        let title = crate::page_not_kept_said(name, false).split("\n\n").next().unwrap().to_owned();
        assert!(says(&title), "{:?}", said());
    }
    assert_eq!(documents().len(), 2, "a window closed");
    assert_eq!((text_in(&notes), text_in(&plan)), ("Notes for today".to_owned(), "Plan for today".to_owned()));
    close_what_is_left();
    app.quit_done();
}

/// The alert about a header and footer the act's first window couldn't
/// keep asks to come forward after its window does, so the alert ends in
/// front with the keyboard. Before, the window asked after its alert,
/// took the keyboard from it, and Return typed a new line into the
/// document instead of putting the alert away. (The other window kept
/// what it had and says nothing: only the first comes forward.)
#[test]
fn the_alert_about_a_header_and_footer_comes_forward_after_its_window() {
    if !own_program("the_alert_about_a_header_and_footer_comes_forward_after_its_window") {
        return;
    }
    let app = App::start();
    doc::testing::refuse_attributes_in(&app.dir);
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"));
    on(&opened(&notes), |d, _| {
        typed(d, " for today");
        d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
    });
    on(&opened(&plan), |d, _| typed(d, " for today"));
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    assert_eq!(app.act_ended(), "alerts");
    ended(&question, "the question gone");
    // (Each window has taken the act's end.)
    for (_, window) in documents() {
        on(&window, |_, _| ());
    }
    let title = crate::page_not_kept_said("Notes.md", false).split("\n\n").next().unwrap().to_owned();
    let asked: Vec<(u64, Vec<String>)> = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
        cx.flush_then(move |cx| {
            let _ = reply.send((cx.asked_forward(), olo_kit::agent::tree(cx).nodes.into_iter().filter_map(|n| n.name).collect()));
        });
    });
    let last = asked.iter().max_by_key(|(at, _)| *at).map(|(_, said)| said.clone()).unwrap_or_default();
    assert!(last.iter().any(|line| line.contains(&title)), "the last window to come forward wasn’t the alert: {last:?}");
    close_what_is_left();
    app.quit_done();
}

/// A window that took the file Save All made beside its original keeps
/// its mode, its text and its Undo: its next Save writes that file
/// without asking, and Undo still reaches what was typed before.
#[test]
fn a_window_that_took_its_new_file_keeps_its_undo() {
    if !own_program("a_window_that_took_its_new_file_keeps_its_undo") {
        return;
    }
    let app = App::start();
    let plan = app.dir.join("Plan.rtf");
    std::fs::write(&plan, theirs_rtf("Plan")).unwrap();
    let window = opened_rich(&plan);
    on(&window, |d, _| {
        d.choose_language("markdown");
        typed(d, " for June");
    });
    let notes = app.file("Notes.md", "Notes");
    on(&opened(&notes), |d, _| typed(d, " for today"));
    put_theirs(&notes, "Their notes")();
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    app.reported();
    let md = app.dir.join("Plan.md");
    assert_eq!(on(&window, |d, _| (d.path.clone(), d.doc.edited(), d.mode.is_styled())), (Some(md.clone()), false, false));
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");

    on(&window, |d, cx| {
        typed(d, " and July");
        d.command("save", cx);
    });
    settled(&window, "saved");
    assert_eq!(text_in(&md), "Plan for June and July");
    assert_eq!(std::fs::read(&plan).unwrap(), theirs_rtf("Plan"));
    on(&window, |d, cx| {
        d.command("undo", cx);
        d.command("undo", cx);
    });
    assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Plan");
    close_what_is_left();
    app.quit_done();
}

/// The notice is sent before StyledEdit quits, however long it takes to
/// write its receipt: the last document closed, the app runs on until
/// the notice is on its way.
#[test]
fn the_notice_is_sent_before_styled_edit_quits() {
    if !own_program("the_notice_is_sent_before_styled_edit_quits") {
        return;
    }
    let app = App::start();
    let (hold, held) = mpsc::channel();
    *lock(&tests_seam::NOTICE_HELD) = Some(held);
    new_document("Ideas");
    new_document("Plans");
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    assert_eq!(app.act_ended(), "closed");
    assert!(documents().is_empty(), "a document is still open");
    // (Still running: the app takes this.)
    hub(|_| ());
    let _ = hold.send(());
    let (note, receipt) = app.notice();
    assert!(note.body.contains("Untitled.md") && receipt.is_some(), "{note:?}");
    app.quit_done();
}

/// A run that wrote at one name twice, the first file moved away before
/// the second was written there, names in its receipt the file it wrote
/// last, once however many of its rows give it. The receipt is kept
/// beside as many as StyledEdit keeps, all written later by the clock's
/// reckoning. Before, the receipt named the first file, which had gone,
/// so Show in Tracker showed only the folder; and the receipt just
/// written went as the oldest, so it showed nothing at all.
#[test]
fn a_runs_receipt_names_the_last_file_it_wrote_at_each_name() {
    if !own_program("a_runs_receipt_names_the_last_file_it_wrote_at_each_name") {
        return;
    }
    let app = App::start();
    let receipts = olo_kit::lint::own_state_dir().join("styled-edit").join("saved");
    std::fs::create_dir_all(&receipts).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(86_400);
    for n in 0..200 {
        let receipt = std::fs::File::create(receipts.join(format!("{n:064x}"))).unwrap();
        receipt.set_modified(later).unwrap();
    }
    new_document("Ideas");
    new_document("Plans");
    to_hub(ToHub::Quit);
    let question = app.question();
    let (act, round) = hub(|hub| hub.act_run()).expect("Quit started no act");
    let notes = app.dir.join("Notes.md");
    let identity = |p: &Path| olo_kit::files::Identity::of(&std::fs::symlink_metadata(p).unwrap());
    std::fs::write(&notes, "the run's first").unwrap();
    let moved = identity(&notes);
    std::fs::rename(&notes, app.dir.join("Moved.md")).unwrap();
    std::fs::write(&notes, "the run's last").unwrap();
    let last = identity(&notes);
    to_hub(ToHub::RowFile(act, round, notes.clone(), moved));
    to_hub(ToHub::RowFile(act, round, notes.clone(), last));
    let new_files = vec![notes.clone(), notes.clone()];
    to_hub(ToHub::SaveAll(act, round, olo_kit::widgets::SaveAllEvent::Done(olo_kit::widgets::SaveAllAnswer::Stopped { new_files })));
    let (_, receipt) = app.notice();
    let receipt = receipt.expect("the notice has no receipt");
    assert!(tests_seam::receipt_at(&receipt).exists(), "the receipt just written went as the oldest");
    assert_eq!(tests_seam::receipt(&receipt), [(app.dir.clone(), vec![notes.clone()])]);
    assert_eq!(olo_kit::save_all::receipt::still_there("styled-edit", &receipt), [notes], "the receipt named a file the run wrote before its last");
    press(&question, "Cancel");
    to_hub(ToHub::Quit);
    press(&app.question(), "Don’t Save");
    app.quit_done();
}

/// A notice clicked as it shows, before StyledEdit has done anything
/// more with it, reveals what the run saved, and one closed then leaves
/// nothing of it kept. Before, the app heard of the notice's receipt
/// only after the notice had gone out: the click found no receipt and
/// revealed nothing, and the receipt came after the notice had closed
/// and was kept for as long as StyledEdit ran.
#[test]
fn a_notice_clicked_as_it_shows_reveals_what_was_saved() {
    if !own_program("a_notice_clicked_as_it_shows_reveals_what_was_saved") {
        return;
    }
    let app = App::start();
    let reveals = tests_seam::listen(&tests_seam::REVEALS);
    let shown = tests_seam::listen(&tests_seam::SHOWN);
    let (go, held) = mpsc::channel();
    *lock(&tests_seam::SHOWN_HELD) = Some(held);
    let windows = [new_document("Ideas"), new_document("Plans")];
    let staying = opened(&app.file("Notes.md", "Notes"));
    to_hub(ToHub::CloseAll(windows.iter().map(|w| w.id()).collect()));
    press(&app.question(), "Save All");
    let id = shown.recv_timeout(HANG_GUARD).expect("StyledEdit showed no notice");
    to_hub(ToHub::Note(NoteEvent::Action { id, key: "default".into(), token: None }));
    to_hub(ToHub::Note(NoteEvent::Closed { id }));
    let _ = go.send(());
    let (_, receipt) = app.notice();
    assert!(receipt.is_some(), "the notice has no receipt");
    assert!(hub(|hub| hub.notes_shown()).is_empty(), "the receipt of a notice that had closed was kept");
    let mut revealed = reveals.recv_timeout(HANG_GUARD).expect("the click revealed nothing");
    revealed.sort();
    assert_eq!(revealed, [app.dir.join("Untitled 2.md"), app.dir.join("Untitled.md")]);
    staying.close();
    app.quit_done();
}

/// A notice clicked as StyledEdit's last window goes still has Tracker
/// shown what was saved: StyledEdit runs on until it has asked. Before,
/// the click's worker kept nothing running, and StyledEdit quit as the
/// notice let it go, with Tracker not yet asked.
#[test]
fn a_notice_clicked_as_styled_edit_quits_still_shows_what_was_saved() {
    if !own_program("a_notice_clicked_as_styled_edit_quits_still_shows_what_was_saved") {
        return;
    }
    let app = App::start();
    let reveals = tests_seam::listen(&tests_seam::REVEALS);
    let revealing = tests_seam::listen(&tests_seam::REVEALING);
    let shown = tests_seam::listen(&tests_seam::SHOWN);
    let let_go = tests_seam::listen(&tests_seam::LET_GO);
    let (shown_go, held) = mpsc::channel();
    *lock(&tests_seam::SHOWN_HELD) = Some(held);
    let windows = [new_document("Ideas"), new_document("Plans")];
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    let id = shown.recv_timeout(HANG_GUARD).expect("StyledEdit showed no notice");
    assert_eq!(app.act_ended(), "closed");
    // (Every window gone: the notice alone keeps StyledEdit running.)
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while windows.iter().any(|w| w.is_open()) || question.is_open() {
        assert!(std::time::Instant::now() < deadline, "Quit left a window open");
        std::thread::yield_now();
    }
    let (reveal_go, held) = mpsc::channel();
    *lock(&tests_seam::REVEAL_HELD) = Some(held);
    to_hub(ToHub::Note(NoteEvent::Action { id, key: "default".into(), token: None }));
    revealing.recv_timeout(HANG_GUARD).expect("the click asked Tracker nothing");
    shown_go.send(()).unwrap();
    let_go.recv_timeout(HANG_GUARD).expect("the notice never let StyledEdit go");
    // (Were StyledEdit to quit now, its end would come before this.)
    let (tx, hub_answered) = mpsc::channel();
    to_hub(ToHub::Test(Box::new(move |_| {
        let _ = tx.send(());
    })));
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while hub_answered.try_recv().is_err() {
        assert!(app.ended.try_recv().is_err(), "StyledEdit quit with Tracker not yet asked to show what it saved");
        assert!(std::time::Instant::now() < deadline, "hit the hang guard waiting for the app");
        std::thread::yield_now();
    }
    reveal_go.send(()).unwrap();
    let mut revealed = reveals.recv_timeout(HANG_GUARD).expect("the click revealed nothing");
    revealed.sort();
    assert_eq!(revealed, [app.dir.join("Untitled 2.md"), app.dir.join("Untitled.md")]);
    app.quit_done();
}

/// A clean window with Save As open closes on Quit, its panel with it,
/// and StyledEdit quits.
#[test]
fn a_clean_window_with_save_as_open_closes_on_quit() {
    if !own_program("a_clean_window_with_save_as_open_closes_on_quit") {
        return;
    }
    let app = App::start();
    let window = opened(&app.file("Notes.md", "Notes"));
    on(&window, |d, cx| d.command("save-as", cx));
    settled(&window, "the Save panel open");
    assert!(on(&window, |d, _| d.saving.is_some()), "no Save panel");
    to_hub(ToHub::Quit);
    assert_eq!(app.act_ended(), "closed");
    app.quit_done();
}

#[test]
fn cancelling_log_out_while_styled_edit_words_the_question_opens_no_window() {
    use olo_kit::SessionEndEvent::{Cancelled, Ending};
    if !own_program("cancelling_log_out_while_styled_edit_words_the_question_opens_no_window") {
        return;
    }
    let app = App::start();
    new_document("Ideas");
    new_document("Plans");
    let started = tests_seam::listen(&tests_seam::WORDING);
    let posted = tests_seam::listen(&tests_seam::WORDED);
    let (resume, pause) = mpsc::channel();
    *lock(&tests_seam::WORDING_HELD) = Some(pause);
    to_hub(ToHub::Session(Ending { serial: 8, why: olo_kit::SessionEnd::LogOut }));
    started.recv_timeout(HANG_GUARD).expect("StyledEdit never started its question");
    to_hub(ToHub::Session(Cancelled { serial: 8 }));
    assert_eq!(app.act_ended(), "ended");
    resume.send(()).unwrap();
    posted.recv_timeout(HANG_GUARD).expect("StyledEdit never received the worded question");
    assert_eq!(documents().len(), 2);
    assert!(app.questions.try_recv().is_err(), "StyledEdit showed a question after Log Out was cancelled");
}

/// A second Quit arrives as the question closes while the app is busy.
/// StyledEdit used to drop that Quit.
#[test]
fn quitting_as_the_question_closes_asks_again() {
    if !own_program("quitting_as_the_question_closes_asks_again") {
        return;
    }
    let app = App::start();
    new_document("Ideas");
    new_document("Plans");
    to_hub(ToHub::Quit);
    let again = app.question();
    let ((there, busy), (go, held)) = (mpsc::channel(), mpsc::channel::<()>());
    to_hub(ToHub::Test(Box::new(move |_| {
        let _ = there.send(());
        let _ = held.recv_timeout(HANG_GUARD);
    })));
    busy.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the app to be busy");
    press(&again, "Cancel");
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while again.is_open() {
        assert!(std::time::Instant::now() < deadline, "the question stayed up after Cancel");
        std::thread::yield_now();
    }
    to_hub(ToHub::Quit);
    drop(go);
    assert_eq!(app.act_ended(), "ended");
    press(&app.question(), "Cancel");
    assert_eq!(app.act_ended(), "ended");
    assert_eq!(documents().len(), 2);
    close_what_is_left();
    app.quit_done();
}

/// The alert that a saved row's header and footer couldn't be kept comes
/// before anything else is asked or closed. With another document
/// changed after its own row was saved, the act ends there, both windows
/// open; the next Quit asks about the changed one. Before, it was asked
/// about at once, and its Don't Save closed the other window, saved and
/// clean, over the only copy of its header and footer.
#[test]
fn a_header_and_footer_alert_comes_before_any_other_question() {
    if !own_program("a_header_and_footer_alert_comes_before_any_other_question") {
        return;
    }
    let app = App::start();
    doc::testing::refuse_attributes_in(&app.dir);
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"));
    let (first, second) = (opened(&notes), opened(&plan));
    on(&first, |d, _| typed(d, " for today"));
    on(&second, |d, _| {
        typed(d, " for June");
        d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
    });
    let release = hold_next(&second);
    let first_saved = saved_next(&first);

    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    first_saved.recv_timeout(HANG_GUARD).expect("the first row wasn’t saved");
    on(&first, |d, _| typed(d, " and tomorrow"));
    let heard = tests_seam::listen(&tests_seam::HEARD);
    released(&second, release, "the second row saved");
    assert_eq!(heard.recv_timeout(HANG_GUARD).unwrap(), "ended alerts", "asked before the header and footer were said");
    assert_eq!(app.act_ended(), "alerts");
    on(&second, |_, _| ());
    let title = crate::page_not_kept_said("Plan.md", false).split("\n\n").next().unwrap().to_owned();
    assert!(says(&title), "{:?}", said());
    assert_eq!(documents().len(), 2, "a window closed");
    assert!(on(&first, |d, _| d.doc.edited()), "the change made after its row was lost");
    assert!(on(&second, |d, _| d.doc.page.is_some()), "the header and footer left the window");

    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md"));
    press_in_alert("Cancel");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A failure report holds the act until it is read: Quit asked again
/// brings it forward and asks nothing more, a question the app heard of
/// only once its report was up stays up, and a header and footer a
/// saved row couldn't keep are said, and counted as said, only once OK
/// is pressed. Before, the act ended as the report showed: Quit asked
/// again over it, and the alert opened over it.
#[test]
fn a_failure_report_holds_the_act_until_it_is_read() {
    if !own_program("a_failure_report_holds_the_act_until_it_is_read") {
        return;
    }
    let app = App::start();
    doc::testing::refuse_attributes_in(&app.dir);
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"));
    let (first, second) = (opened(&notes), opened(&plan));
    on(&first, |d, _| typed(d, " for today"));
    on(&second, |d, _| {
        typed(d, " for June");
        d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
    });
    put_theirs(&notes, "Their notes")();
    let said_flag = |w: &WindowHandle<DocView>| {
        let state: serde_json::Value = serde_json::from_str(&on(w, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        state["page_not_kept_said"] == true
    };
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    app.reported();
    to_hub(ToHub::Quit);
    hub(|_| ());
    let alert = crate::page_not_kept_said("Plan.md", false).split("\n\n").next().unwrap().to_owned();
    assert!(shows(&question, &olo_kit::tr!("“{}” changed outside this window.", "Notes.md")), "{:?}", shown(&question));
    assert!(!says(&alert), "the header and footer alert opened over the report");
    assert!(!said_flag(&second), "an alert not yet shown counts as said");
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    on(&second, |_, _| ());
    assert!(says(&alert), "{:?}", said());
    assert!(said_flag(&second), "the alert shown doesn't count as said");
    assert!(app.questions.try_recv().is_err(), "Quit asked again under the report");
    close_what_is_left();
    app.quit_done();
}

/// A copy never takes the name of the file it was read from: a Rich Text
/// file another program wrote, read through a link whose file went while
/// it was read, goes beside under the next name, after a reload too.
/// Before, the copy took the gone file's name, and the link opened the
/// copy.
#[test]
fn a_copy_never_takes_the_name_of_the_file_it_was_read_from() {
    if !own_program("a_copy_never_takes_the_name_of_the_file_it_was_read_from") {
        return;
    }
    let app = App::start();
    let target = app.dir.join("Memo 2.rtf");
    std::fs::write(&target, theirs_rtf("Memo")).unwrap();
    std::os::unix::fs::symlink("Memo 2.rtf", app.dir.join("Memo.rtf")).unwrap();
    doc::testing::when_opened(&app.dir.join("Memo.rtf"), move || std::fs::remove_file(&target).unwrap());
    let memo = opened_rich(&app.dir.join("Memo.rtf"));
    on(&memo, |d, _| typed(d, " for June"));
    let state: serde_json::Value = serde_json::from_str(&on(&memo, |d, cx| d.save_state(cx)).unwrap()).unwrap();
    hub(move |hub| hub.restore(serde_json::from_value(serde_json::json!([state])).unwrap()));
    settled(&documents().last().unwrap().1, "restored");
    memo.close();
    ended(&memo, "closed");
    let ideas = new_document("Ideas");
    let untitled = format!("{}.md", on(&ideas, |d, _| d.title()));

    to_hub(ToHub::Quit);
    let question = app.question();
    assert!(shows(&question, "→ Memo 3.rtf"), "{:?}", shown(&question));
    press(&question, "Save All");
    app.notice();
    app.quit_done();
    assert_eq!(names_in(&app.dir), ["Memo 3.rtf", "Memo.rtf", untitled.as_str()]);
    assert_eq!(rich_text_in(&app.dir.join("Memo 3.rtf")), "Memo for June");
}

/// Files named from the folder StyledEdit was started in (“Report.docx”,
/// “Papers/Plan.docx”, and a copy an older build kept by such a name) are
/// saved beside where they are, and the receipt names them whole: Show
/// in Tracker from another folder shows them. Before, a bare name's row
/// had no folder to be saved in, and other names stayed relative.
#[test]
fn files_named_from_the_starting_folder_are_saved_where_they_are() {
    if !own_program("files_named_from_the_starting_folder_are_saved_where_they_are") {
        return;
    }
    let app = App::start();
    let reveals = tests_seam::listen(&tests_seam::REVEALS);
    let papers = app.dir.join("Papers");
    std::fs::create_dir(&papers).unwrap();
    let rich = crate::convert::to_rich("Agenda", &[super::Run { len: 6, style: Style::default() }], &[], Align::Left);
    for path in [app.dir.join("Report.docx"), papers.join("Plan.docx"), papers.join("Minutes.docx")] {
        std::fs::write(path, olo_richtext::write_docx(&rich).unwrap()).unwrap();
    }
    std::env::set_current_dir(&app.dir).unwrap();
    let staying = opened(&app.file("Notes.md", "Notes"));
    let mut copies = Vec::new();
    for name in ["Report.docx", "Papers/Plan.docx", "Papers/Minutes.docx"] {
        let before = documents().len();
        let (release, answered) = hold_import();
        let args = vec![name.to_owned()];
        hub(move |hub| hub.handle_args(&args, None));
        imported(release, answered);
        let window = documents().into_iter().nth(before).expect("no window for the file named").1;
        settled(&window, "read");
        on(&window, |d, _| typed(d, " for May"));
        copies.push(window);
    }
    // (As a build that kept the name as given wrote it.)
    let mut older: serde_json::Value = serde_json::from_str(&on(&copies[2], |d, cx| d.save_state(cx)).unwrap()).unwrap();
    older["copied_from"] = "Papers/Minutes.docx".into();
    copies[2].close();
    ended(&copies[2], "closed");
    hub(move |hub| hub.restore(serde_json::from_value(serde_json::json!([older])).unwrap()));
    let restored = documents().last().unwrap().1.clone();
    settled(&restored, "restored");
    copies[2] = restored;

    to_hub(ToHub::CloseAll(copies.iter().map(|w| w.id()).collect()));
    let question = app.question();
    press(&question, "Save All");
    let (_, receipt) = app.notice();
    assert_eq!(app.act_ended(), "closed");
    let receipt = receipt.expect("no receipt");
    let (report, plan, minutes) = (app.dir.join("Report.rtf"), papers.join("Plan.rtf"), papers.join("Minutes.rtf"));
    assert_eq!(tests_seam::receipt(&receipt), [(app.dir.clone(), vec![report.clone()]), (papers.clone(), vec![plan.clone(), minutes.clone()])]);
    std::env::set_current_dir("/").unwrap();
    let show = format!("{}{receipt}", olo_protocol::notifications::SHOW_SAVED);
    assert!(hub(move |hub| hub.show_saved_args(&[show])));
    assert_eq!(reveals.recv_timeout(HANG_GUARD).unwrap(), [report, plan, minutes]);
    drop(staying);
    close_what_is_left();
    app.quit_done();
}

#[test]
fn quit_asks_about_a_document_opened_under_the_first_question() {
    if !own_program("quit_asks_about_a_document_opened_under_the_first_question") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let plan = app.file("Plan.md", "Plan");
    on(&opened(&notes), |d, _| typed(d, " for today"));
    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md"));
    on(&opened(&plan), |d, _| typed(d, " for June"));
    let heard = tests_seam::listen(&tests_seam::HEARD);
    press_in_own_question("Save");
    assert_eq!(heard.recv_timeout(HANG_GUARD).unwrap(), "asked Plan.md");
    app.asked_about("Plan.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Plan.md"));
    press_in_own_question("Save");
    app.quit_done();
    assert_eq!((text_in(&notes), text_in(&plan)), ("Notes for today".into(), "Plan for June".into()));
}

/// Don't Save in a document's own question on Quit, given after the
/// document itself changed under it, asks once more, then closes it.
/// Before, the window asked again by itself, and the act, still at the
/// revision of the first count, asked a third time.
#[test]
fn a_document_changed_under_its_quit_question_is_asked_once_more() {
    if !own_program("a_document_changed_under_its_quit_question_is_asked_once_more") {
        return;
    }
    let app = App::start();
    let notes = app.file("Notes.md", "Notes");
    let window = opened(&notes);
    on(&window, |d, _| typed(d, " for today"));
    let quitting = olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md");

    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &quitting);
    on(&window, |d, _| typed(d, " and tomorrow"));
    press_in_alert("Don’t Save");
    app.asked_about("Notes.md", &quitting);
    let heard = tests_seam::listen(&tests_seam::HEARD);
    press_in_alert("Don’t Save");
    assert_eq!(heard.recv_timeout(HANG_GUARD).unwrap(), "ended closed", "asked a third time");
    assert_eq!(app.act_ended(), "closed");
    app.quit_done();
    assert!(app.own.try_recv().is_err(), "asked a third time");
    assert_eq!(text_in(&notes), "Notes");
}

/// A question about named files opens without a look at the folder for
/// new documents: a share there that stopped answering keeps nothing
/// from being asked. With a new document among them, the folder is read.
#[test]
fn named_files_are_asked_about_without_the_folder_for_new_documents() {
    if !own_program("named_files_are_asked_about_without_the_folder_for_new_documents") {
        return;
    }
    let app = App::start();
    let looks = tests_seam::listen(&tests_seam::SETTLED_IN);
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"));
    on(&opened(&notes), |d, _| typed(d, " for today"));
    on(&opened(&plan), |d, _| typed(d, " for June"));

    to_hub(ToHub::Quit);
    let question = app.question();
    assert!(looks.try_recv().is_err(), "the folder for new documents was looked at for named files");
    press(&question, "Cancel");
    assert_eq!(app.act_ended(), "ended");

    new_document("Ideas");
    to_hub(ToHub::Quit);
    let question = app.question();
    assert_eq!(looks.try_recv().ok(), Some(app.dir.clone()));
    press(&question, "Cancel");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A new document keeps the language it opened in: after a switch to
/// German, its row and its file are “Untitled” names, numbered past the
/// English names in its folder, one of them made after the question
/// opened. Before, its row took a German name, and an English file with
/// its number under another ending went unseen.
#[test]
fn a_new_document_is_saved_in_the_language_it_opened_in() {
    if !own_program("a_new_document_is_saved_in_the_language_it_opened_in") {
        return;
    }
    let app = App::start();
    assert_eq!(app.new_documents_in(&app.dir), "en");
    let ideas = new_document("Ideas");
    assert_eq!(on(&ideas, |d, _| d.title()), "Untitled");
    let named = opened(&app.file("Notes.md", "Notes"));
    on(&named, |d, _| typed(d, " for today"));
    app.file("Untitled.rtf", "");
    olo_kit::words::set("de");
    on(&named, |_, cx| cx.invalidate());
    // (Reads in English, after each New, may come first.)
    while app.folder_read(&app.dir) != "de" {}

    to_hub(ToHub::Quit);
    let question = app.question();
    assert!(shows(&question, "→ Untitled 2.md"), "{:?}", shown(&question));
    app.file("Untitled 2.rtf", "");
    press(&question, olo_kit::words::tr("Save All"));
    app.notice();
    app.quit_done();
    assert_eq!(names_in(&app.dir), ["Notes.md", "Untitled 2.rtf", "Untitled 3.md", "Untitled.rtf"]);
    assert_eq!(text_in(&app.dir.join("Untitled 3.md")), "Ideas");
}

/// A row whose place changed before its turn (a plain file given styles
/// while an earlier row was saving) is not started: its file and folder
/// stay as they were, and StyledEdit asks about it again. Before the
/// check at its turn, the row wrote its old plan.
#[test]
fn a_row_whose_place_changed_before_its_turn_is_asked_about_again() {
    if !own_program("a_row_whose_place_changed_before_its_turn_is_asked_about_again") {
        return;
    }
    let app = App::start();
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Trip plan.txt", "Trip plan"));
    let (first, second) = (opened(&notes), opened(&plan));
    on(&first, |d, _| typed(d, " for today"));
    on(&second, |d, _| typed(d, " for June"));
    let release = hold_next(&first);

    to_hub(ToHub::Quit);
    let question = app.question();
    assert!(!shows(&question, "→ "), "{:?}", shown(&question));
    press(&question, "Save All");
    on(&second, |d, _| d.doc.restyle(0..4, 0..0, |s| s.bold = true));
    let heard = tests_seam::listen(&tests_seam::HEARD);
    released(&first, release, "the first row saved");
    assert_eq!(heard.recv_timeout(HANG_GUARD).unwrap(), "asked Trip plan.txt", "the row was written to its old place");
    app.asked_about("Trip plan.txt", &olo_kit::tr!("Save changes to “{}” before quitting?", "Trip plan.txt"));
    assert_eq!(names_in(&app.dir), ["Notes.md", "Trip plan.txt"]);
    assert_eq!(text_in(&plan), "Trip plan");
    press_in_alert("Cancel");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A run's failure report up, “Plan.md” saved by it on a disk that keeps
/// no header and footer beside a file, the alert about them not yet
/// said: the report, Plan's window and the alert's title.
fn page_not_said(app: &App) -> (WindowHandle<SaveAllQuestion>, WindowHandle<DocView>, String) {
    doc::testing::refuse_attributes_in(&app.dir);
    let (notes, plan) = (app.file("Notes.md", "Notes"), app.file("Plan.md", "Plan"));
    let (first, second) = (opened(&notes), opened(&plan));
    on(&first, |d, _| typed(d, " for today"));
    on(&second, |d, _| {
        typed(d, " for June");
        d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
    });
    put_theirs(&notes, "Their notes")();
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    app.reported();
    let alert = crate::page_not_kept_said("Plan.md", false).split("\n\n").next().unwrap().to_owned();
    assert!(!says(&alert), "the alert opened over the report");
    (question, second, alert)
}

/// A header and footer a saved row couldn't keep, not yet said while the
/// run's report is up, keep their window open: its close box or File ▸
/// Close says the alert and the window stays, and the next Close closes
/// it. An alert that can't be opened counts as nothing said, and the
/// window stays for the next Close. Before, Close closed the window over
/// the only copy of them unsaid, and the alert counted as said before it
/// had opened.
#[test]
fn a_header_and_footer_not_yet_said_keep_their_window_open() {
    if !own_program("a_header_and_footer_not_yet_said_keep_their_window_open") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    // (Whether the window is open, and its header and footer and whether
    // they were said, once it has taken its close box or File ▸ Close.)
    let close_box = |window: &WindowHandle<DocView>| {
        window.with(|cx| cx.request_close());
        answer(window, |d| (d.doc.page.is_some(), d.page_not_kept_said))
    };
    let file_close = |window: &WindowHandle<DocView>| {
        window.update(|d, cx| {
            d.command("close", cx);
        });
        answer(window, |d| (d.doc.page.is_some(), d.page_not_kept_said))
    };
    olo_kit::refuse_headless_window("StyledEdit");
    assert_eq!(close_box(&plan), Some((true, false)), "closed over the header and footer, or an alert that never opened counted as said");
    assert_eq!(file_close(&plan), Some((true, true)), "File ▸ Close closed over the only copy of the header and footer");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    on(&plan, |_, _| ());
    assert_eq!(said_times(&alert), 1, "said again once the report was read: {:?}", said());
    assert_eq!(close_box(&plan), None, "the window stayed once the alert was said");
    close_what_is_left();
    app.quit_done();
}

/// `window` saved as a reload keeps it, closed, and restored once
/// `meanwhile` has run: the window that comes back.
fn reloaded(window: WindowHandle<DocView>, meanwhile: impl FnOnce()) -> WindowHandle<DocView> {
    let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
    window.close();
    ended(&window, "closed for the reload");
    meanwhile();
    hub(move |hub| hub.restore(serde_json::from_value(serde_json::json!([state])).unwrap()));
    documents().last().unwrap().1.clone()
}

/// The title reported when an open window can't read its file again.
fn cant_open_said(name: &str) -> String {
    olo_kit::tr!("“{}” couldn’t be read again.", name)
}

/// Plan.md (`path`) moved aside and a folder put at its name, so that a
/// window's read of it fails. What it returns puts Plan.md back.
fn folder_at(path: &Path) -> impl FnOnce() + use<> {
    let (path, aside) = (path.to_owned(), path.with_extension("aside"));
    std::fs::rename(&path, &aside).unwrap();
    std::fs::create_dir(&path).unwrap();
    move || {
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&aside, &path).unwrap();
    }
}

/// `window` changed, then Plan.md put back at its name as it was
/// (`plan_back`: the very file the window's read couldn't reach), and
/// the window reloaded with its changes if `reload`: its own Save asks
/// in the Save panel, which says StyledEdit can't tell whether the file
/// changed, and Save All writes nothing there either (its row says the
/// same). The window that comes back.
fn writes_nothing_at(app: &App, window: &WindowHandle<DocView>, path: &Path, plan_back: impl FnOnce(), reload: bool) -> WindowHandle<DocView> {
    on(window, |d, _| typed(d, " again"));
    plan_back();
    let window = if reload { reloaded(window.clone(), || ()) } else { window.clone() };
    settled(&window, "changed, with its file back");
    on(&window, |d, cx| d.command("save", cx));
    let panel = save_panel(&window);
    let cant_tell = olo_kit::tr!("StyledEdit can’t tell whether “{}” changed outside this window.", "Plan.md");
    assert!(says(&cant_tell), "{:?}", said());
    to_panel(&window, &panel, file_panel::PanelMsg::Cancel);
    ended(&panel, "the Save panel put away");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "Plan for June", "Save wrote over the file at a name the window couldn't read");
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    app.reported();
    assert!(shows(&question, &cant_tell), "{:?}", shown(&question));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "Plan for June", "Save All wrote over the file at a name the window couldn't read");
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    window
}

/// Quit, with Notes.md and Plan.md unsaved, answered Don't Save: the
/// program ends.
fn quits_unsaved(app: &App) {
    to_hub(ToHub::Quit);
    press(&app.question(), "Don’t Save");
    app.quit_done();
}

/// Quit, with Notes.md the one document unsaved, answered Don't Save:
/// the program ends.
fn quits_without_notes(app: &App) {
    to_hub(ToHub::Quit);
    app.asked_about("Notes.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Notes.md"));
    press_in_own_question("Don’t Save");
    app.quit_done();
}

/// A window's header and footer, as its middle header part, and whether
/// the alert about them was said.
fn minutes(window: &WindowHandle<DocView>) -> (Option<String>, bool) {
    on(window, |d, _| (d.doc.page.as_ref().map(|p| p.header[1].clone()), d.page_not_kept_said))
}

/// A header and footer not yet said come back with their window after a
/// reload, and so does the alert about them, said once the file is read:
/// also when the window is reloaded again before that read is in. Before,
/// a reload while the report was up lost the alert, and the next Close
/// closed the window over them unsaid; a second reload during the first
/// read lost them both.
#[test]
fn a_header_and_footer_not_yet_said_come_back_after_a_reload() {
    if !own_program("a_header_and_footer_not_yet_said_come_back_after_a_reload") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    // (The first restored window's read held while it is reloaded again.)
    let (reading, read) = mpsc::channel();
    let (go, held) = mpsc::channel::<()>();
    doc::testing::when_opened(&app.dir.join("Plan.md"), move || {
        let _ = reading.send(());
        let _ = held.recv_timeout(HANG_GUARD);
    });
    let first = reloaded(plan, || ());
    read.recv_timeout(HANG_GUARD).expect("the restored window never read its file");
    let restored = reloaded(first, || ());
    drop(go);
    settled(&restored, "restored");
    assert_eq!(minutes(&restored), (Some("Minutes".to_owned()), true), "the header and footer or their alert were lost");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    close_what_is_left();
    app.quit_done();
}

/// A header and footer not yet said come back with their window after a
/// reload when their file has gone meanwhile: the window keeps them, and
/// says the alert about them once. Before, they waited for a read that
/// found nothing, unsaid, and the next reload or Close lost them.
#[test]
fn a_header_and_footer_not_yet_said_come_back_without_their_file() {
    if !own_program("a_header_and_footer_not_yet_said_come_back_without_their_file") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let restored = reloaded(plan, || std::fs::remove_file(app.dir.join("Plan.md")).unwrap());
    settled(&restored, "restored");
    assert_eq!(minutes(&restored), (Some("Minutes".to_owned()), true), "the header and footer or their alert were lost");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A header and footer a saved row couldn't keep stay in their window
/// when another program changes its file while the run's report is up:
/// the window reads the new text and keeps them, and the alert about
/// them, still owed, comes once the report is read. Before, that read
/// dropped them both, and nothing was said.
#[test]
fn a_header_and_footer_not_yet_said_stay_through_a_change_read_in() {
    if !own_program("a_header_and_footer_not_yet_said_stay_through_a_change_read_in") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let path = app.dir.join("Plan.md");
    put_theirs(&path, "Their plan")();
    plan.messenger().send(DocMsg::OnDisk(vec![path]));
    settled(&plan, "changed by another program");
    assert_eq!(on(&plan, |d, _| d.doc.text().to_owned()), "Their plan", "the change wasn't read");
    assert_eq!(minutes(&plan), (Some("Minutes".to_owned()), false), "the header and footer were lost, or said over the report");
    assert_eq!(said_times(&alert), 0, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    on(&plan, |_, _| ());
    assert_eq!(minutes(&plan), (Some("Minutes".to_owned()), true), "the alert owed was dropped by the read");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    close_what_is_left();
    app.quit_done();
}

/// A failed live read leaves a copy in the window. A reload must keep
/// it even before the first edit. Save and Save All both need to
/// protect the original if it comes back under the same name.
#[test]
fn a_failed_live_read_keeps_the_text_and_protects_the_original() {
    if !own_program("a_failed_live_read_keeps_the_text_and_protects_the_original") {
        return;
    }
    let app = App::start();
    let notes = opened(&app.file("Notes.md", "Notes"));
    on(&notes, |d, _| typed(d, " for today"));
    let path = app.file("Plan.md", "Plan for June");
    let plan = opened(&path);
    on(&plan, |d, _| d.select_bytes(0..4));
    let put_back = folder_at(&path);
    plan.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
    settled(&plan, "the file became a folder");
    let contents = |window: &WindowHandle<DocView>| answer(window, |d| (d.doc.text().to_owned(), d.bytes(), d.doc.edited()));
    assert_eq!(contents(&plan), Some(("Plan for June".into(), 0..4, false)));
    press_in_alert_saying(cant_open_said("Plan.md"), "OK");
    let plan = reloaded(plan, || ());
    settled(&plan, "restored the copy while its file was unreadable");
    assert_eq!(contents(&plan), Some(("Plan for June".into(), 0..4, false)));
    writes_nothing_at(&app, &plan, &path, put_back, false);
    assert_eq!(text_in(&app.dir.join("Notes.md")), "Notes for today");
    to_hub(ToHub::Quit);
    app.asked_about("Plan.md", &olo_kit::tr!("Save changes to “{}” before quitting?", "Plan.md"));
    press_in_own_question("Don’t Save");
    app.quit_done();
}

/// A header and footer a saved row couldn't keep stay with their window,
/// the alert about them still owed, when its file can't be read again (a
/// folder put at its name while the run's report is up): the window
/// keeps its text and them, says the file couldn't be opened, and later
/// writes nothing at that name. With the report read, the alert about
/// them comes once that alert is put away, never over it. Before, the
/// window closed with them, and nothing was said of them.
#[test]
fn a_header_and_footer_not_yet_said_stay_when_their_file_cant_be_read() {
    if !own_program("a_header_and_footer_not_yet_said_stay_when_their_file_cant_be_read") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let path = app.dir.join("Plan.md");
    let plan_back = folder_at(&path);
    plan.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
    settled(&plan, "read again");
    assert!(says(&cant_open_said("Plan.md")), "{:?}", said());
    assert_eq!(on(&plan, |d, _| d.doc.text().to_owned()), "Plan for June", "the window's text was lost");
    assert_eq!(minutes(&plan), (Some("Minutes".to_owned()), false), "the header and footer were lost, or said over the report");
    assert_eq!(said_times(&alert), 0, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    on(&plan, |_, _| ());
    assert_eq!(minutes(&plan), (Some("Minutes".to_owned()), false), "the alert owed was dropped, or said over the read's");
    assert_eq!(said_times(&alert), 0, "{:?}", said());
    press_in_alert_saying(cant_open_said("Plan.md"), "OK");
    on(&plan, |_, _| ());
    assert_eq!(minutes(&plan), (Some("Minutes".to_owned()), true), "the alert owed was dropped by the read");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    writes_nothing_at(&app, &plan, &path, plan_back, true);
    quits_unsaved(&app);
}

/// A header and footer not yet said come back with their window after a
/// reload when their file can't be read by then (a folder at its name):
/// the window stays with them, says the file couldn't be opened, then,
/// once that alert is put away, the alert about them, once; and later it
/// writes nothing at that name until the person replaces the file in the
/// Save panel. Before, it closed with them unsaid.
#[test]
fn a_header_and_footer_not_yet_said_come_back_when_their_file_cant_be_read() {
    if !own_program("a_header_and_footer_not_yet_said_come_back_when_their_file_cant_be_read") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let path = app.dir.join("Plan.md");
    let mut plan_back = None;
    let restored = reloaded(plan, || plan_back = Some(folder_at(&path)));
    settled(&restored, "restored");
    assert!(says(&cant_open_said("Plan.md")), "{:?}", said());
    assert_eq!(minutes(&restored), (Some("Minutes".to_owned()), false), "the header and footer were lost, or their alert said over the read's");
    assert_eq!(said_times(&alert), 0, "{:?}", said());
    press_in_alert_saying(cant_open_said("Plan.md"), "OK");
    on(&restored, |_, _| ());
    assert_eq!(minutes(&restored), (Some("Minutes".to_owned()), true), "the alert owed was lost");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    let restored = writes_nothing_at(&app, &restored, &path, plan_back.unwrap(), false);
    // Replaced in the Save panel, as the person chose (Save on the name
    // it proposes, then one Replace on its question), the file is the
    // window's own: its next Save writes it, asking nothing.
    on(&restored, |d, cx| d.command("save", cx));
    let panel = save_panel(&restored);
    to_panel(&restored, &panel, file_panel::PanelMsg::Save);
    assert!(says(&olo_kit::tr!("“{}” already exists. Replace it?", "Plan.md")), "{:?}", said());
    to_panel(&restored, &panel, file_panel::PanelMsg::Replace(true));
    settled(&restored, "saved over the file, as chosen");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), " again", "{:?}", said());
    on(&restored, |d, cx| {
        typed(d, " today");
        d.command("save", cx);
    });
    settled(&restored, "saved again");
    assert!(on(&restored, |d, _| d.saving.is_none()), "Save asked again about a file the window had written");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), " again today");
    quits_without_notes(&app);
}

/// A reload's alert about a header and footer comes at once when the
/// alert saying their file couldn't be read can't be shown. Before, it
/// waited for that alert's OK, which never came, and the window could
/// never close.
#[test]
fn a_header_and_footer_alert_waits_for_no_read_error_that_isnt_shown() {
    if !own_program("a_header_and_footer_alert_waits_for_no_read_error_that_isnt_shown") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let path = app.dir.join("Plan.md");
    let restored = reloaded(plan, || {
        // (Plan.md isn't put back: nothing here writes it.)
        let _ = folder_at(&path);
        olo_kit::refuse_headless_window("StyledEdit");
    });
    settled(&restored, "restored");
    assert!(!says(&cant_open_said("Plan.md")), "{:?}", said());
    assert_eq!(minutes(&restored), (Some("Minutes".to_owned()), true), "the alert owed waits for an alert that isn't there");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    quits_without_notes(&app);
}

/// Replace the file with a folder and hold the reader's error until the
/// test releases it. The file watcher may start a stamp check first.
fn hold_folder_read(window: &WindowHandle<DocView>, path: &Path) -> mpsc::Sender<()> {
    let (tell, read) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    on(window, move |d, _| d.read_reply = Some((tell, wait)));
    let _ = folder_at(path);
    window.messenger().send(DocMsg::OnDisk(vec![path.to_owned()]));
    read.recv_timeout(HANG_GUARD).expect("waiting for the reader to find the folder");
    release
}

/// One alert at a time while the file is read: a read (of a folder put
/// at its name) still out when the run's report is put away holds the
/// alert about the header and footer back; the read failing, its error
/// comes first and that alert after its OK. With that alert up, a read
/// that fails again says so after its OK. Before, the alert opened at
/// the report's OK and the read's error over it.
#[test]
fn a_header_and_footer_alert_and_a_read_error_come_one_at_a_time() {
    if !own_program("a_header_and_footer_alert_and_a_read_error_come_one_at_a_time") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let path = app.dir.join("Plan.md");
    let release = hold_folder_read(&plan, &path);
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    on(&plan, |_, _| ());
    assert_eq!(said_times(&alert), 0, "the alert came before the read ended: {:?}", said());
    released(&plan, release, "the read of a folder");
    assert!(says(&cant_open_said("Plan.md")), "{:?}", said());
    assert_eq!(said_times(&alert), 0, "the alert came with the read's error: {:?}", said());
    press_in_alert_saying(cant_open_said("Plan.md"), "OK");
    on(&plan, |_, _| ());
    assert_eq!(said_times(&alert), 1, "{:?}", said());

    std::fs::write(path.join("Inside.txt"), "Inside").unwrap();
    plan.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
    settled(&plan, "read again");
    assert!(!says(&cant_open_said("Plan.md")), "the read's error opened over the alert: {:?}", said());
    press_in_alert_saying(alert.clone(), "OK");
    on(&plan, |_, _| ());
    assert!(says(&cant_open_said("Plan.md")), "the read's error was never said: {:?}", said());
    press_in_alert_saying(cant_open_said("Plan.md"), "OK");
    quits_without_notes(&app);
}

/// A Quit asked for while a window's read error is up, its alert about
/// the header and footer waiting behind it, leaves the read error in
/// front of its window with the keyboard. Before, the act's end brought
/// the window forward over the read error, the alert about the header
/// and footer waited on, and Return typed into the document.
#[test]
fn a_quit_over_a_read_error_leaves_it_the_keyboard() {
    if !own_program("a_quit_over_a_read_error_leaves_it_the_keyboard") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let path = app.dir.join("Plan.md");
    let release = hold_folder_read(&plan, &path);
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    released(&plan, release, "the read of a folder");
    let error = cant_open_said("Plan.md");
    assert!(says(&error), "{:?}", said());
    to_hub(ToHub::Quit);
    assert_eq!(app.act_ended(), "alerts");
    let window_at = on(&plan, |_, cx| cx.asked_forward());
    assert_eq!(said_times(&alert), 0, "the alert came over the read's error: {:?}", said());
    let asked: Vec<(u64, Vec<String>)> = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
        cx.flush_then(move |cx| {
            let _ = reply.send((cx.asked_forward(), olo_kit::agent::tree(cx).nodes.into_iter().filter_map(|n| n.name).collect()));
        });
    });
    let error_at = asked.iter().find(|(_, said)| said.iter().any(|line| line.contains(&error))).map(|(at, _)| *at);
    assert!(error_at.is_some_and(|at| window_at < at), "the window came forward over its read error, which lost the keyboard: {window_at} after {error_at:?}");
    press_in_alert_saying(error, "OK");
    on(&plan, |_, _| ());
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    press_in_alert_saying(alert, "OK");
    quits_without_notes(&app);
}

/// Another program's file put at the name while a read is out, and the
/// read then failing (it opened the folder that was there): the change
/// told meanwhile is looked at, and the window reads that file, the
/// header and footer kept; read, the file is its own to save again.
/// Before, the change was dropped, and the window went on showing what
/// it had.
#[test]
fn a_change_told_while_a_failed_read_was_out_is_read() {
    if !own_program("a_change_told_while_a_failed_read_was_out_is_read") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    let path = app.dir.join("Plan.md");
    let release = hold_folder_read(&plan, &path);
    std::fs::remove_dir(&path).unwrap();
    put_theirs(&path, "Their plan")();
    plan.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
    released(&plan, release, "read the replacement after the folder");
    assert_eq!(on(&plan, |d, _| d.doc.text().to_owned()), "Their plan", "the change told during the read was dropped");
    assert_eq!(minutes(&plan).0.as_deref(), Some("Minutes"));
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    press_in_alert_saying(cant_open_said("Plan.md"), "OK");
    on(&plan, |_, _| ());
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    // Read, the file is the window's own again: its Save writes it.
    on(&plan, |d, cx| {
        typed(d, " too");
        d.command("save", cx);
    });
    settled(&plan, "saved");
    assert!(on(&plan, |d, _| d.saving.is_none()), "Save asked about the file the window had read");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "Their plan too");
    quits_without_notes(&app);
}

/// A header and footer a saved row couldn't keep, saved again by the
/// person's own Save while the run's report is up, are said by that Save
/// alone: the report read, nothing more is said. Before, the alert came
/// a second time.
#[test]
fn a_header_and_footer_said_by_a_later_save_are_not_said_again() {
    if !own_program("a_header_and_footer_said_by_a_later_save_are_not_said_again") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    on(&plan, |d, cx| {
        typed(d, " and July");
        d.command("save", cx);
    });
    settled(&plan, "saved again");
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    on(&plan, |_, _| ());
    assert_eq!(said_times(&alert), 1, "said twice: {:?}", said());
    close_what_is_left();
    app.quit_done();
}

/// A header and footer a saved row couldn't keep, saved again by the
/// person's own Save while the run's report is up, its alert refused by
/// the display: the alert is still owed and nothing counts as said, and
/// the report read says it once. Before, that Save settled the alert
/// unseen, and the next Close closed the window over the only copy of
/// them.
#[test]
fn a_header_and_footer_a_later_save_couldnt_say_are_said_after_the_report() {
    if !own_program("a_header_and_footer_a_later_save_couldnt_say_are_said_after_the_report") {
        return;
    }
    let app = App::start();
    let (question, plan, alert) = page_not_said(&app);
    olo_kit::refuse_headless_window("StyledEdit");
    on(&plan, |d, cx| {
        typed(d, " and July");
        d.command("save", cx);
    });
    settled(&plan, "saved again");
    assert_eq!(on(&plan, |d, _| (d.page_alert.is_some(), d.page_not_kept_said)), (true, false), "an alert that never opened was settled, or counted as said");
    assert_eq!(said_times(&alert), 0, "{:?}", said());
    press(&question, "OK");
    assert_eq!(app.act_ended(), "ended");
    on(&plan, |_, _| ());
    assert_eq!(said_times(&alert), 1, "{:?}", said());
    assert_eq!(on(&plan, |d, _| (d.page_alert.is_some(), d.page_not_kept_said)), (false, true));
    close_what_is_left();
    app.quit_done();
}

/// Quit asked again as a run ends, its last row saved and its question
/// gone before the app hears either, changes nothing: the run's notice
/// is sent once and StyledEdit quits, as the run said. Before, the second
/// Quit found the question's window gone, ended the act and counted
/// again, and the run's notice was lost.
#[test]
fn a_quit_asked_again_as_a_run_ends_keeps_what_the_run_did() {
    if !own_program("a_quit_asked_again_as_a_run_ends_keeps_what_the_run_did") {
        return;
    }
    let app = App::start();
    new_document("Ideas");
    let plans = new_document("Plans");
    let (synced, at_sync) = mpsc::channel();
    let (go, held) = mpsc::channel();
    on(&plans, move |d, _| d.calls = Some(Box::new(HeldAtSync { synced: std::sync::Mutex::new(Some(synced)), go: std::sync::Mutex::new(Some(held)) })));
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    at_sync.recv_timeout(HANG_GUARD).expect("the last row’s file wasn’t put under its name");
    // The app held, Quit asked again behind the hold, and the run let
    // finish: its question closes before the app hears of it.
    let (free, hold) = mpsc::channel::<()>();
    let (holding, app_held) = mpsc::channel();
    to_hub(ToHub::Test(Box::new(move |_| {
        let _ = holding.send(());
        let _ = hold.recv_timeout(HANG_GUARD);
    })));
    app_held.recv_timeout(HANG_GUARD).expect("the app wasn’t held");
    to_hub(ToHub::Quit);
    let _ = go.send(());
    ended(&question, "the question gone once the run was done");
    let heard = tests_seam::listen(&tests_seam::HEARD);
    let _ = free.send(());
    assert_eq!(heard.recv_timeout(HANG_GUARD).unwrap(), "ended closed", "the run was dropped");
    let (note, _) = app.notice();
    assert!(note.body.contains("Untitled.md"), "{note:?}");
    app.quit_done();
    assert!(app.notes.try_recv().is_err(), "a second notice");
}

/// A window that can't be opened holds up no Quit: a new document's,
/// opening as Quit is asked, is left out of the question; the question's
/// ends its act; a document's Save panel answers as Cancel, the document
/// left as it was. Each next Quit asks again. Before, Quit waited for
/// good for the new document's count, and for the panel's answer.
#[test]
fn a_window_that_cant_be_opened_holds_up_no_quit() {
    if !own_program("a_window_that_cant_be_opened_holds_up_no_quit") {
        return;
    }
    let app = App::start();
    let ideas = new_document("Ideas");
    let plans = new_document("Plans");
    olo_kit::refuse_headless_window(olo_kit::save_folder::untitled(3));
    hub(|hub| {
        hub.new_doc();
        hub.quit();
    });
    let question = app.question();
    assert!(shows(&question, "Save changes to 2 documents before quitting?"), "{:?}", shown(&question));
    press(&question, "Cancel");
    assert_eq!(app.act_ended(), "ended");
    assert_eq!(documents().len(), 2);

    olo_kit::refuse_headless_window("StyledEdit");
    to_hub(ToHub::Quit);
    app.questions.recv_timeout(HANG_GUARD).expect("no question was asked for");
    assert_eq!(app.act_ended(), "ended");

    plans.close();
    ended(&plans, "closed");
    let quitting = olo_kit::tr!("Save changes to “{}” before quitting?", "Untitled");
    to_hub(ToHub::Quit);
    app.asked_about("Untitled", &quitting);
    olo_kit::refuse_headless_window("Save As");
    press_in_own_question("Save");
    assert_eq!(app.act_ended(), "ended");
    assert!(on(&ideas, |d, _| d.doc.edited() && d.saving.is_none()), "the document was marked saved, or its save still waits for the panel");
    to_hub(ToHub::Quit);
    app.asked_about("Untitled", &quitting);
    press_in_own_question("Cancel");
    assert_eq!(app.act_ended(), "ended");
    close_what_is_left();
    app.quit_done();
}

/// A new document restored keeps the words of its name as they were
/// kept, where each makes one file name: German ones stay German. Words
/// that don't (a `/`, `..`) are the language's now, and its unsaved text
/// comes back all the same. Save All names both in the folder for new
/// documents. Before, kept words were taken as they were, and “../Notes”
/// named a file outside that folder.
#[test]
fn a_restored_new_document_is_named_in_its_folder() {
    if !own_program("a_restored_new_document_is_named_in_its_folder") {
        return;
    }
    let app = App::start();
    let windows = [new_document("Ideas"), new_document("Plans")];
    let mut states = Vec::new();
    for (window, words) in windows.iter().zip([["Unbenannt", "Unbenannt {}"], ["../Notes", "../Notes {}"]]) {
        let mut state: serde_json::Value = serde_json::from_str(&on(window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        state["untitled_words"] = serde_json::json!({ "one": words[0], "numbered": words[1] });
        states.push(state);
    }
    // (Restored before the windows they were taken from close: the last
    // window closing would end StyledEdit.)
    hub(move |hub| hub.restore(serde_json::from_value(serde_json::Value::Array(states)).unwrap()));
    for window in windows {
        window.close();
        ended(&window, "closed for the reload");
    }
    let back: Vec<(String, String)> = documents().into_iter().map(|(_, w)| on(&w, |d, _| (d.title(), d.doc.text().to_owned()))).collect();
    assert_eq!(back, [("Unbenannt".to_owned(), "Ideas".to_owned()), ("Untitled 2".to_owned(), "Plans".to_owned())]);
    to_hub(ToHub::Quit);
    let question = app.question();
    assert!(shows(&question, "→ Unbenannt.md") && shows(&question, "→ Untitled 2.md") && !shows(&question, "Notes"), "{:?}", shown(&question));
    press(&question, "Save All");
    app.notice();
    app.quit_done();
    assert_eq!(names_in(&app.dir), ["Unbenannt.md", "Untitled 2.md"]);
}

/// Log Out with one document changed: Don't Save, and StyledEdit agrees.
/// A document opened after that withdraws the agreement, and the session
/// asks again. Before, StyledEdit's act knew only the windows it had
/// when the session asked, and a new document's text went with the
/// session unasked about.
#[test]
fn a_document_opened_after_agreeing_to_log_out_withdraws_the_agreement() {
    if !own_program("a_document_opened_after_agreeing_to_log_out_withdraws_the_agreement") {
        return;
    }
    let app = App::start();
    let _draft = new_document("A draft");
    to_hub(ToHub::Session(olo_kit::SessionEndEvent::Ending { serial: 2, why: olo_kit::SessionEnd::LogOut }));
    let asked = app.own.recv_timeout(HANG_GUARD).expect("the changed document wasn't asked about");
    assert!(says(&olo_kit::tr!("Save changes to “{}” before logging out?", asked)), "{:?}", said());
    press_in_own_question("Don’t Save");
    assert_eq!(app.act_ended(), "agreed");
    let _more = new_document("More");
    assert_eq!(app.act_ended(), "withdrew", "a document opened after agreeing left the agreement standing");
}

/// Log Out with nothing changed: StyledEdit agrees. A PDF export started
/// after that withdraws the agreement as it starts, the document still
/// unchanged. Before, only a change to the text did, and the session
/// could end part way through the export.
#[test]
fn a_pdf_export_started_after_agreeing_to_log_out_withdraws_the_agreement() {
    if !own_program("a_pdf_export_started_after_agreeing_to_log_out_withdraws_the_agreement") {
        return;
    }
    let app = App::start();
    let window = new_document("");
    to_hub(ToHub::Session(olo_kit::SessionEndEvent::Ending { serial: 2, why: olo_kit::SessionEnd::LogOut }));
    assert_eq!(app.act_ended(), "agreed");
    // (Its worker held before it writes: the export is under way.)
    let (release, held) = mpsc::channel();
    let to = app.dir.join("Plain.pdf");
    on(&window, move |d, cx| {
        d.held = Some(held);
        let hold = d.shared.reserve_export();
        d.export(to, Format::Pdf(None), None, hold, cx);
    });
    assert_eq!(app.act_ended(), "withdrew", "an export started after agreeing left the agreement standing");
    drop(release);
}

/// Log Out while a Quit's Save All is writing its second row, after the
/// first saved a new document as a new file: the Quit's run stops, the
/// new file is still said in a notice whose receipt holds it, and Log
/// Out asks about the document the stop left unsaved. Before, the act
/// given up for Log Out took the files it had written with it, and the
/// run's last word, for an act no longer current, was dropped: the file
/// was never said and had no Show in Tracker.
#[test]
fn a_new_document_saved_before_log_out_takes_over_from_a_quit_is_still_noticed() {
    if !own_program("a_new_document_saved_before_log_out_takes_over_from_a_quit_is_still_noticed") {
        return;
    }
    let app = App::start();
    let _ideas = new_document("Ideas");
    let (_, report) = app.saved_rich("Report.rtf", "Report");
    on(&report, |d, _| typed(d, " for May"));
    let release = hold_next(&report);
    to_hub(ToHub::Quit);
    let question = app.question();
    press(&question, "Save All");
    // (The new document written, and the report's write held: its row is
    // still being saved as Log Out asks.)
    olo_kit::lint::until_drawn(&report, "the second row's write under way", |d, _| d.held.is_none());
    to_hub(ToHub::Session(olo_kit::SessionEndEvent::Ending { serial: 2, why: olo_kit::SessionEnd::LogOut }));
    assert_eq!(app.act_ended(), "ended", "the Quit didn't give way to Log Out");
    // (The question has taken the Stop it was sent before the write goes
    // on, so the report's row is left as Stop leaves it.)
    olo_kit::lint::settle(&question);
    release.send(()).unwrap();
    let (_, receipt) = app.notice();
    let receipt = receipt.expect("the notice has no receipt to show");
    assert_eq!(tests_seam::receipt(&receipt), [(app.dir.clone(), vec![app.dir.join("Untitled.md")])]);
    let asked = app.own.recv_timeout(HANG_GUARD).expect("Log Out didn't ask about the report the stop left unsaved");
    assert!(says(&olo_kit::tr!("Save changes to “{}” before logging out?", asked)), "{:?}", said());
    press_in_own_question("Don’t Save");
    assert_eq!(app.act_ended(), "agreed");
}
