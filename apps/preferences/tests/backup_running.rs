//! A backup restored while the desktop runs, by the programs a person has:
//! `olo-preferences --import` beside a headless app_server, which writes its
//! settings again when it gets the backup's, and is started once more after
//! that.

#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[allow(dead_code)] // (Only the folder with a short name is used.)
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_live.rs"]
mod test_live;

use std::{
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_protocol::{Client, Reply, Request};

/// The longest the test waits, all its waits together, before it is called
/// broken.
const HANG: Duration = Duration::from_secs(75);

/// Settings with a command shortcut in them, recorded on a German keyboard.
const OLD: &str = r#"{"keyboard":{"layout":"de","layout_from_computer":false,"commands":[{"name":"Old one","command":"touch /some/file","keys":["Ctrl+Alt+Semicolon"]}]}}"#;

/// app_server's program. None, and that is said: it isn't there.
fn app_server() -> Option<PathBuf> {
    let app_server = test_live::sibling(Path::new(env!("CARGO_BIN_EXE_olo-preferences")), "olo-app-server");
    if !app_server.is_file() {
        println!("not tried: {} is missing. run tools/dev/test-changed for this module", app_server.display());
        return None;
    }
    Some(app_server)
}

/// Command shortcuts that are only in a backup's settings. The running
/// app_server wrote the settings again without them, and at the next start
/// there were none.
#[test]
#[ignore = "live: a backup imported beside a running app_server, with app_server built"]
fn commands_in_a_backups_settings_outlive_the_running_desktop() {
    let Some(app_server) = app_server() else { return };
    let deadline = Instant::now() + HANG;
    // (Leave space for the socket names under the 107 byte Linux limit.)
    let dir = test_dir::with_limit("pb.", 78);
    let [theirs, ours] = ["theirs", "ours"].map(|name| Home::new(dir.path().join(name), deadline));
    std::fs::write(theirs.settings(), OLD).unwrap();
    let backup = dir.path().join("b.olo-backup");
    theirs.preferences("--export", &backup, &[]);

    let desktop = Desktop::start(&app_server, &ours);
    // SetSettings answers when the desktop has the new settings. Its
    // writer can still be replacing the backup's copy on disk.
    let (changed, changes) = mpsc::channel();
    let _watch = olo_kit::watch::watch([ours.settings()], move |_| {
        let _ = changed.send(());
    })
    .expect("watch the private desktop's settings");
    let said = ours.preferences("--import", &backup, &[]);
    assert!(said.contains("imported 1 file,"), "{said}");
    assert_eq!(ours.running_commands(), ["Old one: touch /some/file: Ctrl+Alt+BracketLeft"]);
    let settings = loop {
        let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(ours.settings()).unwrap()).unwrap();
        if settings["keyboard"].get("commands").is_none() || changes.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_err() {
            break settings;
        }
    };
    assert_eq!((&settings["keyboard"]["layout"], settings["keyboard"].get("commands")), (&"de".into(), None), "app_server didn't write the backup's settings again");
    drop(desktop);

    // (Ö, which has the place of ; there, and is called [ on that keyboard.)
    assert_eq!(ours.commands(&app_server), ["Old one: touch /some/file: Ctrl+Alt+BracketLeft"]);
}

/// A backup can restore the command list on its own. The running
/// desktop used to keep the old shortcuts until the next sign-in.
#[test]
#[ignore = "live: command shortcuts imported beside a running app_server, with app_server built"]
fn importing_only_commands_updates_the_running_desktop() {
    let Some(app_server) = app_server() else { return };
    let deadline = Instant::now() + HANG;
    let dir = test_dir::with_limit("pb.", 78);
    let [theirs, ours] = ["theirs", "ours"].map(|name| Home::new(dir.path().join(name), deadline));
    let list = ours.settings().with_file_name("commands.json");
    let old = r#"[{"name":"Before","command":"true","keys":["Ctrl+Alt+F7"],"recorded_on":[]}]"#;
    let restored = r#"[{"name":"After","command":"true","keys":["Ctrl+Alt+F9"],"recorded_on":[],"category":"book"}]"#;
    std::fs::write(&list, old).unwrap();
    std::fs::write(theirs.settings().with_file_name("commands.json"), restored).unwrap();
    let backup = dir.path().join("commands.olo-backup");
    theirs.preferences("--export", &backup, &[]);
    let _desktop = Desktop::start(&app_server, &ours);
    assert_eq!(ours.running_commands(), ["Before: true: Ctrl+Alt+F7"]);
    ours.preferences("--import", &backup, &[]);
    assert_eq!(ours.running_commands(), ["After: true: Ctrl+Alt+F9"]);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(list).unwrap()).unwrap();
    assert_eq!(saved[0]["category"], "book");
}

