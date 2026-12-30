//! Quit and Close All with several windows edited: one question, each
//! row saved where it says, and nothing written over a file Viewer
//! didn't write. Each test runs Viewer as a program of its own, with a
//! state folder of its own (where the receipts of new files are kept),
//! and presses the question's buttons by name, where an agent finds
//! them.

use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

use olo_kit::{WindowHandle, widgets::SaveAllQuestion};

use super::*;
use crate::{
    key_tests::{answer_alert, edit_video, hold_picture_replies, loaded, picture_fixture, picture_save_reply, shown_document, video_fixture},
    save_all::tests_seam,
};

/// Ends a test that would wait for ever.
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

/// Runs `test` as a program of its own with a state folder of its own.
/// True in that program, where the test goes on.
fn own_program(test: &str) -> bool {
    olo_kit::lint::own_program_in_own_state(&format!("save_all_tests::{test}"), |child| {
        child.env("OLO_LANGUAGE", "en");
    })
}

/// Starts Viewer as `main` does, with no file: it ends with its last
/// window. The receiver hears when it has ended.
fn viewer() -> mpsc::Receiver<()> {
    olo_kit::lint::program_that_ends(|app| {
        let (save_video, _) = mpsc::channel();
        let shared = Arc::new(Shared { look: false, follow: false, view_only: false, copies: Arc::default(), signatures: Mutex::default(), video: Arc::default(), save_video, busy: Mutex::default() });
        let mut hub = Hub { docs: Vec::new(), shared, over: None, watch: None, next: 0, save_all: Default::default() };
        hub.serve(app);
        olo_kit::message_handler(app, move |message, _| hub.message(message));
    })
}

/// Runs `f` with the hub after everything sent to it so far.
fn hub<R: Send + 'static>(f: impl FnOnce(&mut Hub) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    to_hub(ToHub::Test(Box::new(move |hub| {
        let _ = tx.send(f(hub));
    })));
    rx.recv_timeout(HANG_GUARD).expect("Viewer ended with something still to do, or hit the hang guard")
}

/// Opens `path` as the app does, and returns its window once it shows
/// the file.
fn opened(path: &Path) -> WindowHandle<Doc> {
    to_hub(ToHub::Open(path.to_owned()));
    showing(path)
}

#[test]
fn screenshot_edit_checks_the_movie_it_opens_after_the_lookup() {
    if !own_program("screenshot_edit_checks_the_movie_it_opens_after_the_lookup") {
        return;
    }
    let ended = viewer();
    let scratch = crate::test_dir::new("viewer-receipt-");
    let dir = scratch.path().canonicalize().unwrap();
    let launch = |path: &Path| {
        let id = olo_protocol::notifications::FileId::of(path).unwrap();
        let args = vec!["--edit".to_owned(), format!("--saved-recording={id}"), path.to_str().unwrap().to_owned()];
        hub(move |h| {
            h.handle_args(&args, None);
            h.docs.last().unwrap().window.clone()
        })
    };
    let first = dir.join("First.mp4");
    video_fixture(&first);
    let original = launch(&first);
    olo_kit::lint::until_drawn(&original, "the saved recording in its editor", |d, _| d.video_edit.is_some());

    let movie = dir.join("Second.mp4");
    std::fs::copy(&first, &movie).unwrap();
    let replacement = dir.join("Replacement.mp4");
    std::fs::copy(&first, &replacement).unwrap();
    let (asked, answer) = crate::key_tests::stall(&movie);
    let second = launch(&movie);
    asked();
    std::fs::rename(&replacement, &movie).unwrap();
    answer.send(()).expect("the lookup stopped waiting before the replacement");
    // Read the result in the same frame. The folder watch can start
    // another load as soon as this one finishes.
    let (send, received) = mpsc::channel();
    olo_kit::lint::until_drawn(&second, "the answer to Edit", move |d, cx| {
        let refused = match &d.content {
            Content::Failed(_) => true,
            Content::Other(p) if p.read(cx).failed() => true,
            Content::Other(p) if p.read(cx).is_video() => false,
            _ => return false,
        };
        send.send(refused).unwrap();
        true
    });
    assert!(received.recv_timeout(HANG_GUARD).unwrap(), "the replacement recording reached Viewer");
    // If Viewer already has the replacement open, Edit goes straight
    // to its editor without asking the preview to load it again.
    let existing = dir.join("Existing.mp4");
    std::fs::copy(&first, &existing).unwrap();
    let earlier = olo_protocol::notifications::FileId::of(&existing).unwrap();
    std::fs::copy(&first, &replacement).unwrap();
    std::fs::rename(&replacement, &existing).unwrap();
    let current = opened(&existing);
    hub(move |h| h.handle_args(&["--edit".to_owned(), format!("--saved-recording={earlier}"), existing.to_str().unwrap().to_owned()], None));
    olo_kit::lint::until_drawn(&current, "the editor to check the open movie", |d, _| !d.opening_video);
    assert_eq!(answer_alert("“Existing.mp4” changed outside this window.", "OK"), 1);
    current.close();
    original.close();
    second.close();
    ended.recv_timeout(HANG_GUARD).unwrap();
}

#[test]
fn screenshot_play_checks_the_file_across_a_replacement_and_reload() {
    if !own_program("screenshot_play_checks_the_file_across_a_replacement_and_reload") {
        return;
    }
    use olo_protocol::notifications::FileId;
    let ended = viewer();
    let scratch = crate::test_dir::new("play-receipt-");
    let dir = scratch.path().canonicalize().unwrap();
    let play = |path: &Path, id: FileId| {
        let path = path.to_owned();
        hub(move |h| {
            h.handle_args(&["--play".to_owned(), format!("--saved-recording={id}"), path.to_str().unwrap().to_owned()], None);
            h.docs.iter().find(|d| d.path == path).map(|d| d.window.clone())
        })
        .expect("Viewer ignored the selected recording")
    };
    let wait = |window: &WindowHandle<Doc>, expected: &str| {
        let (send, received) = mpsc::channel();
        olo_kit::lint::until_drawn(window, "the checked preview", move |d, cx| {
            let kind = match &d.content {
                Content::Failed(_) => "refused",
                Content::Other(p) if p.read(cx).failed() => "refused",
                Content::Other(p) if p.read(cx).is_image() => "picture",
                Content::Other(p) if p.read(cx).is_video() => "video",
                _ => return false,
            };
            send.send((kind, d.video_edit.is_some() || d.opening_video)).unwrap();
            true
        });
        assert_eq!(received.recv_timeout(HANG_GUARD).unwrap(), (expected, false));
    };

    // A recording can have a different extension after a rename.
    let movie = dir.join("Movie.gif");
    video_fixture(&movie);
    let first = play(&movie, FileId::of(&movie).unwrap());
    wait(&first, "video");
    let path = dir.join("Screen Recording.gif");
    picture_fixture(&path);
    let receipt = FileId::of(&path).unwrap();
    let picture = play(&path, receipt);
    wait(&picture, "picture");

    // Restore the state Viewer actually saved, as the next version does.
    let state = olo_kit::lint::drawn(&picture, |cx| cx.update_main_view(|d: &mut Doc, cx| d.save_state(cx).unwrap()).unwrap());
    let saved: SavedDoc = serde_json::from_str(&state).unwrap();
    picture.close();
    let until = std::time::Instant::now() + HANG_GUARD;
    while picture.is_open() {
        assert!(std::time::Instant::now() < until, "the picture did not close before reload");
        std::thread::yield_now();
    }
    let next = dir.join("Another.gif");
    picture_fixture(&next);
    std::fs::rename(&next, &path).unwrap();
    let restored = hub(move |h| {
        h.open_file_as(saved.file, None, Some(saved.speed), saved.shown);
        h.docs.last().unwrap().window.clone()
    });
    wait(&restored, "refused");

    // An earlier Play request arriving in an already open Viewer must
    // also reject the replacement, even if it has the same dimensions.
    let old = dir.join("Reused.mp4");
    std::fs::copy(&movie, &old).unwrap();
    let former = FileId::of(&old).unwrap();
    std::fs::copy(&movie, &next).unwrap();
    std::fs::rename(&next, &old).unwrap();
    let current = opened(&old);
    wait(&current, "video");
    play(&old, former);
    assert_eq!(answer_alert("“Reused.mp4” changed outside this window.", "OK"), 1);
    current.close();
    restored.close();
    first.close();
    ended.recv_timeout(HANG_GUARD).unwrap();
}

#[test]
fn a_slow_watch_does_not_prevent_quitting_viewer() {
    if !own_program("a_slow_watch_does_not_prevent_quitting_viewer") {
        return;
    }
    let ended = viewer();
    let dir = crate::test_dir::new("viewer-watch-");
    let picture = dir.path().join("Photo.png");
    picture_fixture(&picture);
    let (asked, answer) = key_tests::stall(dir.path());
    to_hub(ToHub::Open(picture));
    asked();
    to_hub(ToHub::Quit);
    let quit = ended.recv_timeout(std::time::Duration::from_secs(5));
    drop(answer);
    assert_eq!(quit, Ok(()), "Viewer waited for the disk before handling Quit");
}

/// The window that shows `path`, once it shows it.
fn showing(path: &Path) -> WindowHandle<Doc> {
    let wanted = path.to_owned();
    let window = hub(move |h| h.docs.iter().find(|d| d.path == wanted).map(|d| d.window.clone())).expect("Viewer opened no window for the file");
    loaded(&window, &file_name(path));
    window
}

/// Opens a picture and turns it right: its edit unsaved, once its
/// editor has read the file.
fn edited(path: &Path) -> WindowHandle<Doc> {
    turned(opened(path))
}

/// `window`'s picture turned right, once its editor has read the file.
fn turned(window: WindowHandle<Doc>) -> WindowHandle<Doc> {
    window.update(|d, cx| d.run("rotate-right", cx));
    olo_kit::lint::until_drawn(&window, "the picture read for editing", |d, _| d.read_as.is_some());
    window
}

/// Answers the alert that says `message` with its `button`, once it is
/// up.
fn answer(message: &'static str, button: &'static str) {
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while answer_alert(message, button) == 0 {
        assert!(std::time::Instant::now() < deadline, "no alert said {message:?} with {button:?}");
    }
}

/// Whether an open window says `message`.
pub(super) fn alert_up(message: &'static str) -> bool {
    olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
        cx.flush_then(move |cx| {
            let said = olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains(message)));
            let _ = reply.send(said);
        });
    })
    .into_iter()
    .any(|said| said)
}

/// How many times `window` was asked to come forward.
fn activations<V: olo_kit::View>(window: &WindowHandle<V>) -> u64 {
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        let _ = tx.send(cx.headless_activations());
    });
    rx.recv_timeout(HANG_GUARD).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display answers")
}

/// A window's looper after what it was sent before.
fn after<V: olo_kit::View>(window: &WindowHandle<V>) {
    let (tx, rx) = mpsc::channel();
    window.update(move |_, _| {
        let _ = tx.send(());
    });
    rx.recv_timeout(HANG_GUARD).expect("the window stopped answering");
}

