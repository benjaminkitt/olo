//! The name and icon that the desktop finds for the window of an app
//! opened from O ▸ OTalk Apps. No display is needed for it.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use olo_xdg::desktop_entry::{self, DesktopEntry};
use serde_json::{Value, json};
use tempfile::TempDir;

/// A home folder where one shipped app is opened. OTalk is on, and the
/// desktop lets every launch go ahead.
struct Home {
    folder: TempDir,
    app: &'static str,
    /// The ID of the app's window.
    window: String,
}

impl Home {
    fn new(app: &'static str) -> Self {
        // (A short path, since the app's sockets are in this home.)
        let folder = tempfile::tempdir_in("/var/tmp").unwrap();
        let listener = UnixListener::bind(folder.path().join("desktop.sock")).unwrap();
        std::thread::spawn(move || {
            for program in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    for _ in BufReader::new(&program).lines().map_while(Result::ok) {
                        let _ = writeln!(&program, "{}", json!({"type":"ok"}));
                    }
                });
            }
        });
        olo_xdg::experimental::set_otalk_enabled(true);
        let mut home = Self { folder, app, window: String::new() };
        // (This removes nothing. It tells the window's ID.)
        home.window = home.manage("unregister")["desktop"].as_str().unwrap().to_owned();
        home
    }

    fn otalk(&self) -> Command {
        let home = self.folder.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_otalk"));
        cmd.env_clear()
            .current_dir(home)
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", home)
            .env("TMPDIR", home)
            .env("OLO_SOCKET", home.join("desktop.sock"))
            .env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"))
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("OLO_REX_AGENTS_DIR", home.join("none"))
            .stdin(Stdio::null());
        cmd
    }

    fn manage(&self, command: &str) -> Value {
        let done = self.otalk().arg("--profile").arg(self.folder.path().join(".local/share/olo/otalk")).args([command, self.app]).output().unwrap();
        assert!(done.status.success(), "{command}: {}", String::from_utf8_lossy(&done.stderr));
        serde_json::from_slice(&done.stdout).unwrap()
    }

    fn entry(&self) -> Option<DesktopEntry> {
        let files = fs::read_dir(self.folder.path().join(".cache/olo/otalk/applications")).ok()?;
        let entries: Vec<_> = files.flatten().map(|file| file.path()).filter(|path| path.extension().is_some_and(|e| e == "desktop")).filter_map(|path| desktop_entry::parse_file(&path)).collect();
        desktop_entry::find_among(&entries, &self.window).cloned()
    }

    /// Opens the app as Deskbar does, in `language`, and waits until the
    /// desktop finds `name` for its window.
    fn open(&self, language: &str, name: &str) -> (Open, DesktopEntry) {
        let said = self.folder.path().join("said");
        let mut app = Open(self.otalk().args(["bundled", self.app]).env("OLO_LANGUAGE", language).stdout(Stdio::null()).stderr(File::create(&said).unwrap()).spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            // (This comes first. An app can leave its name and then close.)
            let closed = app.0.try_wait().unwrap().is_some();
            let found = self.entry();
            if let Some(entry) = found.as_ref().filter(|entry| entry.name == name) {
                return (app, entry.clone());
            }
            assert!(!closed && Instant::now() < deadline, "expected {name} for the window of {}, found {found:?}. The app said: {}", self.app, fs::read_to_string(&said).unwrap_or_default());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// An app that is closed however its test ends.
struct Open(Child);

impl Drop for Open {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The desktop knows a window only by its ID. The app leaves its name and
/// icon for that ID, adds nothing that a menu or Open With would offer, and
/// takes them away when it is removed.
#[test]
fn an_app_opened_from_the_menu_names_its_window_until_it_is_removed() {
    let home = Home::new("clatter");
    let (app, found) = home.open("en", "Clatter");
    assert_eq!(found.icon.as_deref(), Some("otalk-clatter"));
    assert!(found.no_display && found.exec.is_none() && found.mime_types.is_empty(), "a menu or Open With would offer it: {found:?}");
    assert!(!home.folder.path().join(".local/share/applications").exists(), "the app added a launcher");

    drop(app);
    home.manage("remove");
    assert_eq!(home.entry(), None, "the removed app left its name behind");
}

/// Activity's window has its title in the person's language. Deskbar and
/// Twitcher name it from the entry, which has the same words. After a
/// change of language it has the new ones the next time the app opens.
#[test]
fn activity_is_named_in_the_persons_language() {
    let home = Home::new("activity");
    for (language, name) in [("de", "Aktivität (otalk)"), ("en", "Activity (otalk)")] {
        home.open(language, name);
    }
}
