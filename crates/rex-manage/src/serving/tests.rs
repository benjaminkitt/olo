use super::*;
use std::{
    process::{Command, Stdio},
    sync::mpsc,
};
use test_invocation::Invocation;

#[path = "../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

/// Nothing here takes this long unless it never ends.
const GUARD: Duration = Duration::from_secs(60);

fn folder() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("rex-serving-").tempdir_in("/var/tmp").unwrap()
}

/// Two clients on one desktop, as two processes. The first is killed, so
/// nothing of its own gives the role back.
#[test]
fn a_second_client_is_refused_until_the_first_one_has_crashed() {
    const TEST: &str = "serving::tests::a_second_client_is_refused_until_the_first_one_has_crashed";
    let first = Invocation { marker: "OLO_REX_SERVING_TEST", test: TEST, args: &["--exact", TEST, "--nocapture"] };
    if first.is_child() {
        let _role = Role::take(Client::Standalone).unwrap().expect("nobody else has the role");
        println!("\nserving");
        let _ = io::stdin().read(&mut [0]);
        return;
    }
    let dir = folder();
    let path = dir.path().join("olo-rex-serving-wayland-5.lock");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env("XDG_RUNTIME_DIR", dir.path()).env("WAYLAND_DISPLAY", "wayland-5").stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = first.prepare(&mut command).spawn().unwrap();
    let mut said = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(said.any(|line| line.unwrap() == "serving"), "the first client should have the role");

    let standalone = Serving { client: Client::Standalone, pid: child.id() };
    assert_eq!(current_at(&path), Some(standalone));
    assert_eq!(Role::take_at(&path, Client::Otalk).unwrap().unwrap_err(), Some(standalone), "two clients would run");

    child.kill().unwrap();
    child.wait().unwrap();
    let role = Role::take_at(&path, Client::Otalk).unwrap().expect("a crash should free the role at once");
    assert_eq!(current_at(&path), Some(Serving { client: Client::Otalk, pid: std::process::id() }));
    drop(role);
    assert_eq!(current_at(&path), None, "the file names a client that runs no longer");
}

/// Deskbar or the palette can ask which client runs just as one starts.
#[test]
fn a_program_that_only_looks_doesnt_keep_a_client_from_starting() {
    let dir = folder();
    let path = dir.path().join("olo-rex-serving-wayland-5.lock");
    let looks = open_lock(&path).unwrap();
    looks.lock_shared().unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        drop(looks);
    });
    assert!(Role::take_at(&path, Client::Otalk).unwrap().is_ok());
}

#[test]
fn a_socket_somebody_answers_is_never_taken_away() {
    let dir = folder();
    let path = dir.path().join("rex.sock");
    // A client from before the lock has the name alone.
    let older = UnixListener::bind(&path).unwrap();
    assert!(listen(&path, false).unwrap().is_none());
    let (took, taken) = mpsc::channel();
    let waiting = path.clone();
    std::thread::spawn(move || took.send(listen(&waiting, true)));
    let asked_once = older.accept().unwrap();
    let waits = older.accept().unwrap();
    assert!(taken.try_recv().is_err(), "the second client didn’t wait");
    drop((older, asked_once, waits));

    let (listener, lock) = taken.recv_timeout(GUARD).expect("the second client should take over").unwrap().unwrap();
    assert!(listen(&path, false).unwrap().is_none());
    let _asks = UnixStream::connect(&path).unwrap();
    listener.accept().unwrap();
    // As a crash leaves it: nobody answers, and the file is still there.
    drop((listener, lock));
    assert!(path.exists() && UnixStream::connect(&path).is_err());
    let (listener, _lock) = listen(&path, false).unwrap().expect("nobody has this name");
    let _asks = UnixStream::connect(&path).unwrap();
    listener.accept().unwrap();

    let note = dir.path().join("note");
    fs::write(&note, "mine").unwrap();
    assert!(listen(&note, false).is_err());
    assert_eq!(fs::read_to_string(&note).unwrap(), "mine");
}

/// Both clients can be running when Olo is upgraded, and both run
/// themselves again. The next Open Rex still starts the person's own choice.
#[test]
fn an_upgrade_doesnt_change_which_client_was_used_last() {
    let dir = folder();
    let path = dir.path().join("rex/last-client");
    assert_eq!(last_used_at(&path), None);
    // (The first start of this version is an upgrade too.)
    for (client, again, last) in
        [(Client::Standalone, true, Client::Standalone), (Client::Otalk, true, Client::Standalone), (Client::Otalk, false, Client::Otalk), (Client::Standalone, true, Client::Otalk)]
    {
        note_start_at(&path, client, again).unwrap();
        assert_eq!(last_used_at(&path), Some(last));
    }
}