/// A video opened and its editor up, a stretch cut out.
fn cut_video(path: &Path) -> WindowHandle<Doc> {
    let video = opened(path);
    olo_kit::lint::until_drawn(&video, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
    edit_video(&video);
    video.update(|d, cx| {
        d.video_edit.as_mut().expect("video editor").selection = Some((0.3, 0.9));
        d.run("edit-cut", cx);
    });
    video
}

/// A picture in a format Viewer reads and can't write: an ICO holding
/// a 30 × 10 PNG.
fn ico_fixture(path: &Path) {
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(30, 10, image::Rgba([40, 90, 160, 255])).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    let mut ico = vec![0, 0, 1, 0, 1, 0, 30, 10, 0, 0, 1, 0, 32, 0];
    ico.extend((png.len() as u32).to_le_bytes());
    ico.extend(22u32.to_le_bytes());
    ico.extend(png);
    std::fs::write(path, ico).unwrap();
}

/// Every name and value a window shows, as agents read it.
fn shown<V: olo_kit::View>(question: &WindowHandle<V>) -> Vec<String> {
    olo_kit::lint::settle(question);
    olo_kit::lint::nodes(question).into_iter().flat_map(|n| [n.name.map(|s| s.to_string()), n.value.map(|s| s.to_string())]).flatten().collect()
}

fn shows<V: olo_kit::View>(question: &WindowHandle<V>, text: &str) -> bool {
    shown(question).iter().any(|line| line.contains(text))
}

/// Waits till the question shows `text` (its report, once the saves
/// have ended).
fn until_shown(question: &WindowHandle<SaveAllQuestion>, text: &str) {
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while !shows(question, text) {
        assert!(std::time::Instant::now() < deadline, "hit the hang guard waiting for {text:?} in {:?}", shown(question));
    }
}

/// Keeps a looper busy until the sender goes: `on` hands it the work.
fn keep_busy(on: impl FnOnce(Box<dyn FnOnce() + Send>)) -> mpsc::Sender<()> {
    let ((there, heard), (go, held)) = (mpsc::channel(), mpsc::channel());
    on(Box::new(move || {
        let _ = there.send(());
        let _ = held.recv_timeout(HANG_GUARD);
    }));
    heard.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the looper to be busy");
    go
}

/// Presses a window's button named `name` as a person would, where
/// agents find it: the pointer there, the button down and up.
fn press<V: olo_kit::View>(question: &WindowHandle<V>, name: &str) {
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
    olo_kit::lint::nodes(question);
}

/// Types `keystroke` in the question as a person would, and waits till
/// its window and the hub have both taken it.
fn type_in(question: &WindowHandle<SaveAllQuestion>, keystroke: &'static str) {
    let (tx, rx) = mpsc::channel();
    question.with(move |cx| {
        let _ = tx.send(cx.headless_key(keystroke));
    });
    rx.recv_timeout(HANG_GUARD).expect("the question answers").recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the display to take the key");
    olo_kit::lint::settle(question);
    hub(|_| ());
}

/// The names in `dir`, sorted, hidden ones too.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// The files a notice's receipt still shows.
fn still_there(receipt: Option<String>) -> Vec<PathBuf> {
    olo_kit::save_all::receipt::still_there("viewer", &receipt.expect("the notice has no receipt"))
}

/// Quit with a PNG and an ICO edited asks once: the PNG in its own
/// file, the ICO (which Viewer can't write, named from the folder Viewer
/// started in) as the next free “Badge copy N.png” beside it, the
/// sentence naming the format. A name another program took after the
/// question showed it is left alone, and the copy takes the number after
/// it. Files at the names saves once drafted under are another program's
/// and stay. The ICO stays byte for byte as it was, Viewer quits, and its
/// notice's receipt shows the one new file, kept beside as many
/// receipts as Viewer keeps, all written later by the clock's reckoning.
/// Before, Quit closed every window and lost their edits, a name taken
/// late made “Badge copy 2 2.png”, a draft wrote into those files, the
/// receipt of a picture named from the folder Viewer started in showed
/// nothing, and the receipt just written went as the oldest. ⌘Q pressed
/// again in the question leaves it up: before, Viewer quit at once and
/// lost every edit.
#[test]
fn quit_saves_each_picture_where_the_question_says() {
    if !own_program("quit_saves_each_picture_where_the_question_says") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (png, ico) = (dir.join("Harbour.png"), dir.join("Badge.ico"));
    picture_fixture(&png);
    ico_fixture(&ico);
    let theirs: &[u8] = b"another program's";
    let drafts = [".Harbour.png.saving", ".Badge copy 2.png.saving"];
    for name in ["Badge copy.png"].iter().chain(&drafts) {
        std::fs::write(dir.join(name), theirs).unwrap();
    }
    let ico_was = std::fs::read(&ico).unwrap();
    let receipts = olo_kit::lint::own_state_dir().join("viewer").join("saved");
    std::fs::create_dir_all(&receipts).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(86_400);
    for n in 0..200 {
        let receipt = std::fs::File::create(receipts.join(format!("{n:064x}"))).unwrap();
        receipt.set_modified(later).unwrap();
    }
    // (As a person starts it from a shell in that folder.)
    std::env::set_current_dir(&dir).unwrap();
    let _png = edited(&png);
    to_hub(ToHub::Test(Box::new(|hub| hub.open_from_command_line(&["Badge.ico".into()]))));
    let _ico = turned(showing(&ico));
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&question, "Save changes to 2 files before quitting?"), "{:?}", shown(&question));
    assert!(shows(&question, "Badge copy 2.png"), "the ICO's row doesn't say where its copy goes: {:?}", shown(&question));
    assert!(shows(&question, "Viewer can’t write ICO, so that picture is saved beside the original as the PNG shown."), "{:?}", shown(&question));
    type_in(&question, "ctrl-q");
    assert!(ended.try_recv().is_err() && shows(&question, "Save All"), "⌘Q in the question quit Viewer without its edits");
    std::fs::write(dir.join("Badge copy 2.png"), theirs).unwrap();
    press(&question, "Save All");
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit");
    assert_eq!(image::image_dimensions(&png).unwrap(), (10, 30), "the PNG wasn't saved in place");
    assert_eq!(std::fs::read(&ico).unwrap(), ico_was, "the ICO was written over");
    for name in ["Badge copy.png", "Badge copy 2.png"].iter().chain(&drafts) {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), theirs, "a save wrote into {name}, another program's");
    }
    assert_eq!(image::image_dimensions(dir.join("Badge copy 3.png")).unwrap(), (10, 30), "the copy isn't the edited picture");
    assert_eq!(names_in(&dir), [".Badge copy 2.png.saving", ".Harbour.png.saving", "Badge copy 2.png", "Badge copy 3.png", "Badge copy.png", "Badge.ico", "Harbour.png"], "a draft was left behind");
    let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("Viewer said nothing of its new file");
    assert_eq!(still_there(receipt), [dir.join("Badge copy 3.png")]);
}

