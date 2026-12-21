use super::*;
use std::{
    cell::RefCell,
    ffi::CString,
    fs::{self, File},
    io::{ErrorKind, Read},
    os::fd::FromRawFd,
    process::Command,
    time::{Duration, Instant},
};

const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="red"/></svg>"#;
/// One opaque blue pixel, as a PNG.
const BLUE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYPj/HwADAgH/5ncLrgAAAABJRU5ErkJggg==";

thread_local! {
    static SWAP: RefCell<Option<(PathBuf, PathBuf)>> = const { RefCell::new(None) };
}

pub(super) fn before_read(path: &Path) {
    SWAP.with(|swap| {
        let mut swap = swap.borrow_mut();
        if swap.as_ref().is_some_and(|(target, _)| target == path) {
            let (target, replacement) = swap.take().unwrap();
            fs::rename(replacement, target).unwrap();
        }
    });
}

pub(crate) fn fifo(path: &Path) {
    let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: The name is NUL-terminated and belongs to the test.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

fn watch_fifo(path: &Path) -> File {
    // SAFETY: This creates and returns a descriptor for this test.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: The successful call above transferred ownership of fd.
    let events = unsafe { File::from_raw_fd(fd) };
    let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: The descriptor is live and the name is NUL-terminated.
    assert!(unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_OPEN) } >= 0);
    events
}

fn unopened(mut events: File) {
    assert_eq!(events.read(&mut [0; 64]).map_err(|e| e.kind()), Err(ErrorKind::WouldBlock), "opened a FIFO for reading");
}

fn swap_in_fifo(path: &Path) -> File {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, SVG).unwrap();
    let replacement = path.with_extension("pipe");
    fifo(&replacement);
    let watch = watch_fifo(&replacement);
    SWAP.with(|swap| swap.replace(Some((path.to_owned(), replacement))));
    watch
}

#[test]
fn icon_and_mime_readers_skip_nonregular_inputs() {
    const CASE: &str = "OLO_XDG_OPEN_TEST";
    if let Ok(case) = std::env::var(CASE) {
        let root = std::env::current_dir().unwrap();
        assert_eq!(std::env::var_os("HOME").map(PathBuf::from), Some(root.join("home")));
        exercise(&case, &root);
        return;
    }
    let cases = ["render", "recolour", "png", "icon", "marker", "sniff", "globs2", "aliases", "subclasses", "broader", "types", "kinds", "linked", "linked-fifo"];
    let mut children: Vec<_> = cases
        .into_iter()
        .map(|case| {
            let dir = crate::test_dir::new("xdg-open-");
            let root = dir.path();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .env_clear()
                .current_dir(root)
                .env(CASE, case)
                .env("HOME", root.join("home"))
                .env("OLO_DATA", root.join("data"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("TMPDIR", root)
                // (Through the working folder, so a TMPDIR with `:` in it
                // can't split them.)
                .env("XDG_DATA_DIRS", "/proc/self/cwd/bad:/proc/self/cwd/good");
            let child = {
                let _spawning = TEST_CHILD_SPAWN.lock().unwrap();
                command.spawn().unwrap()
            };
            (case, dir, child)
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut failures = Vec::new();
    for (case, _, child) in &mut children {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                if !status.success() {
                    failures.push(format!("{case}: {status}"));
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                failures.push(format!("{case}: blocked opening the input"));
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join(", "));
}

fn exercise(case: &str, root: &Path) {
    let path = root.join("input");
    match case {
        "render" => {
            let path = root.join("data/icons/svg/fixture-open.svg");
            let events = swap_in_fifo(&path);
            assert!(render_own_icon("classic", "fixture-open", 8).is_none());
            unopened(events);
            fs::remove_file(&path).unwrap();
            fs::write(path, SVG).unwrap();
            assert_eq!(&render_own_icon("classic", "fixture-open", 8).unwrap().rgba[..4], &[255, 0, 0, 255]);
        }
        "recolour" => {
            let path = root.join("data/themes/platinum/icons/recolour.txt");
            let events = swap_in_fifo(&path);
            assert!(themes::recolour("platinum").is_none());
            unopened(events);
        }
        "icon" => {
            let events = swap_in_fifo(&path);
            assert!(icon_bytes(&path, ICON_LIMIT).is_none());
            unopened(events);
        }
        "png" | "marker" | "sniff" => {
            fifo(&path);
            let events = watch_fifo(&path);
            match case {
                "png" => assert!(decode_png(&path).is_none()),
                "marker" => assert!(!supports_reader(&path, b"marker")),
                _ => assert_eq!(mime::for_path(&path), "text/plain"),
            }
            unopened(events);
            let target = root.join("regular");
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            if case == "marker" {
                let mut binary = vec![0; 32766];
                binary.extend_from_slice(b"marker");
                fs::write(target, binary).unwrap();
                assert!(supports_reader(&path, b"marker"));
            } else if case == "png" {
                let image = Image { width: 1, height: 1, rgba: vec![255, 0, 0, 255], premultiplied: false };
                fs::write(target, image.to_png().unwrap()).unwrap();
                assert_eq!(decode_png(&path).unwrap().rgba, image.rgba);
            } else {
                fs::write(target, "%PDF-1.7").unwrap();
                assert_eq!(mime::for_path(&path), "application/pdf");
            }
        }
        "linked" | "linked-fifo" => {
            // A drawing's own picture is drawn, a file it links never read.
            let linked = root.join("linked.png");
            if case == "linked" {
                fs::write(&linked, Image { width: 1, height: 1, rgba: vec![255, 0, 0, 255], premultiplied: false }.to_png().unwrap()).unwrap();
            } else {
                fifo(&linked);
            }
            // (Linked through the folder held open, so the link is plain
            // ASCII whatever the folder's name holds.)
            let held = fs::File::open(root).unwrap();
            let drawing = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image x="0" y="0" width="4" height="8" preserveAspectRatio="none" href="data:image/png;base64,{BLUE_PNG}"/><image x="4" y="0" width="4" height="8" preserveAspectRatio="none" href="/proc/self/fd/{}/linked.png"/></svg>"#,
                std::os::fd::AsRawFd::as_raw_fd(&held)
            );
            let image = svg::render(drawing.as_bytes(), 8, false).unwrap();
            let alpha = |x: usize| image.rgba[(4 * 8 + x) * 4 + 3];
            assert_eq!((alpha(1), alpha(6)), (255, 0), "its own picture, and the file it links");
        }
        "kinds" => {
            let path = mime::own_kinds_file();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fifo(&path);
            assert!(mime::own_kinds().is_empty());
        }
        other => {
            let bad = root.join("bad/mime");
            let good = root.join("good/mime");
            fs::create_dir_all(&bad).unwrap();
            fs::create_dir_all(&good).unwrap();
            let parent = "application/x-fixture-parent";
            let child = "application/x-fixture-child";
            let name = if other == "broader" { "subclasses" } else { other };
            fifo(&bad.join(name));
            let text = match other {
                "globs2" => format!("50:{child}:*.fixture-open\n"),
                "types" => format!("{child}\n"),
                _ => format!("{child} {parent}\n"),
            };
            fs::write(good.join(name), text).unwrap();
            match other {
                "globs2" => assert_eq!(mime::from_name("x.fixture-open").as_deref(), Some(child)),
                "types" => assert!(mime::known().contains(&child.to_owned())),
                "broader" => assert_eq!(mime::broader_of(child), [parent]),
                _ => assert!(mime::is_a(child, parent)),
            }
        }
    }
}
