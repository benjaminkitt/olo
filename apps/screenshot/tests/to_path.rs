//! Run the built `olo-screenshot --to PATH` on a private desktop, with
//! `--silent` and with `--region`, as a program that takes a picture to
//! hand on: the picture is written to PATH, over the file there and
//! with its permissions, in the format its name says, and nowhere else.
//! Nothing goes into the screenshots folder or anywhere else in HOME,
//! and the program ends at once instead of staying to hold the path on
//! the clipboard. A region that is cancelled writes nothing. A name
//! with no picture format in it is refused before any picture is taken,
//! and so is `--to` alone.

use std::{
    os::unix::{fs::PermissionsExt as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::Value;

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

/// Every picture file under `dir`, at any depth.
fn pictures(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            found.extend(pictures(&path));
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| ["png", "jpg", "jpeg", "bmp", "tif", "tiff", "webp"].contains(&e.to_ascii_lowercase().as_str())) {
            found.push(path);
        }
    }
    found.sort();
    found
}

#[test]
#[ignore = "live: olo-screenshot on a private desktop, with app_server and olo-bus built"]
fn a_picture_sent_to_a_path_goes_there_and_nowhere_else() {
    let target = test_live::desktop_target();
    for name in ["olo-app-server", "olo-bus"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run tools/dev/test-changed for this module");
    }
    let scratch = test_dir::new("st");
    let dir = scratch.path();
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    let deadline = Instant::now() + Duration::from_secs(75);
    let tsession = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/dev/tsession");
    // Nothing of the computer's: a test desktop, and a program in it,
    // shares its system bus and sound unless told otherwise.
    let own = [("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-system-bus", dir.display())), ("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))];
    let session = |args: &[&str]| {
        let out = Command::new("/usr/bin/python3")
            .args(["-I", tsession])
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("TMPDIR", dir)
            .env("TSESSION_DIR", dir)
            .env("TSESSION_TREE_ONLY", "1")
            .env("OLO_LANGUAGE", "en")
            .env("TSESSION_PROFILE", "debug")
            .env("CARGO_TARGET_DIR", &target)
            .envs(own.clone())
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REALTIME", "0")
            .output()
            .unwrap();
        assert!(out.status.success(), "tsession {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let pid = std::process::id().to_string();
    session(&["start", "s", "1280x800", "--scale", "1", "--owner", &pid, "--home", home.to_str().unwrap()]);
    let desk: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("desks/s/env.json")).unwrap()).unwrap();

    // olo-screenshot in the desktop, as a program there runs it. One that
    // put the path on the clipboard would stay running until something
    // else is copied, so it would still be running at the hang guard.
    let start = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_olo-screenshot"));
        command.args(args).env_clear().env("PATH", "/usr/bin:/bin").env("OLO_LANGUAGE", "en").stdout(Stdio::piped()).stderr(Stdio::piped());
        for (key, value) in desk.as_object().unwrap() {
            if let Some(value) = value.as_str() {
                command.env(key, value);
            }
        }
        command.envs(own.clone());
        // The usual one, by which a new file can be read by everyone.
        // SAFETY: umask only sets the new process's own mask.
        unsafe {
            command.pre_exec(|| {
                libc::umask(0o022);
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        ended
    };
    let screenshot = |args: &[&str]| -> Output {
        start(args).recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| panic!("olo-screenshot {args:?} was still running at the hang guard")).unwrap()
    };
    // `--region`, with `input` given until the picker has taken it. Input
    // from before it covers the screen goes to the empty desktop.
    let region = |to: &Path, input: &[&str]| -> Output {
        let ended = start(&["--region", "--to", to.to_str().unwrap()]);
        loop {
            match ended.try_recv() {
                Ok(ran) => return ran.unwrap(),
                Err(mpsc::TryRecvError::Empty) => assert!(Instant::now() < deadline, "the region picker was still running at the hang guard, after {input:?}"),
                Err(e) => panic!("{e}"),
            }
            session(input);
        }
    };

    let out = dir.join("out");
    std::fs::create_dir(&out).unwrap();
    let path = out.join("shot.jpg");
    std::fs::write(&path, "an older file of that name").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let before = pictures(&home);

    let ran = screenshot(&["--silent", "--to", path.to_str().unwrap()]);
    assert!(ran.status.success(), "olo-screenshot --silent --to: {}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout), format!("{}\n", path.display()), "only the path it wrote, on standard output");
    let written = std::fs::read(&path).unwrap();
    assert_eq!(image::guess_format(&written).ok(), Some(image::ImageFormat::Jpeg), "a JPEG, as the name says, over the older file");
    let picture = image::load_from_memory(&written).unwrap();
    assert_eq!((picture.width(), picture.height()), (1280, 800), "the whole screen");
    assert_eq!(mode(&path), 0o600, "a file only its owner could read is still that");
    let left: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["shot.jpg"], "nothing else beside it, a part file neither");
    assert_eq!(pictures(&home), before, "no picture in the screenshots folder, or anywhere else in HOME");

    // The other formats, by each spelling of a name.
    use image::ImageFormat::{Bmp, Jpeg, Png, Tiff, WebP};
    for (name, format) in [("a.png", Png), ("b.jpeg", Jpeg), ("c.BMP", Bmp), ("d.tif", Tiff), ("e.tiff", Tiff), ("f.webp", WebP)] {
        let path = out.join(name);
        let ran = screenshot(&["--silent", "--to", path.to_str().unwrap()]);
        assert!(ran.status.success(), "{name}: {}", String::from_utf8_lossy(&ran.stderr));
        assert_eq!(image::guess_format(&std::fs::read(&path).unwrap()).ok(), Some(format), "{name} holds what its name says");
        if format == Png {
            assert_eq!(olo_xdg::png_size(std::io::Cursor::new(std::fs::read(&path).unwrap())).unwrap().per_metre, Some((3780, 3780)));
        }
        assert_eq!(mode(&path), 0o644, "{name}, a new file, has a new file's permissions");
        std::fs::remove_file(path).unwrap();
    }

    // A part of the screen, dragged out: that part, there and nowhere else.
    let part = out.join("part.png");
    std::fs::write(&part, "an older file of that name").unwrap();
    let ran = region(&part, &["drag", "s", "100", "300", "400", "500"]);
    assert!(ran.status.success(), "olo-screenshot --region --to: {}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout), format!("{}\n", part.display()));
    let picture = image::open(&part).unwrap();
    assert_eq!((picture.width(), picture.height()), (300, 200), "the part dragged out");
    assert_eq!(pictures(&home), before);
    // Cancelled with Escape: nothing said, and the older file as it was.
    let taken = std::fs::read(&part).unwrap();
    let ran = region(&part, &["key", "s", "1"]);
    assert_eq!((ran.status.success(), ran.stdout.is_empty()), (true, true), "a cancel says nothing: {ran:?}");
    assert!(std::fs::read(&part).unwrap() == taken, "a cancel leaves the file there alone");
    session(&["scale", "s", "2"]);
    let ran = region(&part, &["drag", "s", "100", "150", "300", "250"]);
    assert!(ran.status.success(), "2× region: {ran:?}");
    let size = olo_xdg::png_size(std::io::Cursor::new(std::fs::read(&part).unwrap())).unwrap();
    assert_eq!((size.pixels, size.per_metre), ((400, 200), Some((7559, 7559))));
    session(&["scale", "s", "1"]);
    std::fs::remove_file(part).unwrap();

    // Refused, with nothing written: a name that isn't a picture's, no
    // name, another option in its place, a second --to, a folder that
    // isn't there, and --to by itself, which would otherwise open the
    // window.
    let (text, nowhere, alone) = (out.join("shot.txt"), out.join("none/shot.png"), out.join("alone.png"));
    let [text, nowhere, alone] = [&text, &nowhere, &alone].map(|p| p.to_str().unwrap());
    for args in [&["--silent", "--to", text][..], &["--silent", "--to"], &["--to", "--silent"], &["--silent", "--to", alone, "--to"], &["--silent", "--to", nowhere], &["--to", alone]] {
        let ran = screenshot(args);
        assert!(!ran.status.success(), "{args:?} is refused");
        assert!(ran.stdout.is_empty() && !ran.stderr.is_empty(), "{args:?} says why, as an error: {ran:?}");
    }
    let left: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["shot.jpg"], "nothing written for them");
    assert_eq!(pictures(&home), before);
    session(&["stop", "s"]);
}