/// A picture another program replaced after Viewer read it fails its
/// row and keeps the other program's file; the other picture is saved,
/// and Viewer stays with the report. Before, Save wrote over whatever
/// was at the path.
#[test]
fn a_picture_another_program_replaced_is_not_saved_over() {
    if !own_program("a_picture_another_program_replaced_is_not_saved_over") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (replaced, kept) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&replaced);
    picture_fixture(&kept);
    let windows = [edited(&replaced), edited(&kept)];
    let theirs = dir.join("theirs.png");
    image::RgbaImage::from_pixel(7, 7, image::Rgba([0, 0, 0, 255])).save(&theirs).unwrap();
    std::fs::rename(&theirs, &replaced).unwrap();
    let theirs = std::fs::read(&replaced).unwrap();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    until_shown(&question, "“Harbour.png” changed outside this window.");
    assert_eq!(std::fs::read(&replaced).unwrap(), theirs, "the other program's picture was written over");
    assert_eq!(image::image_dimensions(&kept).unwrap(), (10, 30), "the other picture wasn't saved");
    press(&question, "OK");
    assert_eq!(shown_document(&windows[0]), ("Harbour.png".into(), true), "the failed window lost its edit");
    assert_eq!(shown_document(&windows[1]), ("Lighthouse.png".into(), false));
    for window in &windows {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

#[test]
fn save_all_does_not_offer_a_copy_in_an_unavailable_folder() {
    if !own_program("save_all_does_not_offer_a_copy_in_an_unavailable_folder") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let dir = crate::test_dir::new("viewer-copy-folder-");
    let folder = dir.path().join("Badges");
    std::fs::create_dir(&folder).unwrap();
    let ico = folder.join("Badge.ico");
    let png = dir.path().join("Harbour.png");
    ico_fixture(&ico);
    picture_fixture(&png);
    let windows = [edited(&ico), edited(&png)];
    let away = dir.path().join("Moved");
    std::fs::rename(&folder, &away).unwrap();
    std::fs::write(&folder, "not a folder").unwrap();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(!shows(&question, "Badge copy.png"), "{:?}", shown(&question));
    std::fs::remove_file(&folder).unwrap();
    std::fs::rename(&away, &folder).unwrap();
    press(&question, "Save All");
    until_shown(&question, "OK");
    assert_eq!(names_in(&folder), ["Badge.ico"]);
    assert_eq!(image::image_dimensions(&png).unwrap(), (10, 30));
    assert_eq!(shown_document(&windows[0]), ("Badge.ico".into(), true));
    press(&question, "OK");
    for window in windows {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Close All asks once ("before closing?"). When an agent edits one of
/// the windows while the question is up, Don't Save closes neither: the
/// question comes again, and its Cancel keeps both windows with their
/// edits. Before, Don't Save closed every window it had counted and lost
/// the later edit.
#[test]
fn dont_save_asks_again_when_a_window_changed_while_the_question_was_up() {
    if !own_program("dont_save_asks_again_when_a_window_changed_while_the_question_was_up") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (first, second) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&first);
    picture_fixture(&second);
    let windows = [edited(&first), edited(&second)];
    to_hub(ToHub::Act(save_all::ActWord::CloseAll(windows.iter().map(|w| w.id()).collect())));
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&question, "Save changes to 2 files before closing?"), "{:?}", shown(&question));
    windows[1].update(|d, cx| d.run("rotate-right", cx));
    press(&question, "Don’t Save");
    let again = questions.recv_timeout(HANG_GUARD).expect("Don’t Save closed a window edited after the question");
    assert!(shows(&again, "Save changes to 2 files before closing?"), "{:?}", shown(&again));
    press(&again, "Cancel");
    assert_eq!(shown_document(&windows[0]), ("Harbour.png".into(), true), "Cancel lost the edit");
    assert_eq!(shown_document(&windows[1]), ("Lighthouse.png".into(), true), "Cancel lost the edits");
    for path in [&first, &second] {
        assert_eq!(image::image_dimensions(path).unwrap(), (30, 10), "Don’t Save or Cancel saved");
    }
    for window in &windows {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Log Out never ends Viewer while a picture is being saved. A Save
/// pressed after a window was counted, while the act waits for another
/// window's write, leaves that window not yet where the act can agree
/// from: the act counts it again once its write has ended. And a Save
/// pressed after Viewer agreed withdraws the agreement as the write
/// starts. Before, both left the agreement standing with the write under
/// way: its edits are the ones counted until the write ends.
#[test]
fn a_save_started_during_or_after_log_out_holds_or_withdraws_the_agreement() {
    if !own_program("a_save_started_during_or_after_log_out_holds_or_withdraws_the_agreement") {
        return;
    }
    use olo_kit::SessionEndAnswer::{Agreed, Asking, Withdrew};
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let answers = tests_seam::hear(&tests_seam::ANSWERED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (first, second) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&first);
    picture_fixture(&second);
    let (a, b) = (opened(&first), opened(&second));
    let (a_events, a_deliver) = hold_picture_replies(&a);
    let (b_events, b_deliver) = hold_picture_replies(&b);
    // (Turned with their editors' replies held: nothing it says reaches
    // the window but what the test passes on.)
    let turn = |w: &WindowHandle<Doc>| w.update(|d, cx| d.run("rotate-right", cx));
    turn(&a);
    turn(&b);
    let log_out = || to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    // Everything sent so far gone through: windows, hub, windows, hub.
    let settled = |windows: &[&WindowHandle<Doc>]| {
        for _ in 0..2 {
            for w in windows {
                after(w);
            }
            hub(|_| ());
        }
    };
    let saved = |events: &mpsc::Receiver<EditEvent>, deliver: &dyn Fn(EditEvent)| {
        let event = picture_save_reply(events);
        assert!(matches!(event, EditEvent::Saved { .. }), "{event:?}");
        deliver(event);
    };

    log_out();
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&question, "Save changes to 2 files before logging out?"), "{:?}", shown(&question));
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Asking));
    // The second picture's Save under way as Don’t Save is pressed: its
    // count waits for its write, while the first is counted at once.
    b.update(|d, cx| d.run("save", cx));
    press(&question, "Don’t Save");
    settled(&[&a, &b]);
    a.update(|d, cx| d.run("save", cx));
    saved(&b_events, &b_deliver);
    settled(&[&a, &b]);
    assert!(answers.try_recv().is_err(), "Viewer agreed to log out while a picture was being saved");
    saved(&a_events, &a_deliver);
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed), "Viewer never agreed once its saves had ended");

    // Edited again: the agreement withdrawn, and asked again.
    turn(&a);
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Withdrew));
    log_out();
    answer("Save changes to “Harbour.png” before logging out?", "Don’t Save");
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Asking));
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed));
    // Saved after agreeing: withdrawn as the write starts.
    a.update(|d, cx| d.run("save", cx));
    settled(&[&a]);
    assert_eq!(answers.try_recv(), Ok(Withdrew), "a Save started after Viewer agreed left the agreement standing");
    saved(&a_events, &a_deliver);
    for window in [&a, &b] {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Log Out while a Quit's Save All is writing a picture's row: the
/// window counts for Log Out once the write has ended, and Log Out goes
/// on to ask about the picture not yet saved. Before, the row's end took
/// the count the window owed with it, and Log Out waited for good.
#[test]
fn a_log_out_during_a_quits_save_all_counts_once_the_row_is_written() {
    if !own_program("a_log_out_during_a_quits_save_all_counts_once_the_row_is_written") {
        return;
    }
    use olo_kit::SessionEndAnswer::{Agreed, Asking};
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let answers = tests_seam::hear(&tests_seam::ANSWERED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (first, second) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&first);
    picture_fixture(&second);
    let (a, b) = (opened(&first), opened(&second));
    let (a_events, a_deliver) = hold_picture_replies(&a);
    for w in [&a, &b] {
        w.update(|d, cx| d.run("rotate-right", cx));
    }
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&question, "Save changes to 2 files before quitting?"), "{:?}", shown(&question));
    press(&question, "Save All");
    // (The first row written, its reply held: the row is still being
    // saved as Log Out asks.)
    let saved = picture_save_reply(&a_events);
    assert!(matches!(saved, EditEvent::Saved { .. }), "{saved:?}");
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    for _ in 0..2 {
        hub(|_| ());
        after(&a);
        after(&b);
    }
    a_deliver(saved);
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Asking), "Log Out was never answered once the row was written");
    answer("Save changes to “Lighthouse.png” before logging out?", "Don’t Save");
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed));
    for window in [&a, &b] {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Log Out while a Quit's Save All is writing a picture's row, and the
/// write fails: the Quit's question says why, and Log Out is answered
/// once the write has ended. Before, the row's report was dropped as Log
/// Out counted the window, so the failure (with the name of a kept copy,
/// where there is one) was never shown.
#[test]
fn a_row_that_fails_as_log_out_takes_over_from_a_quit_says_why() {
    if !own_program("a_row_that_fails_as_log_out_takes_over_from_a_quit_says_why") {
        return;
    }
    use olo_kit::SessionEndAnswer::{Agreed, Asking};
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let answers = tests_seam::hear(&tests_seam::ANSWERED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (first, second) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&first);
    picture_fixture(&second);
    let (a, b) = (opened(&first), opened(&second));
    let (a_events, a_deliver) = hold_picture_replies(&a);
    for w in [&a, &b] {
        w.update(|d, cx| d.run("rotate-right", cx));
    }
    to_hub(ToHub::Quit);
    let quit = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&quit, "Save changes to 2 files before quitting?"), "{:?}", shown(&quit));
    press(&quit, "Save All");
    // (The first row written, its reply held: it fails once Log Out has
    // counted the window.)
    let EditEvent::Saved { id, to, .. } = picture_save_reply(&a_events) else { panic!("the first row wasn't written") };
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    for _ in 0..2 {
        hub(|_| ());
        after(&a);
        after(&b);
    }
    a_deliver(EditEvent::SaveFailed { id, from: first.clone(), to, reason: "changed".into(), why: SaveWhy::Changed });
    until_shown(&quit, "“Harbour.png” changed outside this window.");
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Asking), "Log Out was never answered once the row had failed");
    let logging_out = questions.recv_timeout(HANG_GUARD).expect("Log Out asked no question");
    assert!(shows(&logging_out, "Save changes to 2 files before logging out?"), "{:?}", shown(&logging_out));
    press(&quit, "OK");
    press(&logging_out, "Don’t Save");
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed));
    for window in [&a, &b] {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Log Out while a Quit's Save All is writing its second row, after the
/// first saved an ICO's edits as a new PNG beside it: the Quit's run
/// ends, and the new file is still said in a notice whose receipt holds
/// it. Before, the run's last word came for an act no longer current and
/// was dropped with its new files, so the copy was never said and had no
/// Show in Tracker.
#[test]
fn a_copy_saved_before_log_out_takes_over_from_a_quit_is_still_noticed() {
    if !own_program("a_copy_saved_before_log_out_takes_over_from_a_quit_is_still_noticed") {
        return;
    }
    use olo_kit::SessionEndAnswer::Agreed;
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let answers = tests_seam::hear(&tests_seam::ANSWERED);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (ico, png) = (dir.join("Badge.ico"), dir.join("Harbour.png"));
    ico_fixture(&ico);
    picture_fixture(&png);
    let badge = edited(&ico);
    let harbour = opened(&png);
    let (events, deliver) = hold_picture_replies(&harbour);
    harbour.update(|d, cx| d.run("rotate-right", cx));
    to_hub(ToHub::Quit);
    let quit = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&quit, "Save changes to 2 files before quitting?"), "{:?}", shown(&quit));
    press(&quit, "Save All");
    // (The ICO's copy written, and the PNG's reply held: its row is still
    // being saved as Log Out asks.)
    let saved = picture_save_reply(&events);
    assert!(matches!(saved, EditEvent::Saved { .. }), "{saved:?}");
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    for _ in 0..2 {
        hub(|_| ());
        after(&badge);
        after(&harbour);
    }
    deliver(saved);
    let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("the copy saved before Log Out took over was never said");
    assert_eq!(still_there(receipt), [dir.join("Badge copy.png")]);
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed));
    for window in [&badge, &harbour] {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// As above, with the question's handle reaching Viewer's act only after
/// Log Out has ended the Quit: the question is stopped as it arrives, so
/// the run ends after the row it saves and the copy is still said. Before,
/// the late handle closed the question outright, and the run never said
/// how it ended, its new file with it.
#[test]
fn a_copy_saved_before_log_out_takes_over_from_a_quit_whose_question_was_late_is_still_noticed() {
    if !own_program("a_copy_saved_before_log_out_takes_over_from_a_quit_whose_question_was_late_is_still_noticed") {
        return;
    }
    use olo_kit::SessionEndAnswer::Agreed;
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let told = tests_seam::hear(&tests_seam::ASKED_TOLD);
    let answers = tests_seam::hear(&tests_seam::ANSWERED);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (ico, png) = (dir.join("Badge.ico"), dir.join("Harbour.png"));
    ico_fixture(&ico);
    picture_fixture(&png);
    let badge = edited(&ico);
    let harbour = opened(&png);
    let (events, deliver) = hold_picture_replies(&harbour);
    harbour.update(|d, cx| d.run("rotate-right", cx));
    let late = tests_seam::hold_asked();
    to_hub(ToHub::Quit);
    let quit = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&quit, "Save changes to 2 files before quitting?"), "{:?}", shown(&quit));
    press(&quit, "Save All");
    // (The ICO's copy written, and the PNG's reply held, all before the
    // act has the question's handle.)
    let saved = picture_save_reply(&events);
    assert!(matches!(saved, EditEvent::Saved { .. }), "{saved:?}");
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    for _ in 0..2 {
        hub(|_| ());
        after(&badge);
        after(&harbour);
    }
    // (The handle reaches the act, which has ended, and the question has
    // taken what the act did with it before the row's reply comes.)
    late.send(()).unwrap();
    told.recv_timeout(HANG_GUARD).expect("the question's handle wasn't sent on");
    hub(|_| ());
    olo_kit::lint::settle(&quit);
    deliver(saved);
    let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("the copy saved before Log Out took over was never said");
    assert_eq!(still_there(receipt), [dir.join("Badge copy.png")]);
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed));
    for window in [&badge, &harbour] {
        window.close();
    }
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Two runs that wrote new files at the same name, each file moved away
/// before the next was written there, the second run twice: each run's
/// notice shows the last file its own run wrote there, once though two
/// of its rows name it, and a question that closes without a notice
/// leaves nothing of its run kept. Kept by name alone, the first notice
/// showed the second run's file; kept with every write of a run, the
/// second notice showed its first file, which has gone; and a name its
/// rows gave twice was shown twice.
#[test]
fn each_runs_notice_shows_the_file_its_own_run_wrote() {
    if !own_program("each_runs_notice_shows_the_file_its_own_run_wrote") {
        return;
    }
    use olo_kit::widgets::{SaveAllAnswer::Stopped, SaveAllEvent};
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let turns = tests_seam::hear(&tests_seam::TURNS);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (a, b) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&a);
    picture_fixture(&b);
    let _windows = [edited(&a), edited(&b)];
    // (Two Quits, each cancelled and its question gone, so its last word
    // is in: the turns of two runs that are over. The question's words
    // reach the hub through the app's looper and then `to_hub`, so two
    // round trips after it closes see them heard.)
    let mut over = Vec::new();
    for _ in 0..2 {
        to_hub(ToHub::Quit);
        let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
        over.push(turns.recv_timeout(HANG_GUARD).expect("the question's turn wasn't told"));
        press(&question, "Cancel");
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while question.is_open() {
            assert!(std::time::Instant::now() < deadline, "the cancelled question stayed open");
            std::thread::yield_now();
        }
        hub(|_| ());
        hub(|_| ());
    }
    let (first, second) = (over[0], over[1]);
    // (The first run's file moved away, then the second run's first, and
    // the second run's last written at that name.)
    let copy = dir.join("Harbour copy.png");
    let identity = |p: &Path| olo_kit::files::Identity::of(&std::fs::symlink_metadata(p).unwrap());
    std::fs::write(&copy, b"the first run's").unwrap();
    let first_wrote = identity(&copy);
    std::fs::rename(&copy, dir.join("Moved.png")).unwrap();
    std::fs::write(&copy, b"the second run's first").unwrap();
    let second_moved = identity(&copy);
    std::fs::rename(&copy, dir.join("Moved 2.png")).unwrap();
    std::fs::write(&copy, b"the second run's last").unwrap();
    let second_wrote = identity(&copy);
    to_hub(ToHub::Act(save_all::ActWord::Wrote(first, copy.clone(), first_wrote)));
    to_hub(ToHub::Act(save_all::ActWord::Wrote(second, copy.clone(), second_moved)));
    to_hub(ToHub::Act(save_all::ActWord::Wrote(second, copy.clone(), second_wrote)));
    // (The first run's file is no longer there: its notice shows the
    // folder. The second's is, named by two of its rows.)
    for (turn, new_files, shows) in [(first, vec![copy.clone()], vec![dir.clone()]), (second, vec![copy.clone(), copy.clone()], vec![copy.clone()])] {
        to_hub(ToHub::Act(save_all::ActWord::Question(turn, SaveAllEvent::Done(Stopped { new_files }), None)));
        let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("the run's new file wasn't said");
        assert_eq!(still_there(receipt), shows, "a notice showed what another run wrote");
    }
    to_hub(ToHub::Act(save_all::ActWord::Wrote(first, copy.clone(), second_wrote)));
    to_hub(ToHub::Act(save_all::ActWord::Question(first, SaveAllEvent::Closed, None)));
    assert!(hub(|h| h.save_all.written.is_empty()), "a run whose question closed without a notice was kept");
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Don’t Save");
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit");
}

/// An export of a video with no edits, started after Viewer agreed to
/// log out, withdraws the agreement as it starts: the session would end
/// with the export half written. Before, the agreement stood, the
/// export not being counted as work under way.
#[test]
fn a_video_export_started_after_agreeing_to_log_out_withdraws_the_agreement() {
    if !own_program("a_video_export_started_after_agreeing_to_log_out_withdraws_the_agreement") {
        return;
    }
    use olo_kit::SessionEndAnswer::{Agreed, Withdrew};
    let answers = tests_seam::hear(&tests_seam::ANSWERED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let clip = dir.join("Clip.mp4");
    video_fixture(&clip);
    let video = opened(&clip);
    olo_kit::lint::until_drawn(&video, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
    edit_video(&video);
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed), "Viewer didn't agree with nothing to save");
    let go = export_held(&video);
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Withdrew), "an export started after Viewer agreed left the agreement standing");
    go.send(()).unwrap();
    olo_kit::lint::until_drawn(&video, "the export done", |d, _| d.video_edit.as_ref().is_some_and(|e| e.exporting.is_none()));
    video.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// A video with edits is a row: exported beside the name it was opened
/// by (“Trip.mp4”, a link to the video in another folder) as the next
/// free “Trip (edited N).mp4”, through a hidden draft of its own, and
/// past a name another program took after the question showed it. The
/// original is as it was, files at the names exports once drafted under
/// stay, and the notice's receipt shows the new file. Before, Quit closed
/// the video's editor and lost its edits, and a video opened by a link
/// failed its row as changed outside the window.
#[test]
fn quit_exports_an_edited_video_beside_it() {
    if !own_program("quit_exports_an_edited_video_beside_it") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (footage, trip, png) = (dir.join("Footage"), dir.join("Trip.mp4"), dir.join("Harbour.png"));
    std::fs::create_dir(&footage).unwrap();
    let clip = footage.join("Clip.mp4");
    video_fixture(&clip);
    std::os::unix::fs::symlink(&clip, &trip).unwrap();
    picture_fixture(&png);
    let theirs: &[u8] = b"another program's";
    let drafts = [".Trip (edited 2).mp4.saving", ".Trip (edited 2).mp4.saving.part"];
    for name in ["Trip (edited).mp4"].iter().chain(&drafts) {
        std::fs::write(dir.join(name), theirs).unwrap();
    }
    let clip_was = std::fs::read(&clip).unwrap();
    let _video = cut_video(&trip);
    let _picture = edited(&png);
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    assert!(shows(&question, "Trip (edited 2).mp4"), "the video's row doesn't say where it goes: {:?}", shown(&question));
    assert!(shows(&question, "The edited video is exported beside the original as the MP4 shown."), "{:?}", shown(&question));
    std::fs::write(dir.join("Trip (edited 2).mp4"), theirs).unwrap();
    press(&question, "Save All");
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit");
    assert_eq!(std::fs::read(&clip).unwrap(), clip_was, "the original video changed");
    for name in ["Trip (edited).mp4", "Trip (edited 2).mp4"].iter().chain(&drafts) {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), theirs, "the export wrote into {name}, another program's");
    }
    let exported = std::fs::read(dir.join("Trip (edited 3).mp4")).unwrap();
    assert_eq!(&exported[4..8], b"ftyp", "the export isn't an MP4");
    assert_eq!(
        names_in(&dir),
        [".Trip (edited 2).mp4.saving", ".Trip (edited 2).mp4.saving.part", "Footage", "Harbour.png", "Trip (edited 2).mp4", "Trip (edited 3).mp4", "Trip (edited).mp4", "Trip.mp4"],
        "a draft was left behind"
    );
    assert_eq!(names_in(&footage), ["Clip.mp4"]);
    let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("Viewer said nothing of its new file");
    assert_eq!(still_there(receipt), [dir.join("Trip (edited 3).mp4")]);
}

