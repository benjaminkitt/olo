//! A click on Deskbar's Rex widget runs `olo-rex-glance` again, with the
//! words the widget gave (`Glance::open`) or with none, and the program
//! opens the Rex client. Here it runs in a folder of its own beside a
//! stand-in for each client, with nothing of this session's environment.
//! No click can reach the person's desktop or this computer's Rex server.

#[path = "../../../tools/dev/test_dir.rs"]
#[allow(dead_code)] // (Shared: each test uses some of it.)
mod test_dir;

use std::{
    fs,
    io::{BufRead as _, BufReader, Write as _},
    os::unix::{fs::PermissionsExt as _, net::UnixListener},
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use olo_protocol::{Reply, Request, Settings};

/// Writes down its own name and the words it was started with.
const STAND_IN: &str = r#"#!/bin/sh
printf '%s\n' "${0##*/}" "$@" > "$HOME/starting"
exec /bin/mv "$HOME/starting" "$HOME/started"
"#;

/// A desktop with OTalk on or off and some of the two clients.
struct Desktop(PathBuf);

impl Desktop {
    fn new(root: PathBuf, otalk: bool, clients: &[&str]) -> Self {
        for dir in ["bin", "home", "run", "data/olo/otalk/rex"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        // (A program of Olo's looks for the others beside itself first.)
        fs::copy(env!("CARGO_BIN_EXE_olo-rex-glance"), root.join("bin/olo-rex-glance")).unwrap();
        for client in clients {
            let path = root.join("bin").join(client);
            fs::write(&path, STAND_IN).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(root.join("data/olo/otalk/rex/active.json"), r#"{"installed":true,"enabled":true}"#).unwrap();

        let app_server = UnixListener::bind(root.join("desktop")).unwrap();
        let settings = Reply::Settings { settings: Settings { otalk_enabled: Some(otalk), ..Default::default() } };
        thread::spawn(move || {
            for client in app_server.incoming() {
                let mut client = BufReader::new(client.unwrap());
                let mut asked = String::new();
                client.read_line(&mut asked).unwrap();
                assert_eq!(serde_json::from_str::<Request>(&asked).unwrap(), Request::GetSettings);
                writeln!(client.get_mut(), "{}", serde_json::to_string(&settings).unwrap()).unwrap();
            }
        });
        Self(root)
    }

    fn run(&self, words: &[&str]) {
        let Self(root) = self;
        let status = Command::new(root.join("bin/olo-rex-glance"))
            .args(words)
            .env_clear()
            .env("PATH", root.join("bin"))
            .env("HOME", root.join("home"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env(olo_protocol::SOCKET_ENV, root.join("desktop"))
            .status()
            .unwrap();
        assert!(status.success(), "{words:?}: {status}");
    }

    /// The client that a click with `words` starts, and the words it gets.
    fn click(&self, words: &[&str]) -> Vec<String> {
        self.run(words);
        let started = self.0.join("home/started");
        let end = Instant::now() + Duration::from_secs(20);
        while !started.exists() {
            assert!(Instant::now() < end, "a click with {words:?} started no client");
            thread::sleep(Duration::from_millis(10));
        }
        let text = fs::read_to_string(&started).unwrap();
        fs::remove_file(started).unwrap();
        text.lines().map(str::to_owned).collect()
    }
}

#[test]
fn a_click_opens_the_client_this_desktop_uses_at_the_pane_it_names() {
    let scratch = test_dir::with_limit("glance-", 107 - "/standalone/desktop".len());
    let pane = ["--focus-block", "local", "s1", "b2"];

    let standalone = Desktop::new(scratch.path().join("standalone"), false, &["olo-rex", "olo-otalk"]);
    assert_eq!(standalone.click(&pane), [&["olo-rex"][..], &pane].concat());

    // OTalk's client has to do on its own.
    let otalk = Desktop::new(scratch.path().join("otalk"), true, &["olo-otalk"]);
    let opened = otalk.click(&pane);
    assert_eq!(opened[..3], ["olo-otalk", "open", "rex"]);
    assert!(opened[3].contains("s1") && opened[3].contains("b2"), "{opened:?}");
    // The server is offline, or nothing is published yet: “Click to open Rex”.
    assert_eq!(otalk.click(&[])[0], "olo-otalk");

    // Deskbar starts the provider itself this way, and that opens nothing.
    otalk.run(&["--glance"]);
    assert!(!otalk.0.join("home/started").exists());
}
