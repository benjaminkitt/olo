//! Run the built `olo-screenshot --silent --to PATH` on a private desktop,
//! as a program that takes a picture to hand on: the picture is written
//! to PATH, over the file there, in the format its name says, and nowhere
//! else. Nothing goes into the screenshots folder or anywhere else in
//! HOME, and the program ends at once instead of staying to hold the path
//! on the clipboard. A name with no picture format in it is refused
//! before any picture is taken.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::Value;

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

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
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
    for name in ["olo-app-server", "olo-bus"] {
        assert!(target.join("debug").join(name).is_file(), "missing {name}, run jato build -p app_server -p olo-bus");
    }
    let scratch = test_dir::new("st");
    let dir = scratch.path();
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    let deadline = Instant::now() + Duration::from_secs(75);
    let tsession = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/dev/tsession");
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
            .env("CARGO_TARGET_DIR", &target)
            // Nothing of the computer's: a test desktop shares its system
            // bus and sound unless told otherwise.
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-system-bus", dir.display()))
            .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()))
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
    let screenshot = |args: &[&str]| -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_olo-screenshot"));
        command.args(args).env_clear().env("PATH", "/usr/bin:/bin").env("OLO_LANGUAGE", "en").stdout(Stdio::piped()).stderr(Stdio::piped());
        for (key, value) in desk.as_object().unwrap() {
            if let Some(value) = value.as_str() {
                command.env(key, value);
            }
        }
        let child = command.spawn().unwrap();
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        ended.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap_or_else(|_| panic!("olo-screenshot {args:?} was still running at the hang guard")).unwrap()
    };

    let out = dir.join("out");
    std::fs::create_dir(&out).unwrap();
    let path = out.join("shot.jpg");
    std::fs::write(&path, "an older file of that name").unwrap();
    let before = pictures(&home);

    let ran = screenshot(&["--silent", "--to", path.to_str().unwrap()]);
    assert!(ran.status.success(), "olo-screenshot --silent --to: {}", String::from_utf8_lossy(&ran.stderr));
    assert_eq!(String::from_utf8_lossy(&ran.stdout), format!("{}\n", path.display()), "only the path it wrote, on standard output");
    let written = std::fs::read(&path).unwrap();
    assert_eq!(image::guess_format(&written).ok(), Some(image::ImageFormat::Jpeg), "a JPEG, as the name says, over the older file");
    let picture = image::load_from_memory(&written).unwrap();
    assert_eq!((picture.width(), picture.height()), (1280, 800), "the whole screen");
    let left: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["shot.jpg"], "nothing else beside it, a part file neither");
    assert_eq!(pictures(&home), before, "no picture in the screenshots folder, or anywhere else in HOME");

    // A name that isn't a picture's: refused, and nothing written.
    let ran = screenshot(&["--silent", "--to", out.join("shot.txt").to_str().unwrap()]);
    assert!(!ran.status.success(), "a .txt name is refused");
    assert!(String::from_utf8_lossy(&ran.stderr).contains(".png, .jpg"), "it says which names it takes: {}", String::from_utf8_lossy(&ran.stderr));
    assert!(!out.join("shot.txt").exists(), "nothing written for it");
    assert_eq!(pictures(&home), before);
    session(&["stop", "s"]);
}
