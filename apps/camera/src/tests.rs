//! Camera's window in a headless program of the test's own, with stand-in
//! cameras from a folder: each marks that it is streaming with a file
//! beside it (`olo_camera::Source::Folder`), so a test sees a camera's
//! light, and waits on the folder for it.

#[path = "../tests/watch/mod.rs"]
mod watch;

use std::path::{Path, PathBuf};

use olo_camera::Source;
use olo_kit::{WindowHandle, WindowOptions};
use watch::{Watch, on};

use crate::view::{Camera, Msg};

fn open(cams: &Path, store: Option<PathBuf>) -> WindowHandle<Camera> {
    let source = Source::Folder(cams.to_owned());
    olo_kit::open_window(WindowOptions::new("Camera", 640.0, 480.0), move |cx| Camera::new(source, store, None, cx))
}

fn folder(cameras: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new().prefix("olo-camera-test.").tempdir().unwrap();
    std::fs::create_dir(dir.path().join("cams")).unwrap();
    for (key, name) in cameras {
        std::fs::write(dir.path().join("cams").join(key), format!("{name}\n")).unwrap();
    }
    dir
}

/// The camera is on only while its window is shown: out of sight
/// (minimized, on a workspace not shown) its light goes off, back in
/// sight it comes on again, and closing the window turns it off.
#[test]
fn the_camera_is_off_while_its_window_is_out_of_sight_and_once_it_closes() {
    let deadline = watch::guard();
    let _lint = olo_kit::lint::Lint::new();
    let dir = folder(&[("a", "Test A")]);
    let cams = dir.path().join("cams");
    let watch = Watch::new(&[&cams], deadline);
    let window = open(&cams, None);
    watch.until("the camera on", || on(&cams, "a"));
    window.update(|_, cx| cx.headless_suspended(true));
    watch.until("the camera off out of sight", || !on(&cams, "a"));
    window.update(|_, cx| cx.headless_suspended(false));
    watch.until("the camera on again in sight", || on(&cams, "a"));
    window.update(|_, cx| cx.close_window());
    watch.until("the camera off once the window closed", || !on(&cams, "a"));
}

/// The camera chosen is remembered by its key. Unplugged, Camera says so
/// and offers another, which it opens only when asked; a camera plugged
/// in meanwhile joins the list without taking over; and the one chosen
/// comes back when it is plugged in again.
#[test]
fn the_chosen_camera_is_remembered_waits_and_comes_back() {
    let deadline = watch::guard();
    let _lint = olo_kit::lint::Lint::new();
    let dir = folder(&[("a", "Test A"), ("b", "Test B")]);
    let cams = dir.path().join("cams");
    let watch = Watch::new(&[&cams], deadline);
    let store = dir.path().join("camera.json");
    let window = open(&cams, Some(store.clone()));
    watch.until("the first camera on", || on(&cams, "a"));
    window.update(|v, cx| {
        olo_kit::View::command(v, "camera:b", cx);
    });
    watch.until("the second camera on, the first off", || on(&cams, "b") && !on(&cams, "a"));
    window.update(|_, cx| cx.close_window());
    watch.until("both off", || !on(&cams, "a") && !on(&cams, "b"));

    // The kit flushes pending saves on exit. Here both windows run in
    // one process, and closing the camera can finish before the save.
    olo_kit::store::flush();
    let saved = olo_kit::store::load::<crate::view::Saved>(&store).expect("saved camera settings");
    assert_eq!(saved.camera.as_deref(), Some("b"));

    let window = open(&cams, Some(store));
    watch.until("the second camera on again, as it was chosen", || on(&cams, "b"));
    watch.forget();
    std::fs::remove_file(cams.join("b")).unwrap();
    watch.until("the second camera off once it's unplugged", || !on(&cams, "b"));
    // (The stream tells the window as it ends, and the window takes the
    // message in its own turn: asked again until it has, as nothing says
    // when it has drawn it.)
    let nodes = loop {
        let nodes = olo_kit::lint::nodes(&window);
        if nodes.iter().any(|n| n.name.as_deref() == Some("Test B was disconnected.")) {
            break nodes;
        }
        assert!(std::time::Instant::now() < deadline, "the hang guard ended the wait for Camera to say so: {nodes:#?}");
    };
    let has = |role: &str, name: &str| nodes.iter().any(|n| n.role == role && n.name.as_deref() == Some(name));
    assert!(has("Button", "Use Test A"), "{nodes:#?}");
    assert!(!on(&cams, "a"), "the other camera waits to be asked");

    window.update(|v, cx| olo_kit::View::message(v, Msg::Use("a".into()), cx));
    watch.until("the other camera on once asked", || on(&cams, "a"));
    std::fs::write(cams.join("c"), "Test C\n").unwrap();
    std::fs::write(cams.join("b"), "Test B\n").unwrap();
    watch.until("the chosen camera back once it's plugged in again", || on(&cams, "b") && !on(&cams, "a"));
    assert!(!watch.was_created(".c.streaming"), "the camera plugged in meanwhile never took over");
    window.update(|_, cx| cx.close_window());
    watch.until("all off", || !on(&cams, "a") && !on(&cams, "b"));
}