/// Stop while a video's row is being exported stops the export at once,
/// before its next frame, and leaves nothing of it: no edited copy and
/// no draft, the video's edits kept and Viewer open. Before, Stop
/// reached the export only at its next word of progress.
#[test]
fn stop_during_a_video_export_leaves_nothing_behind() {
    if !own_program("stop_during_a_video_export_leaves_nothing_behind") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (clip, png) = (dir.join("Clip.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let _picture = edited(&png);
    let (there, go) = video_edit::export_hold::next();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the video's export never started");
    until_shown(&question, "Stop");
    press(&question, "Stop");
    go.send(()).unwrap();
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while question.is_open() {
        assert!(std::time::Instant::now() < deadline, "the question stayed up after Stop");
    }
    assert_eq!(video_edit::export_hold::went_on(), 0, "the export went on after Stop");
    assert_eq!(names_in(&dir), ["Clip.mp4", "Harbour.png"], "Stop left something of the export behind");
    assert_eq!(image::image_dimensions(&png).unwrap(), (30, 10), "the row after the one stopped was saved");
    assert_eq!(shown_document(&video), ("Clip.mp4".into(), true), "Stop lost the video's edits");
    assert!(ended.try_recv().is_err(), "Viewer quit after Stop");
}

/// Done ▸ Stop Editing while a video's row is being exported ends that
/// row, and the run goes on to the next row and Viewer quits. Before, a
/// row whose editor had gone was never ended, and the question waited
/// for ever.
#[test]
fn stop_editing_during_a_rows_export_ends_its_row() {
    if !own_program("stop_editing_during_a_rows_export_ends_its_row") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (clip, png) = (dir.join("Clip.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let _picture = edited(&png);
    let (there, go) = video_edit::export_hold::next();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the video's export never started");
    video.update(|d, cx| d.run("edit-done", cx));
    stop_editing(&video);
    go.send(()).unwrap();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit: the row whose editor went was never ended");
    assert_eq!(image::image_dimensions(&png).unwrap(), (10, 30), "the picture after the video wasn't saved");
}

/// A video's row ends as its export did, whatever its window did
/// meanwhile. Each export publishes its MP4 and is held there. The first
/// window then moves on to a picture, and the windows close as the
/// second is published, that video's window last, each video's with
/// Stop Editing. The run's notice still shows both MP4s beside the
/// picture's PNG copy, and Viewer quits. Before, the window kept the
/// row's report: moving on left the row and closing dropped it, so the
/// notice showed the copy alone.
#[test]
fn a_video_published_as_its_window_goes_is_still_noticed() {
    if !own_program("a_video_published_as_its_window_goes_is_still_noticed") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (badge, harbour, trip, next) = (dir.join("Badge.ico"), dir.join("Harbour.mp4"), dir.join("Trip.mp4"), dir.join("Lighthouse.png"));
    ico_fixture(&badge);
    video_fixture(&harbour);
    video_fixture(&trip);
    picture_fixture(&next);
    // (The picture's row first: its copy is made before either export.)
    let picture = edited(&badge);
    let videos = [cut_video(&harbour), cut_video(&trip)];
    let (there, go) = video_edit::export_hold::at_published();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the first video was never published");
    let first = exporting(&videos);
    let (there, go_on) = video_edit::export_hold::at_published();
    first.update(move |d, cx| d.leave(After::Open(next), cx));
    stop_editing(&first);
    go.send(()).unwrap();
    there.recv_timeout(HANG_GUARD).expect("the second video was never published");
    let second = exporting(&videos);
    for window in [&picture, &first] {
        window.close();
    }
    second.update(|d, cx| d.leave(After::Close, cx));
    answer("Stop editing without exporting?", "Stop Editing");
    for window in [&picture, &first, &second] {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while window.is_open() {
            assert!(std::time::Instant::now() < deadline, "a window didn't close");
            std::thread::yield_now();
        }
    }
    go_on.send(()).unwrap();
    let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("Viewer said nothing of its new files");
    let mut shown = still_there(receipt);
    shown.sort();
    assert_eq!(shown, [dir.join("Badge copy.png"), dir.join("Harbour (edited).mp4"), dir.join("Trip (edited).mp4")], "the notice left out a video published as its window went");
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit");
}

/// Of `windows`, the one whose video is being exported.
fn exporting(windows: &[WindowHandle<Doc>]) -> WindowHandle<Doc> {
    for window in windows {
        let (tx, rx) = mpsc::channel();
        window.update(move |d, _| {
            let _ = tx.send(d.video_edit.as_ref().is_some_and(|e| e.exporting.is_some()));
        });
        if rx.recv_timeout(HANG_GUARD).unwrap_or(false) {
            return window.clone();
        }
    }
    panic!("no window was exporting its video");
}

/// A notice clicked as it shows, before Viewer has done anything more
/// with it, reveals what the run saved, and one closed then leaves
/// nothing of it kept. Before, the hub heard of the notice's receipt only
/// after the notice had gone out: the click found no receipt and revealed
/// nothing, and the receipt came after the notice had closed and was
/// kept for as long as Viewer ran.
#[test]
fn a_notice_clicked_as_it_shows_reveals_what_was_saved() {
    if !own_program("a_notice_clicked_as_it_shows_reveals_what_was_saved") {
        return;
    }
    use olo_kit::notify::NoteEvent;
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let shown = tests_seam::hear(&tests_seam::SHOWN);
    let revealed = tests_seam::hear(&tests_seam::REVEALED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (badge, harbour, staying) = (dir.join("Badge.ico"), dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    ico_fixture(&badge);
    picture_fixture(&harbour);
    picture_fixture(&staying);
    let windows = [edited(&badge), edited(&harbour)];
    let other = opened(&staying);
    let go = tests_seam::hold_shown();
    to_hub(ToHub::Act(save_all::ActWord::CloseAll(windows.iter().map(|w| w.id()).collect())));
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    let id = shown.recv_timeout(HANG_GUARD).expect("Viewer showed no notice");
    to_hub(ToHub::Act(save_all::ActWord::Note(NoteEvent::Action { id, key: "default".into(), token: None })));
    to_hub(ToHub::Act(save_all::ActWord::Note(NoteEvent::Closed { id })));
    go.send(()).unwrap();
    let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("the notice was never on its way");
    assert!(receipt.is_some(), "the notice has no receipt");
    assert!(hub(|h| h.save_all.noted.is_empty()), "the receipt of a notice that had closed was kept");
    assert_eq!(revealed.recv_timeout(HANG_GUARD).expect("the click revealed nothing"), [dir.join("Badge copy.png")]);
    other.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// A notice clicked as Viewer's last window goes still has Tracker shown
/// what was saved: Viewer runs on until it has asked. Before, the click's
/// worker kept nothing running, and Viewer ended as the notice let it go,
/// with Tracker not yet asked.
#[test]
fn a_notice_clicked_as_viewer_ends_still_shows_what_was_saved() {
    if !own_program("a_notice_clicked_as_viewer_ends_still_shows_what_was_saved") {
        return;
    }
    use olo_kit::notify::NoteEvent;
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let shown = tests_seam::hear(&tests_seam::SHOWN);
    let revealing = tests_seam::hear(&tests_seam::REVEALING);
    let revealed = tests_seam::hear(&tests_seam::REVEALED);
    let let_go = tests_seam::hear(&tests_seam::LET_GO);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (badge, harbour) = (dir.join("Badge.ico"), dir.join("Harbour.png"));
    ico_fixture(&badge);
    picture_fixture(&harbour);
    let windows = [edited(&badge), edited(&harbour)];
    let shown_go = tests_seam::hold_shown();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    let id = shown.recv_timeout(HANG_GUARD).expect("Viewer showed no notice");
    // (Every window gone: the notice alone keeps Viewer running.)
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while windows.iter().any(|w| w.is_open()) || question.is_open() {
        assert!(std::time::Instant::now() < deadline, "Quit left a window open");
        std::thread::yield_now();
    }
    let reveal_go = tests_seam::hold_reveal();
    to_hub(ToHub::Act(save_all::ActWord::Note(NoteEvent::Action { id, key: "default".into(), token: None })));
    revealing.recv_timeout(HANG_GUARD).expect("the click asked Tracker nothing");
    shown_go.send(()).unwrap();
    let_go.recv_timeout(HANG_GUARD).expect("the notice never let Viewer go");
    // (Were Viewer to end now, its end would come before this.)
    let (tx, hub_answered) = mpsc::channel();
    to_hub(ToHub::Test(Box::new(move |_| {
        let _ = tx.send(());
    })));
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while hub_answered.try_recv().is_err() {
        assert!(ended.try_recv().is_err(), "Viewer ended with Tracker not yet asked to show what it saved");
        assert!(std::time::Instant::now() < deadline, "hit the hang guard waiting for the hub");
        std::thread::yield_now();
    }
    reveal_go.send(()).unwrap();
    assert_eq!(revealed.recv_timeout(HANG_GUARD).expect("the click revealed nothing"), [dir.join("Badge copy.png")]);
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end once Tracker was asked");
}

/// Log Out given up while Viewer's question is still being worded (it
/// reads the usual folders' names, and one is on a disk that is slow to
/// answer), every window closed after, lets Viewer end: nothing is left
/// for it to do. Before, Viewer was held running from before the question
/// was worded, and with no window left it ran on until the disk answered.
#[test]
fn log_out_given_up_before_its_question_opens_lets_viewer_end() {
    if !own_program("log_out_given_up_before_its_question_opens_lets_viewer_end") {
        return;
    }
    let wording = tests_seam::hear(&tests_seam::WORDING);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (harbour, lighthouse) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&harbour);
    picture_fixture(&lighthouse);
    let windows = [edited(&harbour), edited(&lighthouse)];
    let worded = tests_seam::hold_wording();
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    wording.recv_timeout(HANG_GUARD).expect("Log Out asked about nothing");
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Cancelled { serial: 1 })));
    // (The act's end told to the windows before they are closed.)
    hub(|_| ());
    for window in &windows {
        after(window);
    }
    windows[0].with(|cx| cx.request_close());
    answer("Save changes to “Harbour.png” before closing?", "Don’t Save");
    windows[1].with(|cx| cx.request_close());
    answer("Save changes to “Lighthouse.png” before closing?", "Don’t Save");
    ended.recv_timeout(HANG_GUARD).expect("Viewer ran on with no window, held for a Log Out given up");
    // (The disk never answers: the worker stays held until the program
    // ends with the test.)
    std::mem::forget(worded);
}

/// A question worded after its Log Out was given up never opens: there
/// is nothing left to ask. Before, it opened as the disk answered, over
/// whatever the person had gone back to, and closed again at once.
#[test]
fn a_question_worded_after_its_log_out_was_given_up_never_opens() {
    if !own_program("a_question_worded_after_its_log_out_was_given_up_never_opens") {
        return;
    }
    let wording = tests_seam::hear(&tests_seam::WORDING);
    let settled = tests_seam::hear(&tests_seam::SETTLED);
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let _ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (harbour, lighthouse) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&harbour);
    picture_fixture(&lighthouse);
    let _windows = [edited(&harbour), edited(&lighthouse)];
    let worded = tests_seam::hold_wording();
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Ending { serial: 1, why: olo_kit::SessionEnd::LogOut })));
    wording.recv_timeout(HANG_GUARD).expect("Log Out asked about nothing");
    to_hub(ToHub::Act(save_all::ActWord::Session(olo_kit::SessionEndEvent::Cancelled { serial: 1 })));
    hub(|_| ());
    worded.send(()).unwrap();
    settled.recv_timeout(HANG_GUARD).expect("the question's worker never ended");
    assert!(questions.try_recv().is_err(), "a question opened for a Log Out given up while it was worded");
}

/// A Show in Tracker that Tracker never answers keeps Viewer running no
/// longer than a notice's time: a Viewer started for it alone, or whose
/// windows have gone, then ends. Before, it ran on, with no window, for
/// as long as Tracker said nothing.
#[test]
fn a_reveal_tracker_never_answers_lets_viewer_end_in_time() {
    if !own_program("a_reveal_tracker_never_answers_lets_viewer_end_in_time") {
        return;
    }
    let revealing = tests_seam::hear(&tests_seam::REVEALING);
    let ended = viewer();
    let reveal = tests_seam::hold_reveal();
    let receipt = format!("{}{}", olo_protocol::notifications::SHOW_SAVED, "0".repeat(64));
    assert!(hub(move |h| h.show_saved_args(&[receipt])), "the receipt wasn't taken as one");
    revealing.recv_timeout(HANG_GUARD).expect("Tracker was asked nothing");
    tests_seam::time_up();
    ended.recv_timeout(HANG_GUARD).expect("Viewer ran on, with no window, for a Tracker that never answered");
    // (Tracker never answers: the worker stays held until the program
    // ends with the test.)
    std::mem::forget(reveal);
}

