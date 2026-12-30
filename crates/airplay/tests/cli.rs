//! `olo-airplay`'s pairing and playing commands, run as a person runs
//! them, against a receiver of the test's own on the loopback (`--at`):
//! never the network, never a real receiver. Its pairings go to a folder
//! of the test's own.

use std::{
    io::{BufRead as _, BufReader, Read as _},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use olo_airplay::{cast, pairing::fake, play};

mod desk;
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

/// Most fixtures pass the film's path in an array of UTF-8 strings.
fn own_dir() -> tempfile::TempDir {
    let dir = test_dir::new("olo-airplay-cli-");
    if dir.path().to_str().is_some() { dir } else { test_dir::create("/var/tmp".as_ref(), "olo-airplay-cli-", 6) }
}

#[test]
fn playing_status_leaves_a_link_and_the_last_good_record_alone() {
    use olo_protocol::airplay::{Playing, path_of};
    use std::os::unix::{ffi::OsStringExt as _, fs::symlink};
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let invocation = test_invocation::Invocation { marker: "OLO_TEST_PLAYING_STATUS", test, args: &["--exact", test, "--nocapture"] };
    if !invocation.is_child() {
        let dir = own_dir();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear().current_dir(dir.path()).env("OLO_AIRPLAY_DIR", dir.path());
        let mut child = invocation.prepare(&mut command).spawn().unwrap();
        assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(5)).success());
        assert!(dir.path().join("checked").exists());
        return;
    }
    let pid = std::process::id();
    let path = path_of(pid);
    assert_eq!(path.parent().unwrap(), std::env::current_dir().unwrap());
    let mut play: Playing = serde_json::from_value(serde_json::json!({"pid":pid, "receiver":"Room", "title":"Film", "state":"playing", "started":1})).unwrap();
    std::fs::write("notes", b"kept").unwrap();
    symlink("notes", path.with_extension("new")).unwrap();
    play.write().unwrap();
    assert_eq!(std::fs::read("notes").unwrap(), b"kept");
    std::fs::remove_file(path.with_extension("new")).unwrap();
    let fifo = std::ffi::CString::new(path.with_extension("new").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the terminated path belongs to this test's private folder.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    play.state = "paused".into();
    play.write().unwrap();
    let good = std::fs::read(&path).unwrap();
    assert_eq!(serde_json::from_slice::<Playing>(&good).unwrap(), play);
    play.path = Some(std::ffi::OsString::from_vec(vec![0xff]).into());
    assert!(play.write().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), good);
    olo_protocol::airplay::unpublish(pid, play.started + 1);
    assert!(path.exists());
    olo_protocol::airplay::unpublish(pid, play.started);
    assert!(!path.exists());
    std::fs::write("checked", []).unwrap();
}