#[test]
fn session_end_waits_for_the_recording_to_be_saved() {
    use olo_kit::{SessionEnd, SessionEndAnswer::*, SessionEndEvent, View as _};

    let mut scratch = None;
    let ran = olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let home = scratch.insert(folder(&[("a", "Test Camera")])).path();
        std::fs::create_dir(home.join("Videos")).unwrap();
        child.env_clear().env("HOME", home).env("TMPDIR", home).env("XDG_RUNTIME_DIR", home).env("OLO_LANGUAGE", "en");
    });
    if ran.is_some() {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let window = open(&home.join("cams"), None);
    let (send, answers) = std::sync::mpsc::channel();
    window.update(move |v, cx| {
        v.session_answers = Some(send);
        v.command("mode-video", cx);
    });
    let reply = |serial, answer| {
        let got = answers.recv_timeout(std::time::Duration::from_secs(15)).unwrap_or_else(|e| panic!("waiting for {answer:?} on request {serial}: {e}"));
        assert_eq!(got, (serial, answer));
    };
    let end = |serial, why| assert!(window.messenger().send(Msg::Session(SessionEndEvent::Ending { serial, why })));
    let press = |question: &'static str, button: &'static str| {
        olo_kit::lint::settle(&window);
        let clicks = olo_kit::ask_windows_with(watch::HANG, move |cx, reply| {
            cx.flush_then(move |cx| {
                let tree = olo_kit::agent::tree(cx);
                if tree.nodes.iter().any(|n| n.name.as_deref() == Some(question))
                    && let Some(b) = tree.nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(button))
                {
                    cx.click_at(olo_kit::point(olo_kit::px(b.x + b.width / 2.0), olo_kit::px(b.y + b.height / 2.0)));
                    let _ = reply.send(());
                }
            });
        });
        assert_eq!(clicks.len(), 1, "{button} in {question}");
    };
    olo_kit::lint::until_drawn(&window, "the camera to open", |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Start Recording")));
    end(1, SessionEnd::LogOut);
    reply(1, Agreed);
    olo_kit::lint::drawn(&window, |cx| cx.headless_key("space")).recv_timeout(watch::HANG).unwrap();
    reply(1, Withdrew);
    olo_kit::lint::until_drawn(&window, "one second of video", |_, cx| {
        olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Status" && n.name.as_deref().is_some_and(|s| s.starts_with("Recording ") && s != "Recording 0:00"))
    });
    end(2, SessionEnd::Restart);
    reply(2, Asking);
    press("Stop recording and save the video before restarting?", "Cancel");
    reply(2, Refused);
    end(3, SessionEnd::LogOut);
    reply(3, Asking);
    window.messenger().send(Msg::Session(SessionEndEvent::Cancelled { serial: 3 }));
    end(4, SessionEnd::ShutDown);
    reply(4, Asking);
    press("Stop recording and save the video before shutting down?", "Stop Recording");
    reply(4, Agreed);
    let files: Vec<_> = std::fs::read_dir(home.join("Videos")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 1);
    assert!(olo_video::read::Video::open(&files[0]).unwrap().seconds() > 0.0);
    end(4, SessionEnd::ShutDown);
    reply(4, Agreed);
    window.close();
}