#[test]
fn next_file_closes_the_previous_pdfs_save_as_and_export_panels() {
    if !own_program("next_file_closes_the_previous_pdfs_save_as_and_export_panels") {
        return;
    }
    let ended = viewer();
    let dir = crate::test_dir::new("viewer-step-panels-");
    let path = dir.path().join("Form.pdf");
    std::fs::write(&path, pdfdoc::tests::sample_form()).unwrap();
    picture_fixture(&dir.path().join("Photo.png"));
    to_hub(ToHub::Open(path));
    let window = hub(|h| h.docs[0].window.clone());
    olo_kit::lint::until_drawn(&window, "the PDF and its neighbour", |d, cx| d.siblings.len() == 2 && matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
    window.update(|d, cx| {
        d.run("save-as", cx);
        d.run("export", cx);
        d.run("new-signature", cx);
    });
    after(&window);
    let panels = || {
        olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            let title = cx.window_title().to_string();
            if matches!(title.as_str(), "Save As" | "Export Flattened PDF" | "New Signature" | "Adjust Size") {
                let _ = reply.send(title);
            }
        })
    };
    assert_eq!(panels().len(), 3);
    window.update(|d, cx| d.run("next-file", cx));
    loaded(&window, "Photo.png");
    assert_eq!(shown_document(&window), ("Photo.png".into(), false));
    assert!(panels().is_empty(), "a panel for Form.pdf remained open");
    window.update(|d, cx| d.run("resize", cx));
    after(&window);
    assert_eq!(panels(), ["Adjust Size"]);
    window.update(|d, cx| d.run("prev-file", cx));
    olo_kit::lint::until_drawn(&window, "Form.pdf again", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
    assert!(panels().is_empty(), "Adjust Size stayed open on Form.pdf");
    window.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer still has an open panel");
}

#[test]
fn a_late_picture_copy_leaves_a_text_fields_newer_copy_alone() {
    if !own_program("a_late_picture_copy_leaves_a_text_fields_newer_copy_alone") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("Harbour.png");
    picture_fixture(&path);
    picture_fixture(&scratch.path().join("Pier.png"));
    let window = opened(&path);
    // Hold the previous reply so Copy Picture waits in the queue.
    let (release, wait) = mpsc::channel();
    let first = Editor::new(path, (30, 10), |_| {});
    hub(|h| h.shared.copies.clone()).copy(&first, move |_, _| wait.recv_timeout(HANG_GUARD).expect("the first copy was never released"));
    window.update(|d, cx| {
        d.run("copy", cx);
        // A field's context menu copies directly, bypassing the window's Edit menu.
        let find = text_field(cx, |f| f.hint("Find"));
        find.update(cx, |f, cx| {
            f.set_text("Harbour", cx);
            f.select_all_text(cx);
            f.copy_to_clipboard();
        });
        // Close waits for the copy. Stepping on cancels that request
        // for Harbour, so the reply can't close Pier.
        d.run("close", cx);
        d.run("next-file", cx);
    });
    loaded(&window, "Pier.png");
    olo_kit::lint::until_drawn(&window, "Copy Picture waiting", |d, _| d.copying.is_some());
    release.send(()).unwrap();
    olo_kit::lint::until_drawn(&window, "Copy Picture finished", |d, _| d.copying.is_none());
    assert_eq!(shown_document(&window), ("Pier.png".into(), false));
    let (tx, rx) = mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap().as_deref(), Some("Harbour"));
    window.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn't end with its last window");
}

/// The picture shown is what its edits are made on. Replaced by another
/// program as the first edit is made, before the editor has read it,
/// the editor says the picture changed outside its window, and Quit's
/// Save for that one window keeps the other program's file, and Viewer.
/// Before, the editor read the new file, and the save wrote over it.
#[test]
fn edits_are_made_only_on_the_picture_shown() {
    if !own_program("edits_are_made_only_on_the_picture_shown") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let png = dir.join("Harbour.png");
    picture_fixture(&png);
    let window = opened(&png);
    let replacing = dir.join("theirs.png");
    image::RgbaImage::from_pixel(7, 7, image::Rgba([0, 0, 0, 255])).save(&replacing).unwrap();
    let theirs = std::fs::read(&replacing).unwrap();
    let (from, to) = (replacing.clone(), png.clone());
    window.update(move |d, cx| {
        std::fs::rename(&from, &to).unwrap();
        d.run("rotate-right", cx);
    });
    answer("“Harbour.png” changed outside this window.", "OK");
    to_hub(ToHub::Quit);
    answer("Save changes to “Harbour.png” before quitting?", "Save");
    answer("“Harbour.png” changed outside this window.", "OK");
    assert_eq!(std::fs::read(&png).unwrap(), theirs, "the other program's picture was written over");
    assert!(ended.try_recv().is_err(), "Viewer quit");
    window.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// A window asking its own “save changes?” for Quit that moves on to
/// another file puts that question away, and Quit goes on with what the
/// window shows now. Before, the act waited for an answer from a
/// question that was no longer the window's, and Viewer never quit.
#[test]
fn the_question_goes_when_its_window_moves_on() {
    if !own_program("the_question_goes_when_its_window_moves_on") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (first, next) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&first);
    picture_fixture(&next);
    let window = edited(&first);
    to_hub(ToHub::Quit);
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while !alert_up("Save changes to “Harbour.png” before quitting?") {
        assert!(std::time::Instant::now() < deadline, "the window asked nothing");
    }
    window.update(move |d, cx| d.finish(After::Open(next), cx));
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit once the window moved on");
}

/// A window asked to count while a save of its own was under way answers
/// once it moves on to the next file, and Quit goes on. Before, moving on
/// dropped the count, and Quit waited for ever.
#[test]
fn a_count_owed_is_answered_when_the_window_moves_on() {
    if !own_program("a_count_owed_is_answered_when_the_window_moves_on") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (first, next) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&first);
    picture_fixture(&next);
    let window = opened(&first);
    let (events, _deliver) = hold_picture_replies(&window);
    window.update(|d, cx| {
        d.run("rotate-right", cx);
        d.run("save", cx);
    });
    let _saved = picture_save_reply(&events);
    to_hub(ToHub::Quit);
    // (The hub has asked the window to count, and the window has heard.)
    hub(|_| ());
    after(&window);
    window.update(move |d, cx| d.finish(After::Open(next), cx));
    ended.recv_timeout(HANG_GUARD).expect("Quit waited for ever once the window moved on");
}

/// Quit with one ICO edited asks about it alone, and its Save opens Save
/// As (Viewer can't write ICO). A second Quit brings that panel forward.
/// Before, it brought the picture's window forward, over its own panel.
#[test]
fn a_second_quit_brings_the_save_as_panel_forward() {
    if !own_program("a_second_quit_brings_the_save_as_panel_forward") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let ico = dir.join("Badge.ico");
    ico_fixture(&ico);
    let window = edited(&ico);
    to_hub(ToHub::Quit);
    answer("Save changes to “Badge.ico” before quitting?", "Save");
    olo_kit::lint::until_drawn(&window, "the Save As panel", |d, _| d.act_panel.is_some());
    let (tx, rx) = mpsc::channel();
    window.update(move |d, _| {
        let _ = tx.send(d.act_panel.clone());
    });
    let panel = rx.recv_timeout(HANG_GUARD).unwrap().expect("no Save As panel");
    let raised = activations(&panel);
    to_hub(ToHub::Quit);
    hub(|_| ());
    after(&window);
    assert!(activations(&panel) > raised, "the second Quit didn't bring the Save As panel forward");
    press(&panel, "Cancel");
    after(&window);
    assert!(ended.try_recv().is_err(), "Viewer quit when its Save As was cancelled");
    window.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Starts the open editor's export (Export Video, then Export), held at
/// its first word of progress: the sender lets it go on.
fn export_held(video: &WindowHandle<Doc>) -> mpsc::Sender<()> {
    let (there, go) = video_edit::export_hold::next();
    video.update(|d, cx| d.run("edit-export", cx));
    answer("Frame rate", "Export");
    there.recv_timeout(HANG_GUARD).expect("the export never started");
    go
}

#[test]
fn gif_rates_show_the_cap_and_preserve_the_mp4_choice() {
    if !own_program("gif_rates_show_the_cap_and_preserve_the_mp4_choice") {
        return;
    }
    let ended = viewer();
    let scratch = crate::test_dir::new("viewer-rate-");
    let clip = scratch.path().join("Clip.mp4");
    video_fixture(&clip);
    let video = opened(&clip);
    edit_video(&video);
    video.update(|d, cx| d.run("edit-export", cx));

    fn panel<T: Send + 'static>(read: impl Fn(&mut olo_kit::WindowCx) -> Option<T> + Send + Sync + 'static) -> T {
        let read = Arc::new(read);
        let until = std::time::Instant::now() + HANG_GUARD;
        loop {
            let f = read.clone();
            let mut answers = olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
                if matches!(cx.window_title().as_ref(), "Export Video" | "Esporta video") {
                    let f = f.clone();
                    cx.flush_then(move |cx| {
                        if let Some(answer) = f(cx) {
                            let _ = reply.send(answer);
                        }
                    });
                }
            });
            if let Some(answer) = answers.pop() {
                return answer;
            }
            assert!(std::time::Instant::now() < until, "the export panel did not show the requested menu");
            std::thread::yield_now();
        }
    }
    let choose = |field: &'static str, choice: &'static str| {
        let (rate, quality) = panel(move |cx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            let named = |name: &str| nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(name));
            let row = named(field)?;
            let caption = |key| olo_kit::words::label_name(olo_kit::words::tr(key));
            let values = (named(caption("Frame rate:"))?.value.clone()?, named(caption("Quality:"))?.enabled);
            cx.click_at(olo_kit::point(olo_kit::px(row.x + row.width / 2.), olo_kit::px(row.y + row.height / 2.)));
            Some(values)
        });
        let (labels, chosen) = panel(move |cx| {
            let menu = olo_kit::menu::shown(cx)?;
            let items = menu.items.iter().filter_map(|item| match item {
                olo_kit::menu::MenuItem::Action(a) => Some(a),
                _ => None,
            });
            let labels = items.clone().map(|a| a.label.to_string()).collect::<Vec<_>>();
            let chosen = items.filter(|a| a.label == choice).any(|a| olo_kit::menu::choose_shown(cx, &a.command));
            Some((labels, chosen))
        });
        assert!(chosen, "{choice:?} missing from {labels:?}");
        (labels, rate, quality)
    };
    choose("Format", "Animated GIF");
    let (_, rate, quality) = choose("Format", "MP4 Video");
    assert_eq!(rate, "15 a Second");
    assert!(!quality);
    let (mp4, rate, quality) = choose("Frame rate", "60 a Second");
    assert_eq!(mp4, ["As Recorded", "60 a Second", "30 a Second", "24 a Second", "15 a Second", "10 a Second"]);
    assert_eq!(rate, "As Recorded");
    assert!(quality);
    choose("Format", "Animated GIF");
    let (gif, rate, _) = choose("Frame rate", "24 a Second");
    assert_eq!(gif, ["50 a Second", "30 a Second", "24 a Second", "15 a Second", "10 a Second"]);
    assert_eq!(rate, "50 a Second");
    assert_eq!(choose("Format", "MP4 Video").1, "24 a Second");
    assert_eq!(choose("Frame rate", "As Recorded").1, "24 a Second");
    // “Media” is also an English menu key. The translated quality must stay as it is.
    olo_kit::words::set("it");
    assert_eq!(olo_kit::words::tr("Quality:"), "Qualità:");
    panel(|cx| {
        cx.refresh();
        Some(())
    });
    assert_eq!(choose("Qualità", "Media").0, ["Alta", "Media", "Bassa"]);
    answer("Qualità", "Annulla");
    video.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer did not close after the export was canceled");
}

#[test]
fn an_upgrade_waits_for_the_closed_editors_export_to_remove_its_draft() {
    if !own_program("an_upgrade_waits_for_the_closed_editors_export_to_remove_its_draft") {
        return;
    }
    let ended = viewer();
    let dir = crate::test_dir::new("viewer-export-cleanup-");
    let clip = dir.path().join("Clip.mp4");
    video_fixture(&clip);
    let video = cut_video(&clip);
    let (sealed, go) = video_edit::export_hold::at_seal();
    video.update(|d, cx| d.run("edit-export", cx));
    answer("Frame rate", "Export");
    sealed.recv_timeout(HANG_GUARD).expect("the export never wrote its draft");
    let (tx, rx) = mpsc::channel();
    video.update(move |d, _| {
        let cancel = d.video_edit.as_ref().unwrap().exporting.as_ref().unwrap().cancel.clone();
        tx.send((d.shared.clone(), d.busy_said.clone(), cancel)).unwrap();
    });
    let (shared, busy, cancel) = rx.recv_timeout(HANG_GUARD).unwrap();
    video.close();
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while busy.load(Ordering::Relaxed) || !cancel.load(Ordering::Relaxed) {
        assert!(std::time::Instant::now() < deadline, "close didn't cancel the export");
        std::thread::park_timeout(std::time::Duration::from_millis(5));
    }
    let waiting = shared.upgrade_waits();
    go.send(()).unwrap();
    ended.recv_timeout(HANG_GUARD).expect("Viewer stayed open after the draft was removed");
    assert!(waiting, "an upgrade could interrupt cleanup");
    assert!(!shared.upgrade_waits());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(clip.exists());
}