#[test]
fn playing_status_failure_does_not_leave_an_unlisted_film_playing() {
    let dir = own_dir();
    let blocked = dir.path().join("status");
    std::fs::write(&blocked, b"kept").unwrap();
    let tv = Arc::new(Mutex::new(cast::fake::Tv { film: Duration::from_secs(1), ..Default::default() }));
    let address = format!("cast:{}", cast::fake::serve(tv.clone()));
    let mut play = command(dir.path(), "")
        .env("OLO_AIRPLAY_DIR", &blocked)
        .args(["play", "Room", "https://example.invalid/film.mp4", "--at", &address, "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    test_child::wait(&mut play, Instant::now() + Duration::from_secs(12));
    let output = play.wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("\"state\":\"playing\"") && stdout.contains("\"state\":\"failed\""), "{stdout}");
    assert!(tv.lock().unwrap().asked.iter().any(|a| a.starts_with("STOP ")));
    assert_eq!(std::fs::read(blocked).unwrap(), b"kept");
}

#[test]
fn playing_status_failure_also_reports_a_refused_stop() {
    let dir = own_dir();
    let (tv, address, film) = older_film(dir.path());
    tv.lock().unwrap().refuse = Some("/stop");
    let blocked = dir.path().join("status");
    std::fs::write(&blocked, b"kept").unwrap();
    let mut play =
        command(dir.path(), "").env("OLO_AIRPLAY_DIR", blocked).args(["play", "Den"]).arg(film).args(["--at", &address, "--json"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    test_child::wait(&mut play, Instant::now() + Duration::from_secs(12));
    let output = play.wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["state"], "failed");
    let why = result["why"].as_str().unwrap();
    assert!(why.contains("status") && why.contains("stop") && why.contains("500"), "{why}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(why));
}

#[test]
fn playing_status_failure_ends_a_live_show_before_claiming_it_paused() {
    let dir = test_dir::with_limit("ap-status-", 107 - "/display".len());
    let state = dir.path();
    let socket = state.join("display");
    let _desk = desk::Desk::at(&socket, 130);
    let at = format!("cast:{}", cast::fake::serve(Arc::new(Mutex::new(cast::fake::Tv::default()))));
    let folder = state.join("status");
    let mut show = command(state, "")
        .env("WAYLAND_DISPLAY", &socket)
        .env("OLO_AIRPLAY_DIR", &folder)
        .args(["show", "Room", "--at", &at, "--encoder", "cpu", "--no-sound", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(show.stdout.take().unwrap()).lines();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in lines.by_ref() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let until = Instant::now() + Duration::from_secs(20);
    let next = || rx.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap_or_default();
    let first = next();
    let mut last = String::new();
    if first.contains("\"state\":\"showing\"") {
        std::fs::rename(&folder, state.join("prior")).unwrap();
        std::fs::write(&folder, b"kept").unwrap();
        // SAFETY: the command is our child and has not been reaped.
        assert_eq!(unsafe { libc::kill(show.id() as i32, libc::SIGUSR1) }, 0);
        last = next();
    }
    if !last.contains("\"state\":\"failed\"") {
        // Stop an older program that went on after the write failed.
        unsafe { libc::kill(show.id() as i32, libc::SIGTERM) };
    }
    let status = test_child::wait(&mut show, until);
    assert!(!status.success() && last.contains("\"state\":\"failed\""), "{first}\n{last}");
    assert_eq!(std::fs::read(folder).unwrap(), b"kept");
}

/// The command, with its pairings and its plays said in folders of the
/// test's own (never the person's: a film of theirs may be playing), and
/// these receivers and no others (`olo_airplay::RECEIVERS_ENV`).
fn command(state: &std::path::Path, receivers: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_olo-airplay"));
    command
        .env("XDG_STATE_HOME", state)
        .env("XDG_RUNTIME_DIR", state.join("run"))
        .env(olo_airplay::RECEIVERS_ENV, receivers)
        .env_remove("OLO_AIRPLAY_DIR")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("OLO_SOCKET");
    command
}

fn run(state: &std::path::Path, args: &[&str]) -> (bool, String) {
    run_among(state, "", args)
}

fn run_among(state: &std::path::Path, receivers: &str, args: &[&str]) -> (bool, String) {
    let out = command(state, receivers).args(args).output().expect("olo-airplay runs");
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

/// The command, playing a film that ends (`film`: how long it now goes on
/// for) once the command has said that it plays. One of a set length
/// would be over before a busy computer let the command say so.
fn played_through(state: &std::path::Path, receivers: &str, args: &[&str], film: impl Fn(Duration)) -> (bool, String) {
    film(cast::fake::HANG);
    let mut child = command(state, receivers).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("olo-airplay runs");
    let (mut out, mut err) = (BufReader::new(child.stdout.take().unwrap()), child.stderr.take().unwrap());
    // (Read beside it: the command waits on a pipe that's full.)
    let errors = std::thread::spawn(move || {
        let mut said = Vec::new();
        err.read_to_end(&mut said).unwrap();
        said
    });
    let mut said = String::new();
    while out.read_line(&mut said).unwrap() > 0 {
        if said.lines().last().is_some_and(|line| line.starts_with("Playing on ") || line.contains("\"state\":\"playing\"")) {
            film(Duration::ZERO);
        }
    }
    (child.wait().unwrap().success(), said + &String::from_utf8_lossy(&errors.join().unwrap()))
}

#[test]
fn a_typed_unpair_cannot_guess_between_saved_receivers_with_the_same_id() {
    let dir = own_dir();
    let state = dir.path();
    let folder = state.join("olo/airplay");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("pairings.json");
    let cast = serde_json::json!({"device_id":"abc123","name":"Studio","credentials":"","speaks":"cast"});
    for other in [serde_json::json!({"device_id":"ABC123","name":"Den","credentials":"aa:bb:cc:dd"}), serde_json::json!({"device_id":"ABC123","name":"Den","credentials":"","speaks":"cast"})] {
        let both = serde_json::json!([cast, other]).to_string();
        std::fs::write(&file, &both).unwrap();
        let (ok, said) = run(state, &["unpair", "AbC123"]);
        assert!(!ok, "{said}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), both);
        assert!(run(state, &["unpair", "Den"]).0);
        let left: Vec<olo_protocol::airplay::Written> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].name, "Studio");
        assert!(run(state, &["unpair", "ABC123"]).0);
    }
}

#[test]
fn paired_checked_listed_and_forgotten() {
    let dir = own_dir();
    let state = dir.path().to_owned();
    let tv = Arc::new(Mutex::new(fake::Receiver::new("4321")));
    let at = |tv: &Arc<Mutex<fake::Receiver>>| fake::serve(tv.clone()).to_string();

    // Nothing paired yet.
    assert_eq!(run(&state, &["paired"]), (true, "No receiver is paired with.\n".into()));
    let (ok, said) = run(&state, &["check", "Front Room", "--at", &at(&tv)]);
    assert!(!ok && said.contains("isn't paired with"), "{said}");

    // The wrong code: said, and nothing kept.
    let (ok, said) = run(&state, &["pair", "Front", "Room", "--code", "0000", "--at", &at(&tv)]);
    assert!(!ok && said.contains("that isn't the code it shows"), "{said}");
    assert!(tv.lock().unwrap().shown);
    assert_eq!(run(&state, &["paired"]).1, "No receiver is paired with.\n");

    // The code it shows.
    let (ok, said) = run(&state, &["pair", "Front Room", "--code", "4321", "--at", &at(&tv)]);
    assert!(ok && said == "Paired with Front Room.\n", "{said}");
    assert_eq!(tv.lock().unwrap().paired.len(), 1);
    assert!(String::from_utf8_lossy(&tv.lock().unwrap().paired[0].2).contains("Olo"));
    assert_eq!(run(&state, &["paired"]).1, "Front Room  (AA:BB:CC:DD:EE:FF)\n");
    // Kept where only the person reads it.
    use std::os::unix::fs::PermissionsExt as _;
    let kept = state.join("olo/airplay/pairings.json");
    assert_eq!(std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o600);

    // It knows us at a new connection, by what was kept.
    assert_eq!(run(&state, &["check", "front room", "--at", &at(&tv)]), (true, "front room knows this computer.\n".into()));

    // The receiver reset: what answers isn't what was paired with.
    tv.lock().unwrap().reset();
    let (ok, said) = run(&state, &["check", "Front Room", "--at", &at(&tv)]);
    assert!(!ok && said.contains("isn't the receiver that was paired with"), "{said}");

    // Forgotten here.
    let (ok, said) = run(&state, &["unpair", "front", "room"]);
    assert!(ok && said.starts_with("Forgotten here."), "{said}");
    assert_eq!(run(&state, &["paired"]).1, "No receiver is paired with.\n");
    assert!(!run(&state, &["unpair", "Front Room"]).0);

    // Nothing there to pair with; and no name given.
    let (ok, said) = run(&state, &["pair", "Gone", "--code", "1", "--at", "127.0.0.1:9"]);
    assert!(!ok && said.contains("couldn't be reached"), "{said}");
    assert!(!run(&state, &["pair"]).0);
}

/// A receiver with only the AirPlay from before AirPlay 2: listed as one,
/// paired with by the code it shows, a film played on it and stopped.
#[test]
fn an_older_airplay_is_listed_as_one_paired_with_and_played_on() {
    use olo_airplay::older::fake as old;
    let dir = own_dir();
    let state = dir.path().to_owned();
    let tv = Arc::new(Mutex::new(old::Tv::new("0451")));
    let at = old::serve(tv.clone());
    let receivers = format!("Front Room=127.0.0.1:9 0x4A7FDFD5,0x3C177FDE;Projector={at} 0x5A7FFFF7, 0xE");

    let (ok, said) = run_among(&state, &receivers, &["list"]);
    let ends = said.lines().map(|l| l.split("; ").skip(1).collect::<Vec<_>>().join("; ")).collect::<Vec<_>>();
    assert!(ok && ends[0].ends_with("pairs first") && !ends[0].contains("older") && ends[1].ends_with("an older AirPlay; pairs first"), "{said}");
    let listed: serde_json::Value = serde_json::from_str(&run_among(&state, &receivers, &["list", "--json"]).1).unwrap();
    assert_eq!((&listed[0]["older"], &listed[1]["older"]), (&false.into(), &true.into()));

    let (ok, said) = run_among(&state, &receivers, &["pair", "Projector", "--code", "1234"]);
    assert!(!ok && said.contains("that isn't the code it shows"), "{said}");
    let (ok, said) = run_among(&state, &receivers, &["pair", "Projector", "--code", "0451"]);
    assert!(ok && said.starts_with("Paired with Projector.\n") && said.contains("few seconds behind"), "{said}");
    assert_eq!(tv.lock().unwrap().paired.len(), 1);
    assert_eq!(run_among(&state, &receivers, &["check", "Projector"]), (true, "Projector knows this computer.\n".into()));

    let film = state.join("film.mp4");
    std::fs::write(&film, b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41 and the film").unwrap();
    tv.lock().unwrap().film = 90.0;
    let lasts = |more: Duration| tv.lock().unwrap().speed = if more.is_zero() { 1e6 } else { 1.0 };
    let (ok, said) = played_through(&state, &receivers, &["play", "Projector", film.to_str().unwrap()], lasts);
    assert!(ok && said.contains("Playing on Projector") && said.contains("(it is 1:30 long).\nIt played to its end.\n"), "{said}");
    assert_eq!(tv.lock().unwrap().fetched.len(), 1);
}

/// Receivers from before AirPlay 2 found by their address, or by a name
/// that another has too. One paired with again by its address is the one
/// that's kept, by its key. What's kept for one that kept its key to
/// itself doesn't go to another of its name, which it couldn't be told
/// from, and a play on it by an address says that address.
#[test]
fn older_receivers_told_apart() {
    use olo_airplay::older::fake as old;
    let dir = own_dir();
    let state = dir.path();
    let kept = state.join("olo/airplay/pairings.json");
    let ids = || -> Vec<String> {
        let all: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
        all.as_array().unwrap().iter().map(|k| k["device_id"].as_str().unwrap().to_owned()).collect()
    };
    // (One of a test's own announces an id made of its name. Kept by
    // another, what's kept is for another of its name.)
    let there = |at: std::net::SocketAddr| format!("Den={at} 0x5A7FFFF7,0xE");
    let of_another = || std::fs::write(&kept, std::fs::read_to_string(&kept).unwrap().replace(&ids()[0], "0A:0B")).unwrap();
    let tvs = [(); 2].map(|()| Arc::new(Mutex::new(old::Tv::new("0451"))));
    let at = tvs.each_ref().map(|tv| old::serve(tv.clone()));
    let older = at.map(|at| format!("older:{at}"));

    let (ok, said) = run_among(state, &there(at[0]), &["pair", "Den", "--code", "0451"]);
    assert!(ok, "{said}");
    let first = ids();
    assert!(first.len() == 1 && !first[0].is_empty(), "{first:?}");
    assert!(run(state, &["pair", "Den", "--code", "0451", "--at", &older[0]]).0);
    assert_eq!(ids(), first);
    assert_eq!(run(state, &["check", "Den", "--at", &older[0]]), (true, "Den knows this computer.\n".into()));
    // It gave its key, so another of its name is asked, and found out.
    of_another();
    let (ok, said) = run_among(state, &there(at[1]), &["check", "Den"]);
    assert!(!ok && said.contains("isn't the receiver that was paired with"), "{said}");

    std::fs::remove_file(&kept).unwrap();
    tvs[0].lock().unwrap().gives_its_key = false;
    let (ok, said) = run_among(state, &there(at[0]), &["pair", "Den", "--code", "0451"]);
    assert!(ok && said.contains("It gave no key of its own"), "{said}");
    assert!(run_among(state, &there(at[0]), &["check", "Den"]).0);
    of_another();
    tvs[1].lock().unwrap().asked.clear();
    let (ok, said) = run_among(state, &there(at[1]), &["check", "Den"]);
    assert!(!ok && said.contains("Den didn't answer") && tvs[1].lock().unwrap().asked.is_empty(), "{said}");

    let mut play = command(state, "").args(["play", "Den", "http://127.0.0.1:9/film.mp4", "--at", &older[0]]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    // (Nothing is there to fetch: its film begins when the test says.)
    let id = play.id();
    let playing = || -> serde_json::Value { serde_json::from_str(&run(state, &["playing", "--json"]).1).unwrap_or_default() };
    cast::fake::until("it says that it plays", || {
        tvs[0].lock().unwrap().begin();
        playing().as_array().is_some_and(|all| all.iter().any(|p| p["pid"] == id))
    });
    assert_eq!(playing()[0]["receiver_id"], older[0].as_str());
    assert!(run(state, &["stop", "--pid", &id.to_string()]).0);
    assert!(play.wait().unwrap().success());
}

/// A film played from the command line: paired with, asked, fetched by
/// the receiver, said as it goes (in words and as JSON), and stopped
/// there when the command is told to end.
#[test]
fn a_film_played_and_one_stopped() {
    let dir = own_dir();
    let state = dir.path().to_owned();
    let mut bytes = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41".to_vec();
    bytes.extend((0..30_000u32).map(|i| (i % 249) as u8));
    let film = state.join("A film.mp4");
    std::fs::write(&film, &bytes).unwrap();
    let film = film.to_str().unwrap();

    let pairing = Arc::new(Mutex::new(fake::Receiver::new("4321")));
    let (ok, said) = run(&state, &["pair", "Front Room", "--code", "4321", "--at", &fake::serve(pairing.clone()).to_string()]);
    assert!(ok, "{said}");
    let tv = Arc::new(Mutex::new(play::fake::Tv::new(pairing)));
    let at = |tv: &Arc<Mutex<play::fake::Tv>>| play::fake::serve(tv.clone()).to_string();

    // In words.
    let lasts = |long| tv.lock().unwrap().film = long;
    let (ok, said) = played_through(&state, "", &["play", "front", "room", film, "--at", &at(&tv)], lasts);
    assert!(ok && said.contains("Playing on front room") && said.ends_with(" (it is 10:00 long).\nIt played to its end.\n"), "{said}");
    assert!(tv.lock().unwrap().fetched == bytes && tv.lock().unwrap().sender.starts_with("Olo"));
    assert_eq!(tv.lock().unwrap().asked.last().map(String::as_str), Some("TEARDOWN"));

    // As JSON, from a place, with each step said beside it.
    tv.lock().unwrap().asked.clear();
    let (ok, said) = played_through(&state, "", &["play", "Front Room", film, "--from", "1:30", "--json", "--trace", "--at", &at(&tv)], lasts);
    assert!(ok, "{said}");
    let lines: Vec<serde_json::Value> = said.lines().filter(|l| l.starts_with('{')).map(|l| serde_json::from_str(l).unwrap()).collect();
    let states: Vec<&str> = lines.iter().map(|l| l["state"].as_str().unwrap()).filter(|s| *s != "loading").collect();
    assert_eq!(states, ["playing", "ended"], "{said}");
    assert_eq!((lines.iter().find(|l| l["state"] == "playing").unwrap()["duration"].as_f64(), tv.lock().unwrap().from), (Some(600.0), 90.0));
    assert!(said.contains("  SETUP: 200") && said.contains("  insertPlayQueueItem: 200") && said.contains("  it says: "), "{said}");
    // (What the trace says doesn't say where the film is.)
    assert!(!said.contains("/film.mp4"), "{said}");

    // Not paired with; not a film; no film named.
    let (ok, said) = run(&state, &["play", "Den", film, "--at", "127.0.0.1:9"]);
    assert!(!ok && said.contains("Den isn't paired with"), "{said}");
    std::fs::write(state.join("film.mkv"), [0x1a, 0x45, 0xdf, 0xa3, 1, 2, 3, 4]).unwrap();
    let (ok, said) = run(&state, &["play", "Front Room", state.join("film.mkv").to_str().unwrap(), "--at", "127.0.0.1:9"]);
    assert!(!ok && said.contains("Matroska"), "{said}");
    let (ok, said) = run(&state, &["play", "Front Room", state.join("no such film.mp4").to_str().unwrap(), "--at", "127.0.0.1:9"]);
    assert!(!ok && said.contains("No such file"), "{said}");
    assert!(!run(&state, &["play", "Front Room"]).0);
    assert!(!run(&state, &["play", "Front Room", film, "--from", "later", "--at", "127.0.0.1:9"]).0);

    // Nothing is playing now, and nothing is left saying one is.
    assert_eq!(run(&state, &["playing"]), (true, "Nothing is playing.\n".into()));
    assert_eq!(std::fs::read_dir(state.join("run/olo-state/airplay")).unwrap().count(), 0);
    assert!(!run(&state, &["stop"]).0 && !run(&state, &["pause", "Front Room"]).0);

    // A long one: said to be playing, paused and gone on with from
    // another command, and stopped by one. (Where it is moves on as it
    // plays: a minute is given.)
    tv.lock().unwrap().film = Duration::from_secs(120);
    tv.lock().unwrap().asked.clear();
    let mut child = command(&state, "").args(["play", "Front Room", film, "--from", "2:00", "--at", &at(&tv)]).stdout(Stdio::piped()).spawn().expect("olo-airplay runs");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut said = String::new();
    // (Read on until it has said this, this many times.)
    let mut until = |said: &mut String, what: &str, times: usize| {
        while said.matches(what).count() < times {
            assert!(out.read_line(said).unwrap() > 0, "it ended before saying {what:?}: {said}");
        }
    };
    until(&mut said, "Playing on Front Room, from 2:", 1);
    assert!(said.ends_with(" (it is 10:00 long).\n") && tv.lock().unwrap().from == 120.0, "{said}");
    let (ok, listed) = run(&state, &["playing"]);
    assert!(ok && listed.starts_with("A film.mp4 on Front Room: playing, 2:") && listed.ends_with(" of 10:00\n"), "{listed}");
    let (_, listed) = run(&state, &["playing", "--json"]);
    let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    assert_eq!((listed[0]["pid"].as_u64(), listed[0]["receiver"].as_str(), listed[0]["path"].as_str()), (Some(u64::from(child.id())), Some("Front Room"), Some(film)));
    assert_eq!(listed[0]["receiver_id"], "AA:BB:CC:DD:EE:FF");
    // (Another receiver's plays: none. This one's, by the start of its name.)
    assert!(!run(&state, &["pause", "Den"]).0);
    assert!(!run(&state, &["pause", "--pid", "1"]).0 && !run(&state, &["pause", "--pid", "that one"]).0);
    assert_eq!(run(&state, &["pause", "--pid", &child.id().to_string()]), (true, "Paused A film.mp4 on Front Room.\n".into()));
    until(&mut said, "Paused at 2:", 1);
    assert!(run(&state, &["playing"]).1.contains(": paused, 2:"));
    assert_eq!(run(&state, &["resume", "front"]), (true, "Going on with A film.mp4 on Front Room.\n".into()));
    until(&mut said, "Playing on Front Room, from 2:", 2);
    assert!(run(&state, &["playing"]).1.contains(": playing, 2:"));
    assert_eq!(run(&state, &["stop", "Front Room"]), (true, "Stopped A film.mp4 on Front Room.\n".into()));
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(rest.ends_with("Stopped.\n"), "{rest}");
    assert_eq!(tv.lock().unwrap().asked.last().map(String::as_str), Some("TEARDOWN"));
    assert_eq!(run(&state, &["playing"]).1, "Nothing is playing.\n");
}

/// As an app asks for it: the receivers a test's own in place of the
/// network's (one address for pairing, proving and playing, as a real
/// one has), the receiver named by its id with `--on`, a film whose name
/// has spaces.
#[test]
fn asked_as_an_apps_menu_asks() {
    let dir = own_dir();
    let state = dir.path().to_owned();
    let mut bytes = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41".to_vec();
    bytes.extend((0..20_000u32).map(|i| (i % 241) as u8));
    let film = state.join("A film of ours.mp4");
    std::fs::write(&film, &bytes).unwrap();
    let tv = Arc::new(Mutex::new(play::fake::Tv::new(Arc::new(Mutex::new(fake::Receiver::new("4321"))))));
    let receivers = format!("Front Room={};Den=127.0.0.1:9", play::fake::serve_many(tv.clone()));
    let run = |args: &[&str]| run_among(&state, &receivers, args);

    // Found without the network; paired, checked and listed as paired.
    let (ok, said) = run(&["list"]);
    assert!(ok && said.contains("Front Room  Apple TV") && said.contains("pairs first") && said.lines().count() == 2, "{said}");
    assert_eq!(run(&["pair", "front", "--code", "4321"]), (true, "Paired with Front Room.\n".into()));
    assert_eq!(run(&["check", "Front Room"]), (true, "Front Room knows this computer.\n".into()));
    assert!(run(&["list"]).1.contains("; paired"));
    let listed: serde_json::Value = serde_json::from_str(&run(&["list", "--json"]).1).unwrap();
    let id = listed.as_array().unwrap().iter().find(|r| r["name"] == "Front Room").unwrap()["device_id"].as_str().unwrap().to_owned();
    assert_eq!(run(&["paired"]).1, format!("Front Room  ({id})\n"));

    // Played as a menu asks: by its id, apart from the film.
    let (ok, said) = played_through(&state, &receivers, &["play", "--on", &id, film.to_str().unwrap()], |long| tv.lock().unwrap().film = long);
    assert!(ok && said.contains("Playing on Front Room") && said.ends_with(" (it is 10:00 long).\nIt played to its end.\n"), "{said}");
    assert!(tv.lock().unwrap().fetched == bytes);
    // One that isn't there, and one not paired with: said by its name.
    let (ok, said) = run(&["play", "--on", "Den", film.to_str().unwrap()]);
    assert!(!ok && said.contains("Den isn't paired with"), "{said}");
    let (ok, said) = run(&["play", "--on", "02:00:00:00:00:99", film.to_str().unwrap()]);
    assert!(!ok && said.contains("didn't answer"), "{said}");
    // Kept by its id, it's not what a menu named by that name.
    let (ok, said) = run(&["play", "--on", "Front Room", film.to_str().unwrap()]);
    assert!(!ok && said.contains(&format!("an AirPlay receiver of that name did: its id, {id}, names it")), "{said}");
    assert!(!run(&["play", "--on", &id]).0);
}

/// A Chromecast from the command line: found beside an AirPlay receiver
/// of the same name, added and forgotten without a code, played to by
/// its id whether it's added or not, and by its name once that says
/// which of the two is meant.
#[test]
fn a_chromecast() {
    let dir = own_dir();
    let state = dir.path().to_owned();
    // (WebM: a Chromecast plays it, and an AirPlay receiver doesn't.)
    let mut bytes = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\x82\x84webm".to_vec();
    bytes.extend((0..20_000u32).map(|i| (i % 239) as u8));
    let film = state.join("A film.webm");
    std::fs::write(&film, &bytes).unwrap();
    let film = film.to_str().unwrap();
    let tv = Arc::new(Mutex::new(cast::fake::Tv::default()));
    let at = cast::fake::serve(tv.clone());
    let receivers = format!("Den=127.0.0.1:9;Den=cast:{at}");
    let run_with = |receivers: &str, args: &[&str]| run_among(&state, receivers, args);
    let run = |args: &[&str]| run_with(&receivers, args);

    let (ok, said) = run(&["list"]);
    assert!(ok && said.contains("Den  Chromecast  video, screens, sound\n") && said.contains("Den  Apple TV"), "{said}");
    let listed: serde_json::Value = serde_json::from_str(&run(&["list", "--json"]).1).unwrap();
    let id = listed.as_array().unwrap().iter().find(|r| r["speaks"] == "cast").unwrap()["device_id"].as_str().unwrap().to_owned();
    // By its name alone it could be either; by its id, it's played to.
    let (ok, said) = run(&["play", "Den", film]);
    assert!(!ok && said.contains("say which by its id") && said.contains(&id), "{said}");
    let (ok, said) = played_through(&state, &receivers, &["play", &id, film, "--from", "1:30"], |long| tv.lock().unwrap().film = long);
    assert!(ok && said.contains("Playing on Den, from ") && said.contains(" (it is 10:00 long).\nIt played to its end.\n"), "{said}");
    assert_eq!(cast::fake::asked(&tv), ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
    {
        let tv = tv.lock().unwrap();
        assert!(tv.fetched == bytes && tv.kind == "video/webm" && tv.load["media"]["metadata"]["title"] == "A film.webm" && tv.load["currentTime"] == 90.0);
    }

    // Added, its name means it; the menus' list has it.
    let (ok, said) = run(&["pair", &id]);
    assert!(ok && said.starts_with("Added Den."), "{said}");
    assert_eq!(run(&["paired"]).1, format!("Den  (Chromecast, {id})\n"));
    assert!(run(&["list"]).1.contains("sound; added\n"));
    assert_eq!(run(&["check", "den"]), (true, "Den answers.\n".into()));
    let (ok, said) = run(&["play", "den", film, "--trace"]);
    assert!(ok && said.contains("LOAD") && !said.contains("/film.webm"), "{said}");
    // Kept both ways, its name is two: neither is forgotten by it, and
    // each is by its own id.
    let kept = state.join("olo/airplay/pairings.json");
    let mut both: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
    both.as_array_mut().unwrap().push(serde_json::json!({ "device_id": "AA:BB:CC:DD:EE:FF", "name": "Den", "credentials": "aa:bb:cc:dd" }));
    std::fs::write(&kept, both.to_string()).unwrap();
    let (ok, said) = run(&["unpair", "den"]);
    assert!(!ok && said.contains(&format!("say which by its id, {id} or AA:BB:CC:DD:EE:FF")), "{said}");
    assert_eq!(run(&["unpair", "cast:den"]), (true, "Forgotten here.\n".into()));
    assert_eq!(run(&["paired"]).1, "Den  (AA:BB:CC:DD:EE:FF)\n");

    // The AirPlay one kept, and only a Chromecast of that name there: it
    // isn't sent what's meant for the other, unless it's named itself.
    let only = format!("Den=cast:{at}");
    let (ok, said) = run_with(&only, &["play", "den", film]);
    assert!(!ok && said.contains("Den didn't answer") && said.contains("a Chromecast of that name did"), "{said}");
    // (Its goodbye to the command before may come after that has ended.)
    let _ = cast::fake::asked(&tv);
    assert!(!run_with(&only, &["show", "den"]).0 && tv.lock().unwrap().asked.is_empty());
    let id = said.split("its id, ").nth(1).unwrap().split(',').next().unwrap().to_owned();
    let (ok, said) = run_with(&only, &["play", &id, film]);
    assert!(ok, "{said}");
    assert!(run_with(&only, &["play", "cast:den", film]).0);
    // A menu has only those that are added.
    let _ = cast::fake::asked(&tv);
    let (ok, said) = run_with(&only, &["play", "--on", &id, film]);
    assert!(!ok && said.contains("Den isn't paired with") && tv.lock().unwrap().asked.is_empty(), "{said}");
    let (ok, said) = run_with(&only, &["pair", "den"]);
    assert!(ok && said.starts_with("Added Den."), "{said}");
    assert!(run_with(&only, &["play", "den", film]).0 && run_with(&only, &["play", "--on", &id, film]).0);
    assert!(run(&["unpair", &id]).0 && run(&["unpair", "den"]).0);
    assert_eq!(run(&["paired"]).1, "No receiver is paired with.\n");

    // Another whose name begins as what's asked for, where the one that's
    // kept didn't answer: it isn't sent what's meant for that one, till
    // it's named itself.
    let keep = |id: &str, name: &str, more: serde_json::Value| {
        let mut one = serde_json::json!({ "device_id": id, "name": name, "credentials": "" });
        one.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        std::fs::write(&kept, serde_json::json!([one]).to_string()).unwrap();
    };
    // Its own name given whole means it, though the one that's there
    // instead is kept too.
    let den = serde_json::json!({ "device_id": "", "name": "Den", "credentials": "", "speaks": "cast" });
    let upstairs = format!("Den Upstairs=cast:{at}");
    let there: serde_json::Value = serde_json::from_str(&run_with(&upstairs, &["list", "--json"]).1).unwrap();
    let both = serde_json::json!([den, { "device_id": there[0]["device_id"], "name": "Den Upstairs", "credentials": "", "speaks": "cast" }]);
    std::fs::write(&kept, both.to_string()).unwrap();
    let _ = cast::fake::asked(&tv);
    let (ok, said) = run_with(&upstairs, &["play", "den", film]);
    assert!(!ok && said.contains("Den didn't answer") && said.contains("a Chromecast called Den Upstairs did"), "{said}");
    assert!(!run_with(&upstairs, &["show", "Den"]).0 && tv.lock().unwrap().asked.is_empty());
    assert!(run_with(&upstairs, &["check", "den up"]).0);
    keep("0123", "Den Upstairs", serde_json::json!({ "speaks": "cast" }));
    let other = format!("Den Downstairs=cast:{at}");
    let _ = cast::fake::asked(&tv);
    let (ok, said) = run_with(&other, &["play", "den", film]);
    assert!(!ok && said.contains("Den Upstairs didn't answer") && said.contains("a Chromecast called Den Downstairs did"), "{said}");
    assert!(tv.lock().unwrap().asked.is_empty());
    assert!(run_with(&other, &["play", "den d", film]).0);
    // A Chromecast that says it has the id of an AirPlay receiver that's
    // kept: it isn't that one, though that one's keys are lost. It's an
    // AirPlay receiver still when the list is written again.
    let _ = cast::fake::asked(&tv);
    let study = |more: &str| format!(r#"[{{"device_id":"{id}","name":"Study"{more}}}]"#);
    for more in [r#","credentials":"aa:bb:cc:dd""#, r#","speaks":"airplay""#, r#","speaks":"airplay","credentials":"""#, ""] {
        std::fs::write(&kept, study(more)).unwrap();
        for _ in 0..2 {
            let (ok, said) = run_with(&only, &["play", "--on", &id, film]);
            assert!(!ok && said.contains("Study didn't answer"), "{more}: {said}");
            assert!(tv.lock().unwrap().asked.is_empty());
            assert!(run_with(&only, &["pair", "Attic", "--at", &format!("cast:{at}")]).0);
            assert_eq!(cast::fake::asked(&tv), ["CLOSE"]);
            assert!(run(&["paired"]).1.contains(&format!("Study  ({id})\n")), "{more}");
        }
    }
    // Where such a one is there itself, it's said what to do.
    std::fs::write(&kept, study("")).unwrap();
    let (ok, said) = run_with("Study=127.0.0.1:9", &["play", "Study", film]);
    assert!(!ok && said.contains("pair with it again"), "{said}");
    // Several added at once: all of them are.
    std::fs::remove_file(&kept).unwrap();
    std::thread::scope(|s| {
        for n in 0..8 {
            let (run, at) = (&run, format!("cast:{at}"));
            s.spawn(move || assert!(run(&["pair", &format!("Room {n}"), "--at", &at]).0));
        }
    });
    assert_eq!(run(&["paired"]).1.lines().count(), 8);

    // By where it is; and where none is.
    let (ok, said) = run(&["check", "Attic", "--at", &format!("cast:{at}")]);
    assert!(ok && said == "Attic answers.\n", "{said}");
    let (ok, said) = run(&["play", "Attic", film, "--at", "cast:127.0.0.1:9"]);
    assert!(!ok && said.contains("couldn't be reached"), "{said}");
}

/// A menu names the receiver it was made with, and what's meant for that
/// one goes to no other: not to one whose name begins as its does, is
/// spelled another way or is its id, one whose id its name is, nor another
/// of its name, though it's off, forgotten or kept by its id since, or in
/// a file that's lost some of what it said or can't be read.
#[test]
fn a_menus_receiver_is_that_one_or_none() {
    let dir = own_dir();
    let state = dir.path();
    let film = state.join("Film.mp4");
    std::fs::write(&film, b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41").unwrap();
    let film = film.to_str().unwrap();
    let tv = Arc::new(Mutex::new(cast::fake::Tv { film: Duration::ZERO, ..Default::default() }));
    let at = cast::fake::serve(tv.clone());
    let kept = state.join("olo/airplay/pairings.json");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    let id_of = |there: &str| serde_json::from_str::<serde_json::Value>(&run_among(state, there, &["list", "--json"]).1).unwrap()[0]["device_id"].as_str().unwrap().to_owned();
    let refused = |there: &str, args: &[&str], why: &str| {
        let (ok, said) = run_among(state, there, args);
        assert!(!ok && said.contains(why), "{args:?}: {said}");
        assert!(tv.lock().unwrap().asked.is_empty(), "{args:?}: it was asked");
    };

    let den = serde_json::json!({ "device_id": "", "name": "Den", "credentials": "", "speaks": "cast" });
    let bare = serde_json::json!({ "device_id": "", "name": "Den", "speaks": "cast" });
    for name in ["Den Upstairs", "den"] {
        let there = format!("{name}=cast:{at}");
        let other = serde_json::json!({ "device_id": id_of(&there), "name": name, "credentials": "", "speaks": "cast" });
        for all in [serde_json::json!([den, other]), serde_json::json!([bare, other]), serde_json::json!([other]), serde_json::json!([])] {
            std::fs::write(&kept, all.to_string()).unwrap();
            refused(&there, &["play", "--on", "cast:Den", film], ": Den didn't answer");
            refused(&there, &["show", "--on", "cast:Den"], ": Den didn't answer");
        }
        std::fs::write(&kept, "[{").unwrap();
        refused(&there, &["play", "--on", "cast:Den", film], "couldn't be read");
    }
    // Typed, a Chromecast's name is all of it too.
    std::fs::write(&kept, "[]").unwrap();
    refused(&format!("Den Upstairs=cast:{at}"), &["play", "cast:den", film], "didn't answer");
    // Without that, it's the one spelled so; as neither is, it's to be
    // said which.
    std::fs::write(&kept, serde_json::json!([den, { "device_id": id_of(&format!("den=cast:{at}")), "name": "den", "credentials": "" }]).to_string()).unwrap();
    let there = format!("den=cast:{at}");
    refused(&there, &["play", "Den", film], "Den didn't answer");
    refused(&there, &["play", "DEN", film], &format!("say which by its id, cast:Den or {}", id_of(&there)));
    let (ok, said) = run_among(state, &there, &["play", "den", film]);
    assert!(ok, "{said}");
    let _ = cast::fake::asked(&tv);
    // There again (it says an id by now), it's the menu's.
    std::fs::write(&kept, serde_json::json!([den, { "device_id": "0c4", "name": "den", "credentials": "" }]).to_string()).unwrap();
    let (ok, said) = run_among(state, &format!("Den=cast:{at}"), &["play", "--on", "cast:Den", film]);
    assert!(ok, "{said}");
    let _ = cast::fake::asked(&tv);
    // One whose name is another's id is known by it as a name.
    let there = format!("Den Upstairs=cast:{at}");
    let key = format!("cast:{}", id_of(&there));
    for all in [serde_json::json!([{ "device_id": "", "name": id_of(&there), "speaks": "cast" }]), serde_json::json!([])] {
        std::fs::write(&kept, all.to_string()).unwrap();
        for args in [&["play", "--on", &key, film][..], &["show", "--on", &key], &["play", &key, film]] {
            refused(&there, args, "didn't answer");
        }
    }
    // Two called Den, one kept by its id and one without: a menu names
    // the one by its id and the other by the name. That name is never the
    // first one, though the other is off, or forgotten since.
    let there = format!("Den=cast:{at}");
    let first = serde_json::json!({ "device_id": id_of(&there), "name": "Den", "credentials": "", "speaks": "cast" });
    for all in [serde_json::json!([first, den]), serde_json::json!([first])] {
        std::fs::write(&kept, all.to_string()).unwrap();
        refused(&there, &["play", "--on", "cast:Den", film], "Den didn't answer");
        refused(&there, &["show", "--on", "cast:Den"], "Den didn't answer");
    }
    let second = Arc::new(Mutex::new(cast::fake::Tv { film: Duration::ZERO, ..Default::default() }));
    let second_at = cast::fake::serve(second.clone());
    let both = format!("{there};Den=cast:{second_at}");
    std::fs::write(&kept, serde_json::json!([first, den]).to_string()).unwrap();
    let (ok, said) = run_among(state, &both, &["play", "--on", "cast:Den", film]);
    assert!(ok && tv.lock().unwrap().asked.is_empty(), "{said}");
    assert_eq!(cast::fake::asked(&second), ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
    // One added by its address, and added again from the list while the
    // menu is open: it's kept by its id from then on, and the other, which
    // was never added, isn't it.
    std::fs::write(&kept, "[]").unwrap();
    assert!(run_among(state, "", &["pair", "Den", "--at", &format!("cast:{at}")]).0);
    assert!(run_among(state, &there, &["pair", "Den"]).0);
    assert_eq!(run_among(state, "", &["paired"]).1.matches(&id_of(&there)).count(), 1);
    let _ = cast::fake::asked(&tv);
    for args in [&["play", "--on", "cast:Den", film][..], &["show", "--on", "cast:Den"]] {
        refused(&both, args, ": Den didn't answer");
        assert!(second.lock().unwrap().asked.is_empty(), "{args:?}: the other was asked");
    }
    // Forgotten while the menu is open, one that was kept by its id isn't
    // another whose name that is, whether that's added too or not.
    let id = id_of(&there);
    assert!(run_among(state, "", &["unpair", &id]).0);
    let named_so = format!("{id}=cast:{second_at}");
    assert_ne!(id_of(&named_so), id);
    for added in [false, true] {
        if added {
            assert!(run_among(state, &named_so, &["pair", &id]).0);
            let _ = cast::fake::asked(&second);
        }
        for args in [&["play", "--on", &id, film][..], &["show", "--on", &id]] {
            refused(&named_so, args, "didn't answer");
            assert!(second.lock().unwrap().asked.is_empty(), "{args:?}: the other was asked");
        }
    }
}

#[test]
fn a_receiver_option_needs_one_value() {
    let dir = own_dir();
    let run = |args: &[&str]| run(dir.path(), args);
    for args in [
        &["show", "--on", "cast:Den", "--id", "aa", "--at"][..],
        &["play", "--on", "cast:Den", "film.mp4", "--at"],
        &["show", "--on", "cast:Den", "--on", "cast:Studio"],
        &["play", "--on", "cast:Den", "film.mp4", "--at", "--json"],
        &["show", "Den", "--on"],
        &["show", "Den", "--title", "--on", "--id", "aa"],
    ] {
        let (ok, said) = run(args);
        assert!(!ok && said.contains("usage:"), "{args:?}: {said}");
    }
}

#[test]
fn a_window_title_cannot_redirect_a_showing() {
    let dir = own_dir();
    for title in ["--at", "--on", "--id"] {
        let (ok, said) = run(dir.path(), &["show", "--title", title, "--on", "cast:Den", "--id", "aa"]);
        assert!(!ok && said.contains(": Den didn't answer"), "{title}: {said}");
    }
}

#[test]
fn show_rejects_extra_words_with_a_menu_key() {
    let dir = own_dir();
    for args in [&["show", "--on", "cast:Den", "--title", "--window", "42"][..], &["show", "--on", "cast:Den", "--title", "--at", "cast:other"], &["show", "Studio", "--on", "cast:Den"]] {
        let (ok, said) = run(dir.path(), args);
        assert!(!ok && said.contains("usage:"), "{args:?}: {said}");
    }
}

#[test]
fn show_rejects_a_split_receiver_name() {
    let dir = own_dir();
    let socket = dir.path().join("display");
    let _desk = desk::Desk::at(&socket, 130);
    let tv = Arc::new(Mutex::new(cast::fake::Tv::default()));
    let at = format!("cast:{}", cast::fake::serve(tv.clone()));
    // If --window becomes the title, 42 must not turn Den into Den 42
    // and send the whole display to the supplied address.
    let mut show = command(dir.path(), "")
        .env("WAYLAND_DISPLAY", &socket)
        .args(["show", "Den", "--at", &at, "--title", "--window", "42", "--no-sound", "--encoder", "cpu", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let first = BufReader::new(show.stdout.take().unwrap()).lines().next();
    if first.is_some() {
        let _ = show.kill();
    }
    let out = show.wait_with_output().unwrap();
    assert!(first.is_none(), "{first:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("usage:"), "{said}");
    assert!(tv.lock().unwrap().asked.is_empty());
}

#[test]
fn show_does_not_guess_the_source() {
    let dir = own_dir();
    for args in [
        &["show", "Den", "--window"][..],
        &["show", "Den", "--screen"],
        &["show", "Den", "--workspace"],
        &["show", "Den", "--display"],
        &["show", "Den", "--display", ""],
        &["show", "Den", "--display", "--window", "42"],
        &["show", "Den", "--win", "42"],
        &["show", "Den", "--trace", "42"],
        &["show", "--title", "--window", "42", "Den"],
        &["show", "Den", "--title", "--at", "cast:other"],
        &["show", "--on", "cast:Den", "--window=42"],
        &["show", "--on", "cast:Den", "--pid", "42"],
        &["show", "Den", "--window", "42", "--window", "43"],
        &["show", "Den", "--window", "42", "--workspace", "1"],
        &["show", "Den", "--screen", "office", "--display", "eDP-1"],
    ] {
        let (ok, said) = run(dir.path(), args);
        assert!(!ok && said.contains("usage:"), "{args:?}: {said}");
    }
}

#[test]
fn a_stale_chromecast_name_is_never_an_id() {
    let dir = own_dir();
    let folder = dir.path().join("olo/airplay");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("pairings.json"), r#"[{"device_id":"cast:den","name":"Studio","credentials":""}]"#).unwrap();
    for args in [&["play", "--on", "cast:Den", "film.mp4"][..], &["show", "--on", "cast:Den"]] {
        let (ok, said) = run(dir.path(), args);
        assert!(!ok && said.contains(": Den didn't answer"), "{args:?}: {said}");
    }
}

/// Two Chromecasts there have the name that one was added by, and
/// Preferences lists both: the display is shown on the one that was
/// chosen there, by its id or as the one that says none. The other is
/// sent nothing, also when the one that was chosen has gone since, or is
/// forgotten.
#[test]
fn a_display_is_shown_on_the_one_that_was_chosen() {
    use olo_protocol::airplay::{Shown, show_command_by_id};
    let dir = own_dir();
    let state = dir.path();
    let kept = state.join("olo/airplay/pairings.json");
    let tvs = [(); 2].map(|()| Arc::new(Mutex::new(cast::fake::Tv::default())));
    let there = tvs.each_ref().map(|tv| format!("Den=cast:{}", cast::fake::serve(tv.clone())));
    let both = there.join(";");
    assert!(run_among(state, "", &["pair", "Den", "--at", there[0].strip_prefix("Den=").unwrap()]).0);
    let _ = cast::fake::asked(&tvs[0]);
    let id = serde_json::from_str::<serde_json::Value>(&run_among(state, &there[0], &["list", "--json"]).1).unwrap()[0]["device_id"].as_str().unwrap().to_owned();
    // (As Preferences runs it, but for the notification.)
    let chosen = |id: &str| {
        let line = show_command_by_id("cast:Den", id, &Shown::Display { name: None, title: String::new() }).replace(" --notify", "");
        line.split(' ').skip(1).map(|a| a.trim_matches('\'').to_owned()).collect::<Vec<_>>()
    };
    let socket = state.join("display");
    let _desk = desk::Desk::at(&socket, 130);
    let show = |id: &str, receivers: &str| {
        let mut show = command(state, receivers);
        show.env("WAYLAND_DISPLAY", &socket).args(chosen(id)).args(["--encoder", "cpu", "--no-sound", "--json"]);
        show
    };
    let says_none = format!("{} id=", there[0]);
    for (id, receivers) in [(&*id, &both), (&id, &there[0]), ("", &format!("{says_none};{}", there[1])), ("", &says_none)] {
        let mut show = show(id, receivers).stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(show.stdout.take().unwrap()).lines();
        assert!(out.any(|line| line.unwrap().contains("\"state\":\"showing\"")), "{receivers}");
        assert!(run(state, &["stop", "--pid", &show.id().to_string()]).0);
        assert!(show.wait().unwrap().success());
        assert_eq!(cast::fake::asked(&tvs[0])[0], "LAUNCH 0F5096E8");
        assert!(tvs[1].lock().unwrap().asked.is_empty(), "{receivers}: the other was asked");
    }
    let refused = |id: &str, receivers: &str, extra: &[&str], why: &str| {
        let mut show = show(id, receivers).args(extra).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // (One that isn't refused says that it shows, and goes on.)
        let shows = BufReader::new(show.stdout.take().unwrap()).lines().next();
        let _ = show.kill();
        let out = show.wait_with_output().unwrap();
        assert!(shows.is_none(), "{receivers} {extra:?}: {shows:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains(why), "{receivers} {extra:?}: {said}");
        assert!(tvs.iter().all(|tv| tv.lock().unwrap().asked.is_empty()), "{receivers}: one was asked");
    };
    refused(&id, &there[1], &[], "Den didn't answer");
    refused("", &there[1], &[], "Den didn't answer");
    // An empty shell variable after --title can leave --window as the title.
    // The remaining 42 must stop the command before it shares the display.
    refused(&id, &there[0], &["--title", "--window", "42"], "usage:");
    // An id that can't be kept to isn't passed over.
    let (on, at) = (["--on", "cast:Den"], ["--at", there[1].strip_prefix("Den=").unwrap()]);
    for more in [
        &["Den", "--id", &id][..],
        &[on[0], on[1], at[0], at[1], "--id", &id],
        &[on[0], on[1], "--id"],
        &["Den", at[0], at[1], "--id"],
        &[on[0], on[1], "--id", "--json"],
        &[on[0], on[1], "--id", &id, "--id", &id],
    ] {
        let args = [&["show"], more].concat();
        let (ok, said) = run_among(state, &there[1], &args);
        assert!(!ok && said.contains("usage:") && tvs[1].lock().unwrap().asked.is_empty(), "{args:?}: {said}");
    }
    let (ok, said) = run(state, &["unpair", "Den", "--id", &id]);
    assert!(!ok && said.contains("usage:") && run(state, &["paired"]).1.contains("Den"), "{said}");
    // (A window can be called that.)
    let (_, said) = run_among(state, &there[1], &["show", "--on", "cast:Den", "--title", "--id"]);
    assert!(!said.contains("usage:"), "{said}");
    std::fs::write(&kept, "[]").unwrap();
    refused(&id, &both, &[], "Den didn't answer");
}

/// Two receivers of one name, each reached by its address: neither is
/// taken for the other. A film on the one isn't said to be on the other
/// (or its Stop would end both), and one paired with or added leaves the
/// other as it's kept.
#[test]
fn an_address_is_not_whose_name_it_is_given() {
    let dir = own_dir();
    let state = dir.path();
    let film = state.join("Film.mp4");
    std::fs::write(&film, b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41").unwrap();
    let film = film.to_str().unwrap();
    let kept = state.join("olo/airplay/pairings.json");
    let ids = || {
        let all: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
        all.as_array().unwrap().iter().map(|k| k["device_id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };

    // Two that AirPlay goes to: each has its own pairing, by the id it
    // proves as it pairs, again as the first time.
    let receiver = |id: &str| {
        let mut r = fake::Receiver::new("4321");
        r.id = id.into();
        Arc::new(Mutex::new(r))
    };
    let at = |r: &Arc<Mutex<fake::Receiver>>| fake::serve(r.clone()).to_string();
    let (one, two) = (receiver("AA:BB"), receiver("CC:DD"));
    for r in [&one, &two, &one] {
        let (ok, said) = run(state, &["pair", "Den", "--code", "4321", "--at", &at(r)]);
        assert!(ok, "{said}");
    }
    assert_eq!(ids(), ["CC:DD", "AA:BB"]);
    let (ok, said) = run(state, &["check", "Den", "--at", &at(&two)]);
    assert!(!ok && said.contains("say which by its id, CC:DD or AA:BB"), "{said}");
    for (id, r) in [("AA:BB", &one), ("CC:DD", &two)] {
        let (ok, said) = run(state, &["check", id, "--at", &at(r)]);
        assert!(ok, "{said}");
    }
    // Kept by another id than it proves (the one it announced), it keeps
    // that one.
    let text = std::fs::read_to_string(&kept).unwrap().replace("\"device_id\": \"AA:BB\"", "\"device_id\": \"0A0B\"");
    std::fs::write(&kept, text).unwrap();
    assert!(run(state, &["pair", "Den", "--code", "4321", "--at", &at(&one)]).0);
    assert_eq!(ids(), ["CC:DD", "0A0B"]);

    // Two Chromecasts, the first of them added.
    let tvs = [(); 2].map(|()| Arc::new(Mutex::new(cast::fake::Tv { film: cast::fake::HANG, ..Default::default() })));
    let at = tvs.each_ref().map(|tv| format!("cast:{}", cast::fake::serve(tv.clone())));
    let there = format!("Den={}", at[0]);
    std::fs::remove_file(&kept).unwrap();
    assert!(run_among(state, &there, &["pair", "Den"]).0);
    let first = ids().remove(0);
    let mut plays = [&["play", "--on", &first, film][..], &["play", "Den", film, "--at", &at[1]]].map(|args| {
        let mut play = command(state, &there).args(args).stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(play.stdout.take().unwrap()).lines();
        assert!(out.any(|line| line.unwrap().starts_with("Playing on Den")));
        (play, out)
    });
    let playing: serde_json::Value = serde_json::from_str(&run(state, &["playing", "--json"]).1).unwrap();
    let of = |pid: u32| playing.as_array().unwrap().iter().find(|p| p["pid"] == pid).unwrap()["receiver_id"].as_str().unwrap_or_default().to_owned();
    assert_eq!((of(plays[0].0.id()), of(plays[1].0.id())), (first.clone(), at[1].clone()));
    // Nothing is stopped by what doesn't say which: with no name or number
    // it would be both.
    let [one, two] = plays.each_ref().map(|(p, _)| p.id().to_string());
    for which in [&["--id", &first][..], &["--id"], &["--on", "cast:Den"], &["--at", &at[0]], &["--pid"], &["--pid", &one, "--pid", &two], &[""], &[" "]] {
        for tell in ["stop", "pause", "resume"] {
            let (ok, said) = run(state, &[&[tell], which].concat());
            assert!(!ok && said.contains("usage:"), "{tell} {which:?}: {said}");
        }
    }
    for (play, _) in &mut plays {
        assert!(run(state, &["stop", "--pid", &play.id().to_string()]).0);
        assert!(play.wait().unwrap().success());
    }
    // One added by its address says no id: those that have one stay.
    let other = serde_json::json!({ "device_id": "0c4", "name": "Den", "credentials": "", "speaks": "cast" });
    let mut all: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
    all.as_array_mut().unwrap().push(other);
    std::fs::write(&kept, all.to_string()).unwrap();
    for _ in 0..2 {
        assert!(run(state, &["pair", "Den", "--at", &at[1]]).0);
        assert_eq!(ids(), [&first, "0c4", ""]);
    }
}

/// What a receiver writes comes to the terminal as text alone: neither
/// the name it announces, the id it paired with nor why it refuses, there
/// or in the trace, can clear the screen or name the window.
#[test]
fn a_receiver_cannot_drive_the_terminal() {
    let dir = own_dir();
    let state = dir.path();
    let legible = |said: &str| said.chars().all(|c| c == '\n' || !c.is_control());
    let (ok, said) = run_among(state, "Den\u{1b}[2J\u{9b}31m=127.0.0.1:9 0x4A7FDFD5,0x3C177FDE", &["list"]);
    assert!(ok && said.starts_with("Den[2J31m  Apple TV") && legible(&said), "{said:?}");
    let kept = state.join("olo/airplay/pairings.json");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, r#"[{"device_id":"AA\u001b[2J\u202e:BB","name":"Den","credentials":"aa:bb:cc:dd"}]"#).unwrap();
    assert_eq!(run(state, &["paired"]).1, "Den  (AA[2J:BB)\n");
    let tv = cast::fake::Tv { without: Some("CC1AD845".into()), why: "NOT\u{1b}]0;Mine\u{7}_\u{9b}2JFOUND".into(), ..Default::default() };
    let at = format!("cast:{}", cast::fake::serve(Arc::new(Mutex::new(tv))));
    let (ok, said) = run(state, &["play", "Den", "http://127.0.0.1:9/film.mp4", "--at", &at, "--trace"]);
    assert!(!ok && said.contains("LAUNCH_ERROR") && said.contains("the receiver refused to start (not]0;mine_2jfound)") && legible(&said), "{said:?}");
}

/// A list that can't be read is said to be so, and left as it is: one
/// added or forgotten doesn't take the others with it.
#[test]
fn a_damaged_list_is_left_alone() {
    let dir = own_dir();
    let state = dir.path();
    let kept = state.join("olo/airplay/pairings.json");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    let damaged = r#"[{"device_id":"AA:BB","name":"Den","credentials":"aa:bb:cc:dd"},{"device_id"#;
    std::fs::write(&kept, damaged).unwrap();
    let at = format!("cast:{}", cast::fake::serve(Arc::default()));
    for args in [&["pair", "Attic", "--at", &at][..], &["unpair", "den"], &["paired"]] {
        let out = command(state, "").env("HOME", state).args(args).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("couldn't be read: ~/olo/airplay/pairings.json is damaged"), "{said}");
    }
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), damaged);
}

/// A screen shown on a Chromecast, paused and gone on with: the picture
/// there is the screen as it is then, though it changed once while it was
/// paused and is still now. What it showed only meanwhile never gets
/// there, though its frame came before the command had got to the pause,
/// or after it was told to go on again.
#[test]
fn a_screen_gone_on_with_is_as_it_is_now() {
    const FIRST: u8 = 240;
    const NEXT: u8 = 190;
    const MEANWHILE: u8 = 20;
    const LAST: u8 = 130;
    let dir = own_dir();
    let (state, tv) = (dir.path(), Arc::new(Mutex::new(cast::fake::Tv::default())));
    // The shades it was sent, in turn.
    let shades = || {
        use openh264::formats::YUVSource as _;
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let shown = tv.lock().unwrap().shown.clone();
        let mut shades: Vec<u8> = shown
            .lock()
            .unwrap()
            .pictures
            .iter()
            .map(|(.., coded)| {
                let shade = (i32::from(decoder.decode(coded).unwrap().expect("a picture").y()[0]) - 16) * 255 / 219;
                [FIRST, NEXT, MEANWHILE, LAST].into_iter().min_by_key(|s| (i32::from(*s) - shade).abs()).unwrap()
            })
            .collect();
        shades.dedup();
        shades
    };
    let (socket, at) = (state.join("display"), format!("cast:{}", cast::fake::serve(tv.clone())));
    let desk = desk::Desk::at(&socket, FIRST);
    let mut show = command(state, "")
        .env("WAYLAND_DISPLAY", &socket)
        .args(["show", "--on", "Den", "--at", &at, "--encoder", "cpu", "--no-sound", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("olo-airplay runs");
    let mut out = BufReader::new(show.stdout.take().unwrap()).lines();
    let mut says = |state: &str| assert!(out.next().expect("it goes on").unwrap().contains(&format!("\"state\":\"{state}\"")), "{state}");
    // SAFETY: a signal to the command started here, not waited for yet.
    let tell = |signal| assert_eq!(unsafe { libc::kill(show.id() as i32, signal) }, 0);
    says("showing");
    cast::fake::until("the screen is there", || shades() == [FIRST]);
    for (meanwhile, now) in [(None, NEXT), (Some(MEANWHILE), LAST)] {
        // (The next frame is asked for: it comes at the next change.)
        cast::fake::until("a frame is waited for", || desk.asked());
        tell(libc::SIGUSR1);
        says("paused");
        desk.draw(meanwhile.unwrap_or(now));
        cast::fake::until("a frame comes while it's paused", || !desk.asked());
        if meanwhile.is_some() {
            desk.draw(now);
        }
        tell(libc::SIGUSR2);
        says("showing");
        cast::fake::until("the screen as it is now is there", || shades().last() == Some(&now));
    }
    // The command doesn't run while it's told, and has a frame from after
    // the pause waiting when it does: whichever of the two it comes to
    // first, that frame isn't shown; what the screen is as it's gone on
    // with is, though nothing changes after. (Many times: it could come
    // to them in the right order by luck.)
    let mut seen = vec![FIRST, NEXT, LAST];
    for (n, now) in [NEXT, LAST].into_iter().cycle().take(12).enumerate() {
        let (on_at_once, still) = (n % 4 > 1, n % 4 == 3);
        cast::fake::until("a frame is waited for", || desk.asked());
        tell(libc::SIGSTOP);
        cast::fake::until("it's held", || std::fs::read_to_string(format!("/proc/{}/stat", show.id())).unwrap().rsplit(") ").next().unwrap().starts_with('T'));
        tell(libc::SIGUSR1);
        desk.draw(if still { now } else { MEANWHILE });
        cast::fake::until("a frame comes while it's held", || !desk.asked());
        if on_at_once {
            if !still {
                desk.draw(now);
            }
            tell(libc::SIGUSR2);
            tell(libc::SIGCONT);
        } else {
            tell(libc::SIGCONT);
            says("paused");
            desk.draw(now);
            tell(libc::SIGUSR2);
            says("showing");
        }
        cast::fake::until("the screen as it is now is there", || shades().last() == Some(&now));
        seen.push(now);
    }
    assert_eq!(shades(), seen);
    tell(libc::SIGTERM);
    says("stopped");
    assert!(show.wait().unwrap().success());
}

#[test]
fn an_older_pairing_without_a_key_or_id_needs_an_explicit_address() {
    use olo_airplay::older::fake;
    let dir = own_dir();
    let state = dir.path();
    let tv = Arc::new(Mutex::new(fake::Tv::new("0451")));
    tv.lock().unwrap().gives_its_key = false;
    let at = fake::serve(tv.clone());
    let address = format!("older:{at}");
    let found = format!("Den={at} 0x5A7FFFF7,0xE");
    assert!(run(state, &["pair", "Den", "--code", "0451", "--at", &address]).0);
    assert!(run(state, &["check", "Den", "--at", &address]).0);
    tv.lock().unwrap().asked.clear();
    assert!(!run_among(state, &found, &["check", "Den"]).0);
    assert!(!run(state, &["check", "Den", "--at", &at.to_string()]).0);
    assert!(!run_among(state, &found, &["play", "--on", "Den", "http://127.0.0.1:9/film.mp4"]).0);
    assert!(tv.lock().unwrap().asked.is_empty());

    // The saved name still protects a film or screen from going to a
    // Chromecast that happens to answer to the same name.
    let other = Arc::new(Mutex::new(cast::fake::Tv::default()));
    let only = format!("Den=cast:{}", cast::fake::serve(other.clone()));
    let collision = format!("{only} id=Den");
    let prefix = format!("{only} id=de");
    let longer = format!("{only} id=den1234");
    let film = state.join("film.mp4");
    std::fs::write(&film, b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41 and the film").unwrap();
    let film = film.to_str().unwrap();
    for name in ["Den", "de"] {
        for args in [&["play", name, film][..], &["show", name]] {
            let (ok, said) = run_among(state, &only, args);
            assert!(!ok && said.contains("Den didn't answer") && said.contains("a Chromecast"), "{said}");
            assert!(other.lock().unwrap().asked.is_empty());
        }
    }
    for (there, name) in [(&collision, "Den"), (&collision, "dEN"), (&prefix, "de"), (&prefix, "DE")] {
        let play = run_among(state, there, &["play", name, film]);
        let show = run_among(state, there, &["show", name]);
        assert!(other.lock().unwrap().asked.is_empty(), "{play:?} {show:?}");
        for (ok, said) in [play, show] {
            assert!(!ok && said.contains("Den") && said.contains("--at"), "{said}");
        }
    }
    let listed: serde_json::Value = serde_json::from_str(&run_among(state, &only, &["list", "--json"]).1).unwrap();
    for (there, selected) in [(&collision, "cast:Den"), (&prefix, "cast:Den"), (&longer, "den1234"), (&only, listed[0]["device_id"].as_str().unwrap())] {
        let (ok, said) = run_among(state, there, &["play", selected, film]);
        assert!(ok, "{said}");
        assert_eq!(cast::fake::asked(&other), ["LAUNCH CC1AD845", "LOAD", "CLOSE"]);
    }
    assert!(run_among(state, &collision, &["check", "Den", "--at", &address]).0);
    assert!(run(state, &["unpair", "Den"]).0);
}

#[test]
fn an_address_only_pairing_needs_a_name_of_its_own() {
    use olo_airplay::older::fake;
    let dir = own_dir();
    let state = dir.path();
    let path = state.join("olo/airplay/pairings.json");
    let tv = Arc::new(Mutex::new(fake::Tv::new("0451")));
    tv.lock().unwrap().gives_its_key = false;
    let at = fake::serve(tv);
    let found = format!("Den={at} 0x5A7FFFF7,0xE");
    assert!(run_among(state, &found, &["pair", "Den", "--code", "0451"]).0);
    let saved = std::fs::read(&path).unwrap();
    let address = format!("older:{at}");
    let pair = |name| run(state, &["pair", name, "--code", "0451", "--at", &address]);
    let rows: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    for name in ["Den", "DEN", "D\ten", "cast:Den", rows[0]["device_id"].as_str().unwrap()] {
        let (ok, said) = pair(name);
        assert!(!ok && said.contains("another name"), "{said}");
        assert_eq!(std::fs::read(&path).unwrap(), saved);
    }
    assert!(pair("Projector").0);
    let both = std::fs::read(&path).unwrap();
    let renamed = format!("Projector={at} 0x5A7FFFF7,0xE");
    assert!(!run_among(state, &renamed, &["pair", "Projector", "--code", "0451"]).0);
    assert_eq!(std::fs::read(&path).unwrap(), both);
    assert!(run(state, &["check", "Projector", "--at", &address]).0);
    assert!(run(state, &["unpair", "Projector"]).0);
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert!(run_among(state, &found, &["check", "Den"]).0);
}

#[test]
fn an_address_only_pairing_can_renew_its_code() {
    use olo_airplay::older::fake;
    let dir = own_dir();
    let state = dir.path();
    let tv = Arc::new(Mutex::new(fake::Tv::new("0451")));
    tv.lock().unwrap().gives_its_key = false;
    let address = format!("older:{}", fake::serve(tv.clone()));
    let pair = |name, code| run(state, &["pair", name, "--code", code, "--at", &address]);
    let check = || run(state, &["check", "Projector", "--at", &address]);
    assert!(pair("Projector", "0451").0);
    assert!(check().0);
    tv.lock().unwrap().code = "1234".into();
    let (ok, said) = check();
    assert!(!ok && said.contains("another code"), "{said}");
    let (ok, said) = pair("Projector", "1234");
    assert!(ok, "{said}");
    assert!(check().0);

    let path = state.join("olo/airplay/pairings.json");
    let saved = std::fs::read(&path).unwrap();
    let (ok, said) = pair("PROJECTOR", "1234");
    assert!(!ok && said.contains("another name"), "{said}");
    assert_eq!(std::fs::read(&path).unwrap(), saved);

    tv.lock().unwrap().gives_its_key = true;
    assert!(!pair("Projector", "1234").0);
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert!(pair("Screen", "1234").0);
    let both = std::fs::read(&path).unwrap();
    tv.lock().unwrap().gives_its_key = false;
    assert!(!pair("Screen", "1234").0);
    assert_eq!(std::fs::read(&path).unwrap(), both);
}

#[test]
fn a_changed_code_prevents_playback_before_the_initial_seek() {
    use olo_airplay::older::fake;
    let dir = own_dir();
    let state = dir.path();
    let tv = Arc::new(Mutex::new(fake::Tv::new("0451")));
    let address = format!("older:{}", fake::serve(tv.clone()));
    assert!(run(state, &["pair", "Den", "--code", "0451", "--at", &address]).0);
    tv.lock().unwrap().code = "1234".into();
    let (ok, said) = run(state, &["play", "Den", "http://127.0.0.1:9/film.mp4", "--from", "90", "--at", &address]);
    assert!(!ok && said.contains("another code"), "{said}");
    let tv = tv.lock().unwrap();
    assert!(!tv.playing && !tv.asked.iter().any(|a| a == "POST /play"), "{:?}", tv.asked);
}

#[test]
fn a_refused_film_stop_fails_the_owning_command() {
    stop_film(Some("/stop"), None);
}

#[test]
fn a_lost_film_stop_reply_fails_the_owning_command() {
    stop_film(None, Some("/stop"));
}

#[test]
fn a_non_utf8_film_name_keeps_its_playback_controls() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = test_dir::with_limit("ap-path-", 107 - "/bus".len());
    let state = dir.path();
    let (_tv, address, film) = older_film(state);
    let raw = state.join(std::ffi::OsStr::from_bytes(b"film-\xff.mp4"));
    std::fs::rename(film, &raw).unwrap();
    std::fs::write(state.join("film-�.mp4"), b"not the film").unwrap();
    let (output, last, notified) = film_command(state, &address, &raw, |pid| {
        let (ok, list) = run(state, &["playing", "--json"]);
        let stopped = run(state, &["stop", "--pid", &pid.to_string()]);
        assert!(ok && stopped.0, "{list}");
        let plays: serde_json::Value = serde_json::from_str(&list).unwrap();
        assert_eq!(plays[0]["pid"], pid);
        assert_eq!(plays[0]["title"], "film-�.mp4");
        assert!(plays[0]["path"].is_null());
    });
    assert!(output.status.success() && !notified);
    assert_eq!(last["state"], "stopped");
    for option in ["--on", "--at", "--id"] {
        let output = command(state, "").args(["play", option]).arg(&raw).arg("film.mp4").output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{option}");
    }
}

#[test]
fn a_confirmed_film_stop_is_quiet() {
    stop_film(None, None);
}

#[test]
fn stopping_a_cast_film_is_quiet() {
    let dir = test_dir::with_limit("ap-cast-", 107 - "/bus".len());
    let tv = Arc::new(Mutex::new(cast::fake::Tv { film: cast::fake::HANG, ..Default::default() }));
    let address = format!("cast:{}", cast::fake::serve(tv.clone()));
    let url = "https://example.invalid/film.mp4?ticket=private-test";
    let (output, last, notified) = film_command(dir.path(), &address, url, |pid| {
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGINT) }, 0);
    });
    assert!(tv.lock().unwrap().asked.iter().any(|a| a.starts_with("STOP ")));
    assert_eq!(last["state"], "stopped", "{last:?}");
    assert!(output.status.success() && !notified);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-test"));
}

#[test]
fn a_failed_poll_does_not_undo_a_confirmed_stop() {
    use olo_airplay::older::fake;
    use std::io::Write as _;
    let dir = test_dir::with_limit("ap-poll-", 107 - "/bus".len());
    let state = dir.path();
    let (tv, address, film) = older_film(state);
    let (output, last, notified) = film_command(state, &address, film.to_str().unwrap(), |pid| {
        let (send, poll) = std::sync::mpsc::channel();
        tv.lock().unwrap().poll = Some(send);
        let mut stream = poll.recv_timeout(cast::fake::HANG).unwrap();
        // The owner removes its record as it enters finish().
        let record = state.join(format!("run/olo-state/airplay/{pid}.json"));
        assert!(record.is_file());
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGINT) }, 0);
        cast::fake::until("the owner began stopping", || !record.exists());
        stream.write_all(b"HTTP/1.1 500 Failed\r\nContent-Length: 0\r\n\r\n").unwrap();
        assert!(fake::asked_to_stop(&mut stream));
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
    });
    assert_eq!(last["state"], "stopped", "{last:?}");
    assert!(output.status.success() && !notified);
}

#[test]
fn a_refused_stop_after_the_film_ends_is_quiet() {
    let dir = test_dir::with_limit("ap-end-", 107 - "/bus".len());
    let state = dir.path();
    let (tv, address, film) = older_film(state);
    let (output, last, notified) = film_command(state, &address, film.to_str().unwrap(), |_| {
        let mut tv = tv.lock().unwrap();
        tv.refuse = Some("/stop");
        tv.speed = 1e6;
    });
    assert_eq!(tv.lock().unwrap().asked.last().map(String::as_str), Some("POST /stop"));
    assert_eq!(last["state"], "ended", "{last:?}");
    assert!(output.status.success() && !notified);
}

fn stop_film(refuse: Option<&'static str>, lose_reply: Option<&'static str>) {
    let dir = test_dir::with_limit("ap-stop-", 107 - "/bus".len());
    let state = dir.path();
    let (tv, address, film) = older_film(state);
    let (output, last, notified) = film_command(state, &address, film.to_str().unwrap(), |pid| {
        {
            let mut tv = tv.lock().unwrap();
            tv.refuse = refuse;
            tv.lose_reply = lose_reply;
        }
        assert!(run(state, &["stop", "--pid", &pid.to_string()]).0);
    });
    let tv = tv.lock().unwrap();
    assert_eq!(tv.asked.iter().filter(|a| *a == "POST /stop").count(), 1);
    assert_eq!(tv.playing, refuse.is_some());
    if refuse.is_some() || lose_reply.is_some() {
        assert!(!output.status.success(), "{last:?}");
        assert_eq!(last["state"], "failed");
        let why = last["why"].as_str().unwrap();
        assert!(why.contains("stop") && (refuse.is_none() || why.contains("500")), "{why}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(why));
        assert!(notified);
    } else {
        assert!(output.status.success() && !notified);
        assert_eq!(last["state"], "stopped");
    }
}

fn older_film(state: &std::path::Path) -> (Arc<Mutex<olo_airplay::older::fake::Tv>>, String, std::path::PathBuf) {
    use olo_airplay::older::fake;
    let tv = Arc::new(Mutex::new(fake::Tv::new("0451")));
    let address = format!("older:{}", fake::serve(tv.clone()));
    assert!(run(state, &["pair", "Den", "--code", "0451", "--at", &address]).0);
    let film = state.join("film.mp4");
    std::fs::write(&film, b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41 and the film").unwrap();
    (tv, address, film)
}

fn film_command(state: &std::path::Path, address: &str, film: impl AsRef<std::ffi::OsStr>, on_playing: impl FnOnce(u32)) -> (std::process::Output, serde_json::Value, bool) {
    // Only the test's socket can hear a notification attempt.
    let socket = state.join("bus");
    let bus = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    bus.set_nonblocking(true).unwrap();
    let mut child = command(state, "")
        .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", socket.display()))
        .args(["play", "Den"])
        .arg(film)
        .args(["--at", address, "--json", "--notify"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let next = |line: std::io::Result<String>| serde_json::from_str::<serde_json::Value>(&line.unwrap()).unwrap();
    let playing = lines.by_ref().map(next).find(|v| v["state"] != "loading").unwrap();
    assert_eq!(playing["state"], "playing");
    on_playing(child.id());
    let mut notified = false;
    cast::fake::until("the play command ended", || {
        notified |= bus.accept().is_ok();
        child.try_wait().unwrap().is_some()
    });
    let output = child.wait_with_output().unwrap();
    let last = lines.map(next).collect::<Vec<_>>();
    assert_eq!(last.len(), 1, "{last:?}");
    (output, last.into_iter().next().unwrap(), notified)
}

#[test]
fn a_receiver_refusing_the_live_screen_fails_the_command() {
    use olo_airplay::older::fake;
    let dir = own_dir();
    let state = dir.path();
    let tv = Arc::new(Mutex::new(fake::Tv::new("0451")));
    let address = format!("older:{}", fake::serve(tv.clone()));
    assert!(run(state, &["pair", "Den", "--code", "0451", "--at", &address]).0);
    tv.lock().unwrap().refuse = Some("/play");
    let socket = state.join("display");
    let _desk = desk::Desk::at(&socket, 130);
    let out = command(state, "").env("WAYLAND_DISPLAY", socket).args(["show", "Den", "--at", &address, "--encoder", "cpu", "--no-sound", "--json"]).output().unwrap();
    assert!(tv.lock().unwrap().asked.iter().any(|request| request == "POST /play"), "{out:?}");
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("500"), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let last: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["state"], "failed");
}

#[test]
fn a_leftover_pairings_file_is_private_before_it_is_reused() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = own_dir();
    let path = dir.path().join("olo/airplay/pairings.json");
    let tmp = path.with_extension("json.new");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&tmp, "").unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
    let at = cast::fake::serve(Arc::new(Mutex::new(cast::fake::Tv::default())));
    let (ok, said) = run_among(dir.path(), &format!("Kitchen=cast:{at}"), &["pair", "Kitchen"]);
    assert!(ok, "{said}");
    assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
}
