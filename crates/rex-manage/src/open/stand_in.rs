//! Rex clients for tests. They write down what they are asked for and do
//! nothing else. The programs that open Rex include this file in their
//! own tests too. A test that uses it runs in a program of its own, with a
//! `HOME` of its own and `HOME/bin` as its whole `PATH`, so that no client
//! of the person's can start.

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    time::{Duration, Instant},
};

fn home() -> PathBuf {
    std::env::var_os("HOME").unwrap().into()
}

/// A program that writes down its arguments, and then does `then`.
pub fn program(name: &str, then: &str) {
    let path = home().join("bin").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("#!/bin/sh\nIFS='|'\nprintf '%s\\n' \"${{0##*/}}|$*\" >> \"$HOME/started\"\n{then}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    // (A program beside this one would be found first.)
    assert_eq!(olo_xdg::find_program(name), Some(path));
}

pub fn remove(name: &str) {
    fs::remove_file(home().join("bin").join(name)).unwrap();
}

/// The receipt of the shipped OTalk app, in the part that counts.
pub fn otalk_app(installed: bool, enabled: bool) {
    let app = olo_xdg::data_dir().join("otalk/rex");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("active.json"), format!(r#"{{"id":"rex","installed":{installed},"enabled":{enabled}}}"#)).unwrap();
}

/// The shipped OTalk client, ready to start.
pub fn otalk_client() {
    program("otalk", "");
    otalk_app(true, true);
    olo_xdg::experimental::set_otalk_enabled(true);
}

/// What was started since the last call, a line for each: the program and
/// its arguments, with `|` between them.
pub fn started() -> String {
    let record = home().join("started");
    let started = fs::read_to_string(&record).unwrap_or_default();
    // (The line can be on its way.)
    if !started.ends_with('\n') {
        return String::new();
    }
    fs::remove_file(record).unwrap();
    started.trim_end().to_owned()
}

/// [`started`], for a window that starts one on a thread of its own.
pub fn starts() -> String {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let started = started();
        if !started.is_empty() {
            return started;
        }
        assert!(Instant::now() < until, "no Rex client was started");
        std::thread::sleep(Duration::from_millis(5));
    }
}