/// Stop Editing pressed in the video editor's “Stop editing without
/// exporting?”, once the window has put its editor away: the press is
/// only queued when the alert is answered.
fn stop_editing(video: &WindowHandle<Doc>) {
    answer("Stop editing without exporting?", "Stop Editing");
    olo_kit::lint::until_drawn(video, "the video editor put away", |d, _| d.video_edit.is_none());
}

/// The id of the window's video editor.
fn editor_of(video: &WindowHandle<Doc>) -> (u64, video_edit::Edits) {
    let (tx, rx) = mpsc::channel();
    video.update(move |d, _| {
        let _ = tx.send(d.video_edit.as_ref().map(|e| (e.id(), e.now.clone())));
    });
    rx.recv_timeout(HANG_GUARD).expect("the window stopped answering").expect("no video editor")
}

/// Quit while the only window exports its video waits for the export,
/// and Viewer quits once it has gone through: the video is exported, so
/// nothing is lost. Before, the export moved the window on from where
/// Quit counted it, the window stayed open when asked to close, and Quit
/// ended with Viewer still running.
#[test]
fn a_sole_export_ends_and_viewer_quits() {
    if !own_program("a_sole_export_ends_and_viewer_quits") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let clip = dir.join("Clip.mp4");
    video_fixture(&clip);
    let video = cut_video(&clip);
    let go = export_held(&video);
    to_hub(ToHub::Quit);
    // (The act has counted the window, and waits for its export.)
    hub(|_| ());
    after(&video);
    hub(|_| ());
    assert!(ended.try_recv().is_err(), "Viewer quit before the export was done");
    go.send(()).unwrap();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit once the export was done");
    assert_eq!(&std::fs::read(dir.join("Clip (edited).mp4")).unwrap()[4..8], b"ftyp", "the export isn't an MP4");
}