/// Commands in the settings are no longer used once there is a
/// `commands.json`. A backup of both, of which only the settings are imported,
/// with no desktop up, and one of the settings alone brought them back all the
/// same: at the next start they were there, or took the place of others. An
/// undo backup has both as they were.
#[test]
#[ignore = "live: backups imported before app_server starts, with app_server built"]
fn commands_that_a_backup_left_out_stay_out() {
    let Some(app_server) = app_server() else { return };
    let dir = test_dir::with_limit("pb.", 78);
    let deadline = Instant::now() + HANG;
    let theirs = Home::new(dir.path().join("theirs"), deadline);
    std::fs::write(theirs.settings(), OLD).unwrap();
    std::fs::write(theirs.settings().with_file_name("commands.json"), r#"[{"name":"Its own","command":"true","keys":["Ctrl+Alt+F9"],"recorded_on":[]}]"#).unwrap();
    let alone: &[&str] = &["--only", "Desktop (Preferences)"];
    let [both, settings] = ["both", "settings"].map(|name| dir.path().join(name).with_extension("olo-backup"));
    theirs.preferences("--export", &both, &[]);
    theirs.preferences("--export", &settings, alone);
    let said = theirs.preferences("--import", &both, &[]);
    let undo = PathBuf::from(said.lines().find_map(|line| line.strip_prefix("the settings as they were: ")).unwrap());
    for (name, backup, imported, here) in [("a", &both, alone, false), ("b", &undo, alone, false), ("c", &settings, &[], true)] {
        let ours = Home::new(dir.path().join(name), deadline);
        if here {
            std::fs::write(ours.settings().with_file_name("commands.json"), r#"[{"name":"Here","command":"true","keys":["Ctrl+Alt+F7"],"recorded_on":[]}]"#).unwrap();
        }
        ours.preferences("--import", backup, imported);
        let expected: &[&str] = if here { &["Here: true: Ctrl+Alt+F7"] } else { &[] };
        assert_eq!(ours.commands(&app_server), expected, "{}, imported {imported:?}", backup.display());
    }
}

/// Somebody's home folder, with nothing of the person's, for as long as the
/// test may take.
struct Home(PathBuf, Instant);

impl Home {
    fn new(home: PathBuf, deadline: Instant) -> Home {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::create_dir_all(home.join(".config/olo")).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(home.join("r")).unwrap();
        Home(home, deadline)
    }

    fn settings(&self) -> PathBuf {
        self.0.join(".config/olo/app_server.json")
    }

    fn socket(&self) -> PathBuf {
        self.0.join("r/olo-wayland-1.sock")
    }

    /// `program` in this home, with no bus and no sound.
    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.0)
            .env("TMPDIR", self.0.join("r"))
            .env("XDG_RUNTIME_DIR", self.0.join("r"))
            .env("XDG_CONFIG_HOME", self.0.join(".config"))
            .env("XDG_STATE_HOME", self.0.join(".local/state"))
            .env("XDG_DATA_HOME", self.0.join(".local/share"))
            .env("XDG_CACHE_HOME", self.0.join(".cache"))
            .env("OLO_DATA", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"))
            .env("OLO_POOL_PORT", "0")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("PULSE_SERVER", "unix:/nonexistent");
        command
    }

    /// `olo-preferences FLAG FILE MORE`, and what it said.
    fn preferences(&self, flag: &str, file: &Path, more: &[&str]) -> String {
        // (Into files, which take whatever it says while it is waited for.)
        let [out, err] = ["out", "err"].map(|name| self.0.join(name));
        let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_olo-preferences")));
        command.arg(flag).arg(file).args(more).env("OLO_SOCKET", self.socket()).stdin(Stdio::null());
        command.stdout(std::fs::File::create(&out).unwrap()).stderr(std::fs::File::create(&err).unwrap());
        let status = test_child::wait(&mut command.spawn().unwrap(), self.1);
        assert!(status.success(), "{flag}: {}", std::fs::read_to_string(err).unwrap());
        std::fs::read_to_string(out).unwrap()
    }

    /// The command shortcuts that app_server has as it starts here: name,
    /// program and keys.
    fn commands(&self, app_server: &Path) -> Vec<String> {
        let _desktop = Desktop::start(app_server, self);
        self.running_commands()
    }

    fn running_commands(&self) -> Vec<String> {
        let client = Client::connect_to(&self.socket()).unwrap();
        let Reply::Commands { commands } = client.answers_within(self.1.saturating_duration_since(Instant::now())).request(&Request::Commands).unwrap() else { panic!("no commands") };
        commands.iter().map(|c| format!("{}: {}: {}", c.name, c.command, c.keys.join(", "))).collect()
    }
}

/// app_server in a home, drawing in software. Ended and waited for when it is
/// dropped.
struct Desktop {
    child: Child,
    reader: Option<std::thread::JoinHandle<()>>,
    deadline: Instant,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = self.child.kill();
        test_child::wait(&mut self.child, self.deadline);
        let _ = self.reader.take().unwrap().join();
    }
}

impl Desktop {
    fn start(program: &Path, home: &Home) -> Desktop {
        let deadline = home.1;
        let mut command = home.command(program);
        command
            .args(["--headless", "1280x800"])
            .env("OLO_REALTIME", "0")
            .env("RUST_LOG", "info")
            .env("OLO_HEADLESS_RENDERER", "software")
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("GALLIUM_DRIVER", "llvmpipe")
            .env("LP_NUM_THREADS", "2")
            .env("MESA_SHADER_CACHE_DISABLE", "true")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(home.0.join("app_server.log")).unwrap());
        if let Some(mesa) = ["/usr/share/glvnd/egl_vendor.d/50_mesa.json", "/etc/glvnd/egl_vendor.d/50_mesa.json"].into_iter().find(|p| Path::new(p).is_file()) {
            command.env("__EGL_VENDOR_LIBRARY_FILENAMES", mesa);
        }
        let mut child = command.spawn().expect("app_server starts");
        let out = child.stdout.take().unwrap();
        let (ready, listening) = mpsc::sync_channel(1);
        // (Its output read to the end, so that it never waits to write.)
        let reader = std::thread::spawn(move || {
            let mut ready = Some(ready);
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if line.contains("IPC listening")
                    && let Some(ready) = ready.take()
                {
                    let _ = ready.send(());
                }
            }
        });
        let desktop = Desktop { child, reader: Some(reader), deadline };
        listening.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the hang guard ended the wait for app_server's socket");
        desktop
    }
}
