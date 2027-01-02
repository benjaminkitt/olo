//! The person takes control of an agent's screen in the OTalk Rex client. It
//! runs as `olo-otalk`, the program of every OTalk app. The agent uses the
//! `olo-screen` built from this tree.

use std::{
    io::{BufRead as _, BufReader, Read as _},
    os::unix::process::CommandExt as _,
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use olo_screen_pane::screens;

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

/// Set for the copy of this test program that stands in for the client.
const CLIENT: &str = "OLO_TEST_TAKES_CONTROL";

/// A process that ends with the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn olo_screen(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_olo-screen"));
    cmd.args(args).env_clear().env("PATH", "/usr/bin:/bin").env("HOME", root).env("XDG_RUNTIME_DIR", root).stdin(Stdio::null());
    cmd.output().unwrap()
}

#[test]
fn an_agent_waits_while_the_otalk_client_has_its_screen() {
    if std::env::var_os(CLIENT).is_some() {
        let _control = screens::try_acquire_control("qa").unwrap();
        println!("\nin control");
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        return;
    }
    let folder = test_dir::with_limit("take-control-", 107 - "/olo-screens/qa.sock".len());
    let root = folder.path();
    let dir = root.join("olo-screens");
    std::fs::create_dir(&dir).unwrap();

    // A running screen, as far as these commands look: its session's
    // process and its record.
    let mut session = Running(Command::new("/bin/sleep").arg0("olo-session").arg("600").env_clear().env("OLO_SCREEN", "qa").env("XDG_RUNTIME_DIR", root).process_group(0).spawn().unwrap());
    let pid = session.0.id() as i32;
    let until = Instant::now() + Duration::from_secs(30);
    while !screens::is_screen_session_alive_in(&dir, pid, "qa", None) {
        assert!(Instant::now() < until, "the screen's session did not appear");
        std::thread::sleep(Duration::from_millis(5));
    }
    let record = serde_json::json!({"name":"qa", "wayland_display":"wayland-qa", "olo_socket":dir.join("qa.sock"), "pid":pid,
        "width":1280, "height":800, "scale":1.0, "sound":false, "started":1});
    std::fs::write(dir.join("qa.json"), record.to_string()).unwrap();

    let (this, otalk) = (std::env::current_exe().unwrap(), root.join("olo-otalk"));
    std::fs::hard_link(&this, &otalk).or_else(|_| std::fs::copy(&this, &otalk).map(drop)).unwrap();
    let mut client = Running(
        Command::new(otalk)
            .args(["--exact", "an_agent_waits_while_the_otalk_client_has_its_screen", "--nocapture"])
            .env(CLIENT, "1")
            .env("HOME", root)
            .env("XDG_RUNTIME_DIR", root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut said = BufReader::new(client.0.stdout.take().unwrap()).lines().map_while(Result::ok);
    assert!(said.any(|line| line == "in control"), "the client couldn't take control");

    let wait = olo_screen(root, &["wait", "qa", "--free", "--timeout", "0"]);
    assert!(!wait.status.success() && String::from_utf8_lossy(&wait.stderr).contains("still controlling screen qa"), "{wait:?}");
    // The refusal tells the agent how to wait.
    let stop = olo_screen(root, &["stop", "qa"]);
    assert!(!stop.status.success() && String::from_utf8_lossy(&stop.stderr).contains(&screens::controlled_answer("qa")), "{stop:?}");
    assert!(session.0.try_wait().unwrap().is_none(), "the screen was stopped while the person had it");

    // The client crashes. What it leaves behind keeps nobody waiting.
    drop(client);
    assert!(dir.join("qa.control").exists());
    let wait = olo_screen(root, &["wait", "qa", "--free", "--timeout", "0"]);
    assert!(wait.status.success(), "{wait:?}");
}