/// A name with an ending Viewer can't write, chosen in the Save As panel
/// of Quit's Save, says so and ends Quit, as Cancel in the panel would: a
/// second Quit asks again. Before, Quit waited for ever, and a second Quit
/// asked nothing.
#[test]
fn a_bad_ending_in_the_acts_save_as_ends_the_act() {
    if !own_program("a_bad_ending_in_the_acts_save_as_ends_the_act") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let ico = dir.join("Badge.ico");
    ico_fixture(&ico);
    let window = edited(&ico);
    to_hub(ToHub::Quit);
    olo_kit::lint::until_drawn(&window, "Quit's question", |d, _| d.save_question.is_some());
    let (tx, rx) = mpsc::channel();
    window.update(move |d, _| {
        let _ = tx.send(d.save_question.as_ref().map(|q| q.after.clone()));
    });
    let asked = rx.recv_timeout(HANG_GUARD).unwrap().expect("no question");
    answer("Save changes to “Badge.ico” before quitting?", "Save");
    olo_kit::lint::until_drawn(&window, "the Save As panel", |d, _| d.act_panel.is_some());
    let to = dir.join("Badge copy.xyz");
    window.update(move |d, cx| {
        // (As the panel does once a name is chosen: it closes, and says
        // what was chosen.)
        if let Some(panel) = &d.act_panel {
            panel.close();
        }
        d.chosen(Purpose::SaveAs, to, asked, cx);
    });
    answer("Pictures can be saved as PNG, JPEG, WebP, BMP, TIFF or GIF.", "OK");
    to_hub(ToHub::Quit);
    answer("Save changes to “Badge.ico” before quitting?", "Cancel");
    assert_eq!(names_in(&dir), ["Badge.ico"], "something was saved");
    window.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// Close while Quit's Save is being written leaves that save Quit's: the
/// write failing ends Quit with the window open, and a second Quit asks
/// again. A Close while Quit's question about a window is out of date
/// puts that question away, and Quit asks again about the window as it
/// is now. Before, the Close took the save or the question from Quit,
/// which then waited for ever.
#[test]
fn the_acts_save_and_question_stay_the_acts_when_closed() {
    if !own_program("the_acts_save_and_question_stay_the_acts_when_closed") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (first, second) = (dir.join("Harbour.png"), dir.join("Lighthouse.png"));
    picture_fixture(&first);
    picture_fixture(&second);
    let other = opened(&second);
    // Quit's Save under way, then Close, then the write fails.
    let window = opened(&first);
    let (events, deliver) = hold_picture_replies(&window);
    window.update(|d, cx| d.run("rotate-right", cx));
    to_hub(ToHub::Quit);
    answer("Save changes to “Harbour.png” before quitting?", "Save");
    let EditEvent::Saved { id, .. } = picture_save_reply(&events) else { panic!("the save didn't go through") };
    window.update(|d, cx| d.leave(After::Close, cx));
    let why = SaveWhy::Unmade("the disk is full".into());
    deliver(EditEvent::SaveFailed { id, from: first.clone(), to: first.clone(), reason: why.to_string(), why });
    answer("“Harbour.png” couldn’t be saved.", "OK");
    assert!(window.is_open(), "the window closed when its save failed");
    to_hub(ToHub::Quit);
    answer("Save changes to “Harbour.png” before quitting?", "Cancel");
    window.close();
    // (Gone before the next Quit counts the windows.)
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while window.is_open() {
        assert!(std::time::Instant::now() < deadline, "the window didn't close");
    }
    hub(|_| ());
    // Quit's question out of date, then Close.
    let window = turned(other);
    to_hub(ToHub::Quit);
    olo_kit::lint::until_drawn(&window, "Quit's question", |d, _| d.save_question.is_some());
    window.update(|d, cx| {
        d.run("rotate-right", cx);
        d.leave(After::Close, cx);
    });
    // (The window has put the question away, Quit has heard, and the
    // window has asked again.)
    after(&window);
    hub(|_| ());
    after(&window);
    answer("Save changes to “Lighthouse.png” before quitting?", "Cancel");
    assert!(!alert_up("before closing?"), "the Close asked a question of its own beside Quit's");
    window.close();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t end with its last window");
}

/// An export whose editor was put away (Stop Editing) ending late is no
/// word on the export Quit waits for: the other window stays open until
/// that one is done, then Viewer quits. Before, the late export's end let
/// Quit close the rest while the video still exported.
#[test]
fn a_late_export_of_a_retired_editor_closes_nothing() {
    if !own_program("a_late_export_of_a_retired_editor_closes_nothing") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (clip, png) = (dir.join("Clip.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let first_go = export_held(&video);
    let (first, first_edits) = editor_of(&video);
    video.update(|d, cx| d.run("edit-done", cx));
    stop_editing(&video);
    edit_video(&video);
    video.update(|d, cx| {
        d.video_edit.as_mut().expect("video editor").selection = Some((0.3, 0.9));
        d.run("edit-cut", cx);
    });
    let second_go = export_held(&video);
    let picture = opened(&png);
    to_hub(ToHub::Quit);
    // (The act has counted both windows, and waits for the export.)
    hub(|_| ());
    after(&video);
    after(&picture);
    hub(|_| ());
    // (As the first export ends, stopped with its editor.)
    video.messenger().send(DocMsg::Exported(first, Err("stopped".into()), first_edits));
    after(&video);
    hub(|_| ());
    assert!(still_open(&picture), "the other window closed while the video still exported");
    first_go.send(()).unwrap();
    second_go.send(()).unwrap();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit once the export was done");
}

/// An export Quit waits for that fails ends Quit: nothing closes, the
/// clean window either, and the video's window stays to say why. Before,
/// its end counted as gone through, and Quit closed the clean window.
#[test]
fn a_failed_export_halts_the_act_and_closes_nothing() {
    if !own_program("a_failed_export_halts_the_act_and_closes_nothing") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (clip, png) = (dir.join("Clip.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let go = export_held(&video);
    let (editor, edits) = editor_of(&video);
    let picture = opened(&png);
    to_hub(ToHub::Quit);
    // (The act has counted both windows, and waits for the export.)
    hub(|_| ());
    after(&video);
    after(&picture);
    hub(|_| ());
    // (As the export fails, its worker's word.)
    video.messenger().send(DocMsg::Exported(editor, Err("No space left on device".into()), edits));
    after(&video);
    hub(|_| ());
    assert!(still_open(&picture), "the clean window closed after the export Quit waited for failed");
    assert!(still_open(&video), "the video's window closed after its export failed");
    // (The real export let go and gone through: Quit again, a new act,
    // ends Viewer.)
    go.send(()).unwrap();
    olo_kit::lint::until_drawn(&video, "the export's end", |d, _| d.video_edit.as_ref().is_some_and(|e| matches!(e.note, Some(save_all::RowEnd::Saved(..)))));
    to_hub(ToHub::Quit);
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit when asked again");
}

/// Whether `window` is still open, once it has taken what it was sent.
fn still_open<V: olo_kit::View>(window: &WindowHandle<V>) -> bool {
    let (tx, rx) = mpsc::channel();
    window.update(move |_, _| {
        let _ = tx.send(());
    });
    rx.recv_timeout(HANG_GUARD).is_ok() && window.is_open()
}

/// Stop, or Stop Editing, while a video's row has been encoded and before
/// it goes under its name, puts nothing there: no edited copy and no
/// draft. After Stop the edits are kept and Viewer stays; after Stop
/// Editing the next row is saved and Viewer quits. Before, the export
/// went under its name after either.
///
/// Quit again as the stopped question goes asks about both files again,
/// though the app is busy just then, and so is the export's worker or the
/// video's window. Before, with the app busy, that Quit did nothing.
#[test]
fn stop_after_encoding_publishes_no_video() {
    if !own_program("stop_after_encoding_publishes_no_video") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (clip, png) = (dir.join("Clip.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let _picture = edited(&png);
    to_hub(ToHub::Quit);
    // Stop.
    for busy in ["worker", "window"] {
        let (there, go) = video_edit::export_hold::at_seal();
        let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
        press(&question, "Save All");
        there.recv_timeout(HANG_GUARD).expect("the video's export was never sealed");
        until_shown(&question, "Stop");
        press(&question, "Stop");
        let app = keep_busy(|work| to_hub(ToHub::Test(Box::new(move |_| work()))));
        let worker = (busy == "worker").then(video_edit::export_hold::at_row_ended);
        let window = (busy == "window").then(|| keep_busy(|work| video.update(move |_, _| work())));
        go.send(()).unwrap();
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while question.is_open() {
            assert!(std::time::Instant::now() < deadline, "the question stayed up after Stop");
        }
        to_hub(ToHub::Quit);
        drop(app);
        // (Quit taken, and each window asked where it is.)
        hub(|_| ());
        drop(window);
        assert_eq!(names_in(&dir), ["Clip.mp4", "Harbour.png"], "Stop let the export go under its name, or left its draft");
        assert_eq!(shown_document(&video), ("Clip.mp4".into(), true), "Stop lost the video's edits");
        assert!(ended.try_recv().is_err(), "Viewer quit after Stop");
        drop(worker);
    }
    // Stop Editing.
    let (there, go) = video_edit::export_hold::at_seal();
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the video's export was never sealed");
    video.update(|d, cx| d.run("edit-done", cx));
    stop_editing(&video);
    go.send(()).unwrap();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit after Stop Editing");
    assert_eq!(names_in(&dir), ["Clip.mp4", "Harbour.png"], "Stop Editing let the export go under its name, or left its draft");
    assert_eq!(image::image_dimensions(&png).unwrap(), (10, 30), "the picture after the video wasn't saved");
}

/// A folder moved away once a video's copy was sealed, and another made
/// under its name, gets nothing: the row says the folder can't be found,
/// the folder moved keeps only what it held, the new one stays empty, and
/// Viewer stays. Before, the export went into the folder moved, and the
/// row said it was saved in the new one.
#[test]
fn a_folder_moved_during_an_export_gets_nothing() {
    folder_moved_gets_nothing("a_folder_moved_during_an_export_gets_nothing", video_edit::export_hold::at_seal);
}

/// A folder moved away while a video encoded, and another made under its
/// name, gets nothing, and the row says the folder can't be found, as
/// above. Before, the row looked at the video first, found nothing at its
/// name, and said it changed outside its window.
#[test]
fn a_folder_moved_while_a_video_encodes_gets_nothing() {
    folder_moved_gets_nothing("a_folder_moved_while_a_video_encodes_gets_nothing", video_edit::export_hold::next);
}

/// The two tests above, the row's export held by `hold` while its
/// folder is moved.
fn folder_moved_gets_nothing(test: &str, hold: fn() -> (mpsc::Receiver<()>, mpsc::Sender<()>)) {
    if !own_program(test) {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (out, moved) = (dir.join("out"), dir.join("moved"));
    std::fs::create_dir(&out).unwrap();
    let (clip, png) = (out.join("Clip.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let _picture = edited(&png);
    let (there, go) = hold();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the video's export was never held");
    std::fs::rename(&out, &moved).unwrap();
    std::fs::create_dir(&out).unwrap();
    go.send(()).unwrap();
    // (The run's end: its report, or the question gone with every row
    // saved.)
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while question.is_open() && !shows(&question, "OK") {
        assert!(std::time::Instant::now() < deadline, "the run never ended");
    }
    assert_eq!(names_in(&moved), ["Clip.mp4"], "the export went into the folder moved away, or left its draft there");
    assert!(names_in(&out).is_empty(), "the export went into the folder made under the old name");
    assert!(shows(&question, "Not saved: The folder “out” can’t be found."), "{:?}", shown(&question));
    assert!(ended.try_recv().is_err(), "Viewer quit with the video unsaved");
    press(&question, "OK");
    video.update(|d, cx| d.run("edit-done", cx));
    stop_editing(&video);
    to_hub(ToHub::Quit);
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit");
}

/// A picture copy keeps the bytes of its name, whatever their encoding:
/// “Caf\xe9.ico” is saved as “Caf\xe9 copy.png”. Before, the name was read
/// as UTF-8 and the copy went under another name, “Caf\u{fffd} copy.png”.
/// Its notice's Show in Tracker shows its folder, as Tracker can't be
/// sent its name. Before, it asked for the file, and nothing was shown.
#[test]
fn a_copy_keeps_its_names_bytes() {
    use std::os::unix::ffi::OsStrExt as _;
    if !own_program("a_copy_keeps_its_names_bytes") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let notes = tests_seam::hear(&tests_seam::NOTED);
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    if !utf8(&dir) {
        return;
    }
    let ended = viewer();
    let (ico, png) = (dir.join(std::ffi::OsStr::from_bytes(b"Caf\xe9.ico")), dir.join("Harbour.png"));
    ico_fixture(&ico);
    picture_fixture(&png);
    let _ico = edited(&ico);
    let _png = edited(&png);
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit");
    let copy = dir.join(std::ffi::OsStr::from_bytes(b"Caf\xe9 copy.png"));
    assert_eq!(image::image_dimensions(&copy).ok(), Some((10, 30)), "the copy isn't under the name's own bytes");
    let (_, receipt) = notes.recv_timeout(HANG_GUARD).expect("Viewer said nothing of its new file");
    assert_eq!(still_there(receipt), [dir], "Show in Tracker didn’t show the copy's folder");
}

/// Whether `dir`'s path is UTF-8, as a test that shows a folder in
/// Tracker needs. Said when it isn't (a `$TMPDIR` named so), as the test
/// can't run there.
fn utf8(dir: &Path) -> bool {
    let utf8 = dir.to_str().is_some();
    if !utf8 {
        eprintln!("not run: the scratch folder's path isn't UTF-8, and Tracker can be sent no folder of it ({})", dir.display());
    }
    utf8
}

/// The video's export asked for, as Export… and its panel's Export do,
/// once it has ended.
fn exported(video: &WindowHandle<Doc>) {
    video.update(|d, cx| d.run("edit-export", cx));
    answer("Frame rate", "Export");
    olo_kit::lint::until_drawn(video, "the export's end", |d, _| d.video_edit.as_ref().is_some_and(|e| e.note.is_some()));
}

/// An edited copy of a video is said and shown as it can be:
/// - one whose name has a line break and a byte that isn't UTF-8 in it is
///   said on one line in the editor's bar, and its Show in Tracker shows
///   the copy's folder, as Tracker can't be sent the copy's name;
/// - in a folder whose own name isn't UTF-8, the bar has no Show in
///   Tracker;
/// - a copy another file has replaced since, or that has gone, is not
///   asked for: its folder is shown.
///
/// The window goes on answering while Tracker is asked. Before, the line
/// break stopped the window as it drew the bar, Show in Tracker asked for
/// a name that was another file's or no file's, and a Tracker slow to
/// answer stopped the window.
#[test]
fn an_exported_copy_is_said_and_shown_as_it_can_be() {
    use std::os::unix::ffi::OsStrExt as _;
    if !own_program("an_exported_copy_is_said_and_shown_as_it_can_be") {
        return;
    }
    let revealed = tests_seam::hear(&tests_seam::REVEALED);
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    if !utf8(&dir) {
        return;
    }
    let ended = viewer();
    let odd = dir.join(std::ffi::OsStr::from_bytes(b"Caf\xe9\nTrip.mp4"));
    video_fixture(&odd);
    let video = cut_video(&odd);
    exported(&video);
    assert!(shows(&video, "Exported “Caf\u{fffd} Trip (edited).mp4”."), "{:?}", shown(&video));
    // (Tracker slow to answer: the window answers all the same.)
    let go = tests_seam::hold_reveal();
    press(&video, "Show in Tracker");
    editor_of(&video);
    go.send(()).unwrap();
    assert_eq!(revealed.recv_timeout(HANG_GUARD).expect("Show in Tracker showed nothing"), [dir.as_path()], "Show in Tracker didn’t show the copy's folder");
    let raw = dir.join(std::ffi::OsStr::from_bytes(b"Caf\xe9"));
    std::fs::create_dir(&raw).unwrap();
    let clip = raw.join("Clip.mp4");
    video_fixture(&clip);
    let second = cut_video(&clip);
    exported(&second);
    assert!(shows(&second, "Exported “Clip (edited).mp4”."), "{:?}", shown(&second));
    assert!(!shown(&second).iter().any(|line| line == "Show in Tracker"), "Show in Tracker is offered for a copy Tracker can be sent nothing of");
    let harbour = dir.join("Harbour.mp4");
    video_fixture(&harbour);
    let third = cut_video(&harbour);
    exported(&third);
    let copy = dir.join("Harbour (edited).mp4");
    assert!(shows(&third, "Exported “Harbour (edited).mp4”."), "{:?}", shown(&third));
    // Switching the window language changes the receipt, not the file.
    olo_kit::words::set("it");
    third.update(|_, cx| cx.refresh());
    assert!(shows(&third, "Esportazione di “Harbour (edited).mp4” completata."), "{:?}", shown(&third));
    press(&third, "Mostra in Tracker");
    assert_eq!(revealed.recv_timeout(HANG_GUARD).unwrap(), [copy.as_path()]);
    olo_kit::words::set("en");
    third.update(|_, cx| cx.refresh());
    std::fs::write(dir.join("theirs"), "another program's").unwrap();
    std::fs::rename(dir.join("theirs"), &copy).unwrap();
    press(&third, "Show in Tracker");
    assert_eq!(revealed.recv_timeout(HANG_GUARD).expect("Show in Tracker showed nothing"), [dir.as_path()], "Show in Tracker asked for another program's file");
    std::fs::remove_file(&copy).unwrap();
    press(&third, "Show in Tracker");
    assert_eq!(revealed.recv_timeout(HANG_GUARD).expect("Show in Tracker showed nothing"), [dir.as_path()], "Show in Tracker asked for a copy that has gone");
    to_hub(ToHub::Quit);
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit");
}

/// An export asked for that ends after Save All saved a copy under the
/// name the export would have taken goes under the next name, and both
/// copies are kept. Here “Trip.mp4” is exported while Quit saves
/// “Trip.MP4”, whose copy is also “Trip (edited).mp4”. Before, the export
/// chose its name as it started and put its copy over Save All's.
#[test]
fn a_standalone_export_never_replaces_a_save_alls_copy() {
    if !own_program("a_standalone_export_never_replaces_a_save_alls_copy") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (lower, upper, png) = (dir.join("Trip.mp4"), dir.join("Trip.MP4"), dir.join("Harbour.png"));
    video_fixture(&lower);
    video_fixture(&upper);
    picture_fixture(&png);
    let exporting = cut_video(&lower);
    exporting.update(|d, cx| d.run("edit-add-mark", cx));
    let saving = cut_video(&upper);
    let _picture = edited(&png);
    let go = export_held(&exporting);
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    olo_kit::lint::until_drawn(&saving, "Save All's copy of Trip.MP4", |d, _| d.video_edit.as_ref().is_some_and(|e| matches!(e.note, Some(save_all::RowEnd::Saved(..)))));
    go.send(()).unwrap();
    ended.recv_timeout(HANG_GUARD).expect("Viewer didn’t quit once the export was done");
    assert_eq!(names_in(&dir), ["Harbour.png", "Trip (edited 2).mp4", "Trip (edited).mp4", "Trip.MP4", "Trip.mp4"], "the export replaced Save All's copy, or a copy is missing");
    let marks = |name: &str| olo_video::export::marks_of(&dir.join(name));
    assert!(marks("Trip (edited).mp4").is_empty());
    assert!(matches!(marks("Trip (edited 2).mp4").as_slice(), [(_, title)] if title == "Mark 1"));
}

/// An export asked for makes a copy only of the video the editor edits:
/// - “Trip.mp4” replaced by another video before Export… makes no copy,
///   says so, and its edits stay unsaved;
/// - “Harbour.mp4” with another video renamed over it while its export
///   runs makes no copy, says so, and its edits stay unsaved;
/// - “Clip.mp4” written into while its export runs and Quit waits for it
///   makes no copy, says so, and Viewer stays open with the edits;
/// - “Pier.mp4” with another video renamed over it once its copy is
///   sealed, while Quit waits for it, makes no copy, says so, and Viewer
///   stays open with the edits.
///
/// Before, the export read the video by its name, then looked only at
/// the file it had open, and only until its copy was sealed: it made a
/// copy of the other video, of what was written, or of a video no longer
/// at the name, counted the edits as exported, and Quit closed Viewer
/// without them.
#[test]
fn an_export_of_a_video_changed_outside_makes_no_copy() {
    if !own_program("an_export_of_a_video_changed_outside_makes_no_copy") {
        return;
    }
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let unsaved = |video: &WindowHandle<Doc>| {
        let (tx, rx) = mpsc::channel();
        video.update(move |d, _| {
            let _ = tx.send(d.video_edit.as_ref().is_some_and(|e| e.unsaved()));
        });
        rx.recv_timeout(HANG_GUARD).expect("the window stopped answering")
    };
    let (trip, other) = (dir.join("Trip.mp4"), dir.join("Other.mp4"));
    video_fixture(&trip);
    video_fixture(&other);
    let video = cut_video(&trip);
    std::fs::rename(&other, &trip).unwrap();
    exported(&video);
    assert!(shows(&video, "The export failed: “Trip.mp4” changed outside this window."), "{:?}", shown(&video));
    assert!(unsaved(&video), "the edits were counted as exported");
    let (harbour, replacement) = (dir.join("Harbour.mp4"), dir.join("Replacement.mp4"));
    video_fixture(&harbour);
    video_fixture(&replacement);
    let third = cut_video(&harbour);
    let go = export_held(&third);
    std::fs::rename(&replacement, &harbour).unwrap();
    go.send(()).unwrap();
    olo_kit::lint::until_drawn(&third, "the export's end", |d, _| d.video_edit.as_ref().is_some_and(|e| e.note.is_some()));
    assert!(shows(&third, "The export failed: “Harbour.mp4” changed outside this window."), "{:?}", shown(&third));
    assert!(unsaved(&third), "the edits were counted as exported");
    let clip = dir.join("Clip.mp4");
    video_fixture(&clip);
    let second = cut_video(&clip);
    let go = export_held(&second);
    to_hub(ToHub::Quit);
    // (The act has counted the window, and waits for its export.)
    hub(|_| ());
    after(&second);
    // (Written again with the same bytes: still a video, and no longer
    // the file edited.)
    std::fs::write(&clip, std::fs::read(&clip).unwrap()).unwrap();
    go.send(()).unwrap();
    olo_kit::lint::until_drawn(&second, "the export's end", |d, _| d.video_edit.as_ref().is_some_and(|e| e.note.is_some()));
    hub(|_| ());
    after(&second);
    hub(|_| ());
    assert!(ended.try_recv().is_err(), "Viewer quit without the edits");
    assert!(shows(&second, "The export failed: “Clip.mp4” changed outside this window."), "{:?}", shown(&second));
    assert!(unsaved(&second), "the edits were counted as exported");
    assert_eq!(names_in(&dir), ["Clip.mp4", "Harbour.mp4", "Trip.mp4"], "a copy was made of a video the editor doesn't edit");
    let (pier, spare) = (dir.join("Pier.mp4"), dir.join("Spare.mp4"));
    video_fixture(&pier);
    video_fixture(&spare);
    let fourth = cut_video(&pier);
    let (there, go) = video_edit::export_hold::at_seal();
    fourth.update(|d, cx| d.run("edit-export", cx));
    answer("Frame rate", "Export");
    there.recv_timeout(HANG_GUARD).expect("the export's copy was never sealed");
    to_hub(ToHub::Quit);
    hub(|_| ());
    after(&fourth);
    std::fs::rename(&spare, &pier).unwrap();
    go.send(()).unwrap();
    olo_kit::lint::until_drawn(&fourth, "the export's end", |d, _| d.video_edit.as_ref().is_some_and(|e| e.note.is_some()));
    hub(|_| ());
    after(&fourth);
    hub(|_| ());
    assert!(ended.try_recv().is_err(), "Viewer quit without the edits");
    assert!(shows(&fourth, "The export failed: “Pier.mp4” changed outside this window."), "{:?}", shown(&fourth));
    assert!(unsaved(&fourth), "the edits were counted as exported");
    assert_eq!(names_in(&dir), ["Clip.mp4", "Harbour.mp4", "Pier.mp4", "Trip.mp4"], "a copy was made of a video no longer at its name");
}

/// A Save All row's export of a video another is renamed over once its
/// copy is sealed makes no copy: the question says the video changed
/// outside its window, the picture beside it is saved, and Viewer stays
/// open with the video's edits. Before, the row looked at the video only
/// until the copy was sealed, put the copy of the video no longer at the
/// name under its name, and Quit closed Viewer.
#[test]
fn a_rows_video_renamed_over_while_sealed_makes_no_copy() {
    if !own_program("a_rows_video_renamed_over_while_sealed_makes_no_copy") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (clip, other, png) = (dir.join("Clip.mp4"), dir.join("Other.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    video_fixture(&other);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let _picture = edited(&png);
    let (there, go) = video_edit::export_hold::at_seal();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the video's copy was never sealed");
    std::fs::rename(&other, &clip).unwrap();
    go.send(()).unwrap();
    // (The run's end: its report, or the question gone with every row
    // saved.)
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while question.is_open() && !shows(&question, "OK") {
        assert!(std::time::Instant::now() < deadline, "the run never ended");
    }
    assert_eq!(names_in(&dir), ["Clip.mp4", "Harbour.png"], "a copy was made of a video no longer at its name");
    assert!(shows(&question, "“Clip.mp4” changed outside this window."), "{:?}", shown(&question));
    assert_eq!(image::image_dimensions(&png).unwrap(), (10, 30), "the picture wasn't saved");
    assert_eq!(shown_document(&video), ("Clip.mp4".into(), true), "the video's edits were counted as exported");
    assert!(ended.try_recv().is_err(), "Viewer quit without the video's edits");
}

/// Export… into a folder moved away while the video encodes, and another
/// made under its name with the video linked back into it, is found
/// moved before its copy is sealed: no copy in either folder, the note
/// says what the put says of a folder gone, and the edits stay unsaved.
/// Before, it looked at the folder only when the video looked changed:
/// it said the video changed outside its window, or with the video
/// linked back, synced the whole copy first.
#[test]
fn an_export_into_a_folder_moved_while_it_encodes_says_so() {
    if !own_program("an_export_into_a_folder_moved_while_it_encodes_says_so") {
        return;
    }
    let _ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (out, moved) = (dir.join("out"), dir.join("moved"));
    std::fs::create_dir(&out).unwrap();
    let clip = out.join("Clip.mp4");
    video_fixture(&clip);
    let video = cut_video(&clip);
    let go = export_held(&video);
    let (sealed, _seal_go) = video_edit::export_hold::at_seal();
    std::fs::rename(&out, &moved).unwrap();
    std::fs::create_dir(&out).unwrap();
    std::fs::hard_link(moved.join("Clip.mp4"), &clip).unwrap();
    go.send(()).unwrap();
    noted_unsealed(&video, &sealed);
    let copy = out.join("Clip (edited).mp4");
    let said = olo_kit::style::one_line(&format!("The export failed: {}: ", copy.display())).into_owned();
    assert!(shows(&video, &said), "{:?}", shown(&video));
    assert_eq!(names_in(&moved), ["Clip.mp4"], "the export went into the folder moved away, or left its draft there");
    assert_eq!(names_in(&out), ["Clip.mp4"], "the export went into the folder made under the old name");
    assert_eq!(shown_document(&video), ("Clip.mp4".into(), true), "the edits were counted as exported");
}

/// Export… cancelled once its video is encoded stops there: its copy is
/// never sealed (a sync of the whole video), nothing is made, the note
/// says it was cancelled, and the edits stay unsaved. Before, the copy
/// was sealed after the cancel, and an error from the encode's last step
/// was said as a failed export.
#[test]
fn a_cancel_once_the_video_is_encoded_seals_nothing() {
    if !own_program("a_cancel_once_the_video_is_encoded_seals_nothing") {
        return;
    }
    let _ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let clip = dir.join("Clip.mp4");
    video_fixture(&clip);
    let video = cut_video(&clip);
    let (encoded, go) = video_edit::export_hold::at_encoded();
    let (sealed, _seal_go) = video_edit::export_hold::at_seal();
    video.update(|d, cx| d.run("edit-export", cx));
    answer("Frame rate", "Export");
    encoded.recv_timeout(HANG_GUARD).expect("the video was never encoded");
    let (done, cancelled) = mpsc::channel();
    video.update(move |d, cx| {
        d.run("edit-export-cancel", cx);
        let _ = done.send(());
    });
    cancelled.recv_timeout(HANG_GUARD).expect("the window stopped answering");
    go.send(()).unwrap();
    noted_unsealed(&video, &sealed);
    assert!(shows(&video, "Export canceled."), "{:?}", shown(&video));
    assert_eq!(names_in(&dir), ["Clip.mp4"], "a cancelled export made a copy");
    assert_eq!(shown_document(&video), ("Clip.mp4".into(), true), "the edits were counted as exported");
}

/// A folder moved away while a row's video encoded, and another made
/// under its name with the video linked back into it, is found moved
/// before the copy is sealed: the row says the folder can't be found, and
/// the copy is never synced. Before, the row looked at the folder only
/// when the video looked changed, and synced the whole copy before the
/// put found the folder gone.
#[test]
fn a_folder_moved_while_encoding_is_found_before_the_seal() {
    if !own_program("a_folder_moved_while_encoding_is_found_before_the_seal") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (out, moved) = (dir.join("out"), dir.join("moved"));
    std::fs::create_dir(&out).unwrap();
    let (clip, png) = (out.join("Clip.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    picture_fixture(&png);
    let _video = cut_video(&clip);
    let _picture = edited(&png);
    let (encoded, go) = video_edit::export_hold::at_encoded();
    let (sealed, _seal_go) = video_edit::export_hold::at_seal();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    encoded.recv_timeout(HANG_GUARD).expect("the video was never encoded");
    std::fs::rename(&out, &moved).unwrap();
    std::fs::create_dir(&out).unwrap();
    std::fs::hard_link(moved.join("Clip.mp4"), &clip).unwrap();
    go.send(()).unwrap();
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while question.is_open() && !shows(&question, "OK") {
        assert!(sealed.try_recv().is_err(), "the copy was sealed before its folder was looked at");
        assert!(std::time::Instant::now() < deadline, "the run never ended");
    }
    assert!(sealed.try_recv().is_err(), "the copy was sealed before its folder was looked at");
    assert!(shows(&question, "Not saved: The folder “out” can’t be found."), "{:?}", shown(&question));
    assert_eq!(names_in(&moved), ["Clip.mp4"], "the export left its draft in the folder moved away");
    assert_eq!(names_in(&out), ["Clip.mp4"], "the export went into the folder made under the old name");
    assert!(ended.try_recv().is_err(), "Viewer quit with the video unsaved");
}

/// Waits till the video's editor has a note, the end of its export,
/// failing as soon as the export reaches `sealed`, the hold once its copy
/// is sealed. (The hold is heard before the note is set, so a last look
/// after the note sees it.)
fn noted_unsealed(video: &WindowHandle<Doc>, sealed: &mpsc::Receiver<()>) {
    let deadline = std::time::Instant::now() + HANG_GUARD;
    loop {
        assert!(sealed.try_recv().is_err(), "the export sealed its copy");
        let (tx, rx) = mpsc::channel();
        video.update(move |d, _| {
            let _ = tx.send(d.video_edit.as_ref().is_some_and(|e| e.note.is_some()));
        });
        if rx.recv_timeout(HANG_GUARD).expect("the window stopped answering") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the export never ended");
    }
    assert!(sealed.try_recv().is_err(), "the export sealed its copy");
}

/// Stop pressed once a row's video is encoded, before the video is
/// looked at again, wins over a change to the video: the run ends as Stop
/// ends it, with no report that the video changed, no copy, and the
/// edits kept. Before, the row looked at the video first, and the run
/// ended in a report that it changed outside its window.
#[test]
fn stop_after_a_videos_encode_wins_over_a_change() {
    if !own_program("stop_after_a_videos_encode_wins_over_a_change") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (clip, other, png) = (dir.join("Clip.mp4"), dir.join("Other.mp4"), dir.join("Harbour.png"));
    video_fixture(&clip);
    video_fixture(&other);
    picture_fixture(&png);
    let video = cut_video(&clip);
    let _picture = edited(&png);
    let (there, go) = video_edit::export_hold::at_encoded();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the video was never encoded");
    until_shown(&question, "Stop");
    press(&question, "Stop");
    std::fs::rename(&other, &clip).unwrap();
    go.send(()).unwrap();
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while question.is_open() && !shows(&question, "OK") {
        assert!(std::time::Instant::now() < deadline, "the run never ended");
    }
    assert!(!question.is_open(), "Stop didn't end the run: {:?}", shown(&question));
    assert_eq!(names_in(&dir), ["Clip.mp4", "Harbour.png"], "Stop left a copy behind");
    assert_eq!(shown_document(&video), ("Clip.mp4".into(), true), "Stop lost the video's edits");
    assert!(ended.try_recv().is_err(), "Viewer quit after Stop");
}

/// Export… makes its copy in a folder its owner can write and search but
/// not list (0300). Before, the folder couldn't be opened for the copy,
/// and the export failed.
#[test]
fn an_export_goes_into_a_folder_that_cant_be_listed() {
    use std::os::unix::fs::PermissionsExt as _;
    /// The folder opened again, however the test ends.
    struct Shut<'a>(&'a Path);
    impl Drop for Shut<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    if !own_program("an_export_goes_into_a_folder_that_cant_be_listed") {
        return;
    }
    // SAFETY: no arguments, and it can't fail.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("not run: root can list any folder");
        return;
    }
    let _ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let shut = scratch.path().canonicalize().unwrap().join("Shut");
    std::fs::create_dir(&shut).unwrap();
    let clip = shut.join("Clip.mp4");
    video_fixture(&clip);
    // (Opened while it can be listed: `cut_video` counts a window as
    // loaded only once its folder's other files are listed, for its
    // arrows.)
    let video = cut_video(&clip);
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o300)).unwrap();
    let _open_after = Shut(&shut);
    exported(&video);
    assert!(shows(&video, "Exported “Clip (edited).mp4”."), "{:?}", shown(&video));
    assert!(shut.join("Clip (edited).mp4").is_file(), "the copy isn't there");
}

/// A Save All row's export of a video another is renamed over while it
/// runs makes no copy: the question says the video changed outside its
/// window, the picture beside it is saved, and Viewer stays open with
/// the video's edits. Before, the row looked only at the file it had
/// open, which a rename leaves as it was, exported the video no longer
/// at the name and counted the edits as exported.
#[test]
fn a_rows_export_of_a_video_renamed_over_makes_no_copy() {
    if !own_program("a_rows_export_of_a_video_renamed_over_makes_no_copy") {
        return;
    }
    let questions = tests_seam::hear(&tests_seam::ASKED);
    let ended = viewer();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let (trip, other, png) = (dir.join("Trip.mp4"), dir.join("Other.mp4"), dir.join("Harbour.png"));
    video_fixture(&trip);
    video_fixture(&other);
    picture_fixture(&png);
    let video = cut_video(&trip);
    let _picture = edited(&png);
    let (there, go) = video_edit::export_hold::next();
    to_hub(ToHub::Quit);
    let question = questions.recv_timeout(HANG_GUARD).expect("Viewer asked no question");
    press(&question, "Save All");
    there.recv_timeout(HANG_GUARD).expect("the video's export never started");
    std::fs::rename(&other, &trip).unwrap();
    go.send(()).unwrap();
    until_shown(&question, "“Trip.mp4” changed outside this window.");
    assert_eq!(image::image_dimensions(&png).unwrap(), (10, 30), "the picture wasn't saved");
    assert_eq!(names_in(&dir), ["Harbour.png", "Trip.mp4"], "a copy was made of a video no longer at its name");
    assert_eq!(shown_document(&video), ("Trip.mp4".into(), true), "the video's edits were counted as exported");
    assert!(ended.try_recv().is_err(), "Viewer quit without the video's edits");
}
