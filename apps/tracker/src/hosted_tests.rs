use super::*;
use olo_kit::{Child, Cx, Element, ParentElement as _, Styled as _, View, div, lint};

#[allow(dead_code)]
#[path = "../../../crates/rex-manage/src/open/stand_in.rs"]
mod stand_in;

#[test]
fn all_folder_windows_follow_the_holders_command_policy() {
    use olo_folder_view::Holder;
    let embedded = holder::Tracker { hosted: true };
    let original = holder::Tracker { hosted: false };
    assert!(!embedded.accepts_file_command(true));
    assert!(embedded.accepts_file_command(false));
    assert!(original.accepts_file_command(true));
}

struct Host {
    pane: Child<FolderPane>,
    changes: Vec<String>,
    opened: Option<String>,
}

fn private_rex() -> Option<std::os::unix::net::UnixListener> {
    private_rex_with(|_, _| {})
}

fn private_rex_with(setup: impl FnOnce(&mut std::process::Command, &Path)) -> Option<std::os::unix::net::UnixListener> {
    let mut scratch = None;
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let home = scratch.insert(test_dir::with_limit("rex-folder-", 100)).path();
        child.env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).env("OLO_REX_FILES_SOCKET", home.join("files")).current_dir(home);
        setup(child, home);
    })
    .is_some()
    {
        return None;
    }
    let socket = std::env::current_dir().unwrap().join("files");
    assert_eq!(olo_kit_base::tracker::rex_files_socket(), socket);
    olo_folder_view::set_holder(holder::Tracker { hosted: false });
    olo_folder_view::remote::set(fs::RemoteScheme::Rex, holder::Rex);
    Some(std::os::unix::net::UnixListener::bind(&socket).unwrap())
}

fn pending(listener: &std::os::unix::net::UnixListener, ms: i32) -> bool {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one live listener, one writable poll record.
    let n = unsafe { libc::poll(&mut poll, 1, ms) };
    assert!(n >= 0);
    n > 0
}

fn answer(listener: &std::os::unix::net::UnixListener, reply: serde_json::Value) -> serde_json::Value {
    answer_with(listener, |_| reply)
}

fn answer_with(listener: &std::os::unix::net::UnixListener, reply: impl FnOnce(&serde_json::Value) -> serde_json::Value) -> serde_json::Value {
    use std::io::{BufRead, BufReader, Write};
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    let request = serde_json::from_str(&line).unwrap();
    writeln!(stream, "{}", reply(&request)).unwrap();
    request
}

/// Presses the button called `name`.
fn press(window: &WindowHandle<FolderWin>, name: &str) {
    let button = lint::nodes(window).into_iter().find(|n| n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no “{name}” to press"));
    let at = olo_kit::point(olo_kit::px(button.x + button.width / 2.), olo_kit::px(button.y + button.height / 2.));
    lint::drawn(window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
}

/// Tracker in this program: each folder window as it opens, and when the
/// last one has closed.
fn tracker() -> (std::sync::mpsc::Receiver<WindowHandle<FolderWin>>, std::sync::mpsc::Receiver<()>) {
    let (opened, windows) = std::sync::mpsc::channel();
    let ended = lint::program_that_ends(move |app| {
        let mut hub = Hub::new(Default::default(), None, Notifier::new(olo_kit::proxy(), "Tracker", APP_ID));
        olo_kit::message_handler(app, move |message, _| {
            let before = hub.windows.len();
            hub.message(message);
            if let Some(Shown { win: Win::Folder(window), .. }) = hub.windows.get(before) {
                opened.send(window.clone()).unwrap();
            }
        });
    });
    (windows, ended)
}

#[test]
fn a_host_folder_offers_the_persons_own_rex_client_while_none_runs() {
    let setup = |child: &mut std::process::Command, home: &Path| {
        child.env("PATH", home.join("bin"));
    };
    let Some(listener) = private_rex_with(setup) else { return };
    drop(listener);
    let _lint = lint::Lint::new();
    // Only the OTalk one is here.
    stand_in::otalk_client();
    for (path, asked) in [("rex://Build/docs", "rex://show?host=Build"), ("rex://", "rex://show")] {
        let window = olo_kit::open_window(WindowOptions::new("Build", 560., 360.), move |cx| FolderWin::new(1, path.into(), ViewMode::List, false, cx));
        lint::until_drawn(&window, "the answer that no client runs", |view, _| !view.loading);
        let nodes = lint::nodes(&window);
        let named = |words: &str| nodes.iter().find(|n| n.name.as_deref() == Some(words)).unwrap_or_else(|| panic!("{path} has no “{words}”"));
        named("Olo Rex Client isn’t running");
        named("Open it to browse files on remote hosts.");
        press(&window, "Open Olo Rex Client");
        assert_eq!(stand_in::starts(), format!("otalk|open|rex|{asked}"));
        window.close();
    }
    // Open in Olo Rex Client, in the menus of a folder and of the desktop.
    let folder = fs::home().join("Notes");
    fs::open_in_rex([folder.clone()]);
    assert_eq!(stand_in::starts(), format!("otalk|open|rex|{}", folder.display()));
}

#[test]
fn a_host_folder_is_read_again_whenever_its_host_stands_otherwise() {
    use olo_folder_view::remote::HostState;
    use olo_rex_manage::serving::{Client, Role, listen};
    use serde_json::json;
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        os::unix::net::UnixStream,
        sync::Arc,
    };
    const HOSTS: &str = r#"{"hosts":{"rows":[]}}"#;
    let Some(listener) = private_rex() else { return };
    drop(listener);
    let (windows, ended) = tracker();
    let open = |path: &str| {
        to_hub(FolderAsk::Open { path: path.into(), from: None });
        windows.recv_timeout(lint::DRAWN_GUARD).expect("a window for the folder")
    };
    let (window, list) = (open("rex://Build/docs"), open("rex://"));
    let shows = |state: HostState, title: &str| {
        lint::until_drawn(&window, title, move |view, _| !view.loading && view.remote_state.as_ref() == Some(&state));
        let nodes = lint::nodes(&window);
        let words: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).collect();
        assert!(words.contains(&title) && !words.contains(&"Couldn’t open folder on Build"), "{words:?}");
    };
    let lists = |window: &WindowHandle<FolderWin>, name: &'static str| {
        lint::until_drawn(window, name, move |view, _| view.entries.iter().any(|entry| entry.name == name));
    };

    // A client with one host. It has its role before it answers anywhere,
    // and it says so when its host stands otherwise.
    let stands = Arc::new(olo_sync::Mutex::new("connecting"));
    let told = Arc::new(olo_sync::Mutex::new(Vec::<UnixStream>::new()));
    let (files, manage) = (olo_kit_base::tracker::rex_files_socket(), olo_rex_manage::socket_path());
    let starts = || {
        let role = Role::take(Client::Otalk).unwrap().unwrap();
        let (files, _) = listen(&files, false).unwrap().unwrap();
        let (manage, _) = listen(&manage, false).unwrap().unwrap();
        let (stands, told) = (stands.clone(), told.clone());
        std::thread::spawn(move || {
            loop {
                answer_with(&files, |request| match (request["op"].as_str().unwrap(), *stands.lock().unwrap()) {
                    ("host_state", state) => json!({"ok": true, "found": true, "state": state}),
                    ("hosts", state) => json!({"ok": true, "hosts": [{"label": "Build", "authority": "Build", "state": state}]}),
                    (_, "connected") => json!({"ok": true, "host": "Build", "entries": [{"name": "Project", "is_dir": true}]}),
                    _ => json!({"ok": false, "error": "“Build” isn’t connected in Olo Rex Client."}),
                });
            }
        });
        std::thread::spawn(move || {
            for program in manage.incoming() {
                let (mut program, mut asks) = (program.unwrap(), String::new());
                BufReader::new(&program).read_line(&mut asks).unwrap();
                assert_eq!(asks.trim(), r#"{"show":["hosts"]}"#);
                let mut told = told.lock().unwrap();
                let _ = writeln!(program, "{HOSTS}");
                told.push(program);
            }
        });
        role
    };
    let says = |state| {
        *stands.lock().unwrap() = state;
        for program in told.lock().unwrap().iter_mut() {
            let _ = writeln!(program, "{HOSTS}");
        }
    };

    // Nobody presses a button in a window here. The person does it all in
    // the client.
    shows(HostState::RexNotRunning, "Olo Rex Client isn’t running");
    let role = starts();
    shows(HostState::Connecting, "Connecting to “Build”…");
    lists(&list, "Build");
    says("reconnecting");
    shows(HostState::Reconnecting, "Connecting to “Build”…");
    says("disconnected");
    shows(HostState::Disconnected, "Build isn’t connected");
    // It quits, and nobody answers any more by the time its role goes.
    for socket in [&files, &manage] {
        std::fs::remove_file(socket).unwrap();
    }
    told.lock().unwrap().clear();
    drop(role);
    shows(HostState::RexNotRunning, "Olo Rex Client isn’t running");
    let _role = starts();
    shows(HostState::Disconnected, "Build isn’t connected");
    says("connected");
    lists(&window, "Project");
    window.close();
    list.close();
    ended.recv_timeout(lint::DRAWN_GUARD).expect("Tracker closed");
}

#[test]
fn an_armada_reveal_never_asks_the_rex_host_with_the_same_name() {
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    let _lint = lint::Lint::new();
    let address = "armada://Build/~/Report%20A";
    let read = std::thread::spawn(move || {
        let path = fs::rex_path(Path::new(address)).unwrap();
        let in_folder = olo_folder_view::remote::stat(&path).err().expect("the folder view has no Armada host");
        let armada = Shows::of([found(Path::new(address), false)]);
        let rex = found(Path::new("rex://Build/~/Report%20B"), false);
        (armada, rex, in_folder)
    });
    let mut requests = Vec::new();
    for _ in 0..3 {
        assert!(pending(&listener, 10000), "waiting for the Rex request");
        let req = answer(&listener, json!({"ok":true,"exists":true,"entry":{"name":"Report B","size":8}}));
        requests.push((req["op"].clone(), req["host"].clone(), req["path"].clone()));
        if req["path"] == "~/Report B" {
            break;
        }
    }
    let (shows, rex, in_folder) = read.join().unwrap();
    assert_eq!(requests, [(json!("stat"), json!("Build"), json!("~/Report B"))]);
    assert_eq!(rex, Found::File { folder: "rex://Build/~".into(), file: "rex://Build/~/Report%20B".into() });
    assert!(shows.folders.is_empty());
    let mut hub = Hub::new(Default::default(), None, Notifier::new(olo_kit::proxy(), "Tracker", APP_ID));
    let asked = hub.reveals.ask();
    let chain = hub.revealing.entry(asked).or_default().alerts.clone();
    hub.show(asked, shows, true);
    let (done, wait) = std::sync::mpsc::channel();
    chain.when_idle(move || done.send(()).unwrap());
    wait.recv_timeout(lint::DRAWN_GUARD).expect("the Armada address alert");
    let alerts = chain.alerts();
    assert_eq!(alerts.len(), 1);
    lint::settle(&alerts[0]);
    let words = lint::nodes(&alerts[0]).into_iter().filter_map(|n| n.name.map(|s| s.to_string())).collect::<Vec<_>>().join(" ");
    assert!(words.contains("Olo Agent Armada") && !words.contains("Rex") && words.contains(&in_folder), "{words}");
    alerts[0].close();
}

#[test]
fn a_rex_reveal_explains_hidden_files_and_selects_the_visible_ones() {
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    let _lint = lint::Lint::new();
    let mut hub = Hub::new(Default::default(), None, Notifier::new(olo_kit::proxy(), "Tracker", APP_ID));
    for (dir, show) in [("/docs", false), ("/src", true)] {
        shared().hidden.store(show, Ordering::Relaxed);
        let at = |name| fs::RexPath::new("Build", &format!("{dir}/{name}")).to_path_buf();
        let paths = [at(".notes"), at("Report")];
        let files = paths.clone();
        let read = std::thread::spawn(move || Shows::of(files.iter().map(|path| found(path, false))));
        for name in [".notes", "Report"] {
            assert!(pending(&listener, 10000));
            let request = answer(&listener, json!({"ok":true, "exists":true, "entry":{"name":name, "size":8}}));
            assert_eq!(request["path"], format!("{dir}/{name}"));
        }
        let asked = hub.reveals.ask();
        let chain = hub.revealing.entry(asked).or_default().alerts.clone();
        hub.show(asked, read.join().unwrap(), true);
        let mut entries = vec![json!({"name":"Report", "size":8})];
        if show {
            entries.push(json!({"name":".notes", "size":8}));
        }
        assert!(pending(&listener, 10000));
        let request = answer(&listener, json!({"ok":true, "entries":entries}));
        assert_eq!(request["hidden"], show);
        let window = hub.folder(hub.windows.last().unwrap().id).unwrap();
        lint::until_drawn(window, "the visible file", |view, _| !view.loading && !view.selected_paths().is_empty());
        let selected = lint::drawn(window, |cx| cx.update_main_view(|view: &mut FolderWin, _| view.selected_paths()).unwrap());
        assert!(selected.contains(&paths[1]));
        assert_eq!(selected.contains(&paths[0]), show);
        let (done, wait) = std::sync::mpsc::channel();
        chain.when_idle(move || done.send(()).unwrap());
        wait.recv_timeout(lint::DRAWN_GUARD).expect("the reveal alerts opened");
        let alerts = chain.alerts();
        assert_eq!(alerts.len(), usize::from(!show));
        for alert in alerts {
            let text = lint::nodes(&alert).into_iter().filter_map(|node| node.name.map(|s| s.to_string())).collect::<Vec<_>>().join(" ");
            assert!(text.contains(".notes") && text.contains("Show Hidden Files"), "{text}");
            alert.close();
        }
        window.close();
    }
}

#[test]
fn a_rex_reveal_keeps_the_source_through_the_listing_and_saves_the_normal_name() {
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    let _lint = lint::Lint::new();
    let mut hub = Hub::new(Default::default(), None, Notifier::new(olo_kit::proxy(), "Tracker", APP_ID));
    let host = format!("id:reveal:{:064x}:id:Build", 1);
    let item = fs::RexPath::new(&host, "/docs/Report 2.txt").to_path_buf();
    let entry = json!({"name":"Report 2.txt","size":8});
    let read = std::thread::spawn(move || found(&item, false));
    assert!(pending(&listener, 10000));
    let request = answer(&listener, json!({"ok":true, "host":host, "exists":true, "entry":entry}));
    assert_eq!(request["host"], host);
    let asked = hub.reveals.ask();
    hub.show(asked, Shows::of([read.join().unwrap()]), true);
    assert!(pending(&listener, 10000));
    let later = json!({"name":"Later", "size":10});
    let other = json!({"name":"Other", "size":11});
    let request = answer(&listener, json!({"ok":true, "host":"id:Build", "entries":[entry, later, other]}));
    assert_eq!(request["host"], host);
    assert_eq!(request["path"], "/docs");
    let shown = hub.windows.last().unwrap();
    let window = hub.folder(shown.id).unwrap();
    lint::until_drawn(window, "the original host’s folder", |view, _| !view.loading);
    let (path, selected) = lint::drawn(window, |cx| cx.update_main_view(|view: &mut FolderWin, _| (view.location(), view.selected_paths())).unwrap());
    let dir = fs::RexPath::new("id:Build", "/docs");
    assert_eq!(path, dir.to_path_buf());
    assert_eq!(selected, [dir.join("Report 2.txt").to_path_buf()]);
    assert_eq!(shown.path, Some(dir.to_path_buf()));
    let (id, window) = (shown.id, window.clone());

    // The same folder is already open, with old rows under both
    // requested names. Only the first connection answers this listing.
    let read = |stamp: u64, name: &str| {
        let host = format!("id:reveal:{stamp:064x}:id:Build");
        let item = fs::RexPath::new(&host, "/docs").join(name).to_path_buf();
        let stat = std::thread::spawn(move || found(&item, false));
        assert!(pending(&listener, 10000));
        let request = answer(&listener, json!({"ok":true, "host":host, "exists":true, "entry":{"name":name}}));
        assert_eq!(request["host"], host);
        stat.join().unwrap()
    };
    let asked = hub.reveals.ask();
    let chain = hub.revealing.entry(asked).or_default().alerts.clone();
    hub.show(asked, Shows::of([read(2, "Later"), read(3, "Other")]), true);
    assert_eq!(hub.windows.len(), 1);
    assert_eq!(hub.windows[0].id, id);
    assert!(pending(&listener, 10000), "a cached folder still needs the guarded listing");
    let waiting = lint::drawn(&window, |cx| cx.update_main_view(|view: &mut FolderWin, _| view.selected_paths()).unwrap());
    assert_eq!(waiting, selected, "the cached rows changed before the connection was checked");
    let request = answer(&listener, json!({"ok":true, "host":"id:Build", "entries":[later, other]}));
    assert_eq!(request["host"], format!("id:reveal:{:064x}:id:Build", 2));
    lint::until_drawn(&window, "the guarded relisting", |view, _| !view.loading);
    let files = lint::drawn(&window, |cx| cx.update_main_view(|view: &mut FolderWin, _| view.selected_paths()).unwrap());
    assert_eq!(files, [dir.join("Later").to_path_buf()]);
    let (done, wait) = std::sync::mpsc::channel();
    chain.when_idle(move || done.send(()).unwrap());
    wait.recv_timeout(lint::DRAWN_GUARD).expect("the changed host was reported");
    let alerts = chain.alerts();
    assert_eq!(alerts.len(), 1);
    alerts[0].close();
    window.close();
}

#[test]
fn a_rex_listing_and_stat_preserve_fractional_times_before_1970() {
    use serde_json::json;
    use std::time::{Duration, UNIX_EPOCH};

    let Some(listener) = private_rex() else { return };
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Docs", 720., 480.), |cx| FolderWin::new(1, fs::RexPath::new("Build", "/docs").to_path_buf(), ViewMode::List, false, cx));
    let earlier = json!({"name":"a.txt","mtime_secs":-1,"mtime_nanos":250_000_000});
    let later = json!({"name":"z.txt","mtime_secs":-1,"mtime_nanos":750_000_000});
    let coarse = json!({"name":"old.txt","mtime_secs":-60});
    let invalid = json!({"name":"invalid.txt","mtime_secs":5,"mtime_nanos":1_000_000_000});
    assert!(pending(&listener, 10000));
    assert_eq!(answer(&listener, json!({"ok":true,"entries":[earlier, later, coarse, invalid]}))["op"], "list");
    lint::until_drawn(&window, "the remote dates", |v, _| !v.loading);
    let rows = lint::drawn(&window, |cx| cx.update_main_view(|view: &mut FolderWin, _| view.entries.iter().map(|e| (e.name.clone(), e.modified)).collect::<Vec<_>>()).unwrap());
    window.close();
    // The newer file sorts first even though its name sorts last.
    let before = |ms| Some(UNIX_EPOCH - Duration::from_millis(ms));
    assert_eq!(rows, [("z.txt".to_owned(), before(250)), ("a.txt".to_owned(), before(750)), ("old.txt".to_owned(), before(60_000)), ("invalid.txt".to_owned(), None)]);

    let check_info = |entry, value: &str| {
        let win = olo_kit::open_window(WindowOptions::new("Info", 420., 380.), move |cx| InfoWin::new(2, entry, cx));
        let label = format!("{} {value}", olo_kit::words::tr("Modified:"));
        // Get Info records the labels when its canvas draws. A new
        // window can still be waiting for its first frame.
        lint::settle(&win);
        let nodes = lint::nodes(&win);
        win.close();
        assert!(
            nodes.iter().any(|n| n.name.as_deref() == Some(label.as_str()) && n.width > 0.),
            "missing {label:?} among {:?}",
            nodes.iter().filter_map(|node| node.name.as_deref()).collect::<Vec<_>>()
        );
    };
    let date = olo_kit_base::clock::full(-1, olo_kit_base::clock::twenty_four_hour());
    let local = fs::home().join("Local.txt");
    std::fs::File::create(&local).unwrap().set_modified(UNIX_EPOCH - Duration::from_millis(250)).unwrap();
    check_info(fs::entry(&local).unwrap(), &date);

    for (item, expected) in [(later, before(250)), (invalid, None), (json!({"name":"large.txt","mtime_secs":1,"mtime_nanos":4_294_967_297_u64}), None)] {
        let path = fs::RexPath::new("Build", "/docs").join(item["name"].as_str().unwrap());
        let read = std::thread::spawn(move || rex::stat(&path).unwrap());
        assert!(pending(&listener, 10000));
        assert_eq!(answer(&listener, json!({"ok":true,"exists":true,"entry":item}))["op"], "stat");
        let found = read.join().unwrap();
        let entry = found.entry.unwrap();
        assert_eq!(entry.modified, expected);
        assert_eq!(found.mtime_nanos, expected.map(|_| 750_000_000));
        check_info(entry, if expected.is_some() { &date } else { "—" });
    }
}

#[test]
fn a_rex_move_requires_valid_timestamps_for_the_link_itself() {
    use serde_json::json;

    let Some(listener) = private_rex() else { return };
    let _lint = lint::Lint::new();
    for bad in [None, Some("ctime_nanos"), Some("lstat_mtime_nanos"), Some("lstat_ctime_nanos")] {
        let mut entry = json!({
            "name":"link", "is_link":true, "ctime_secs":8, "ctime_nanos":1,
            "lstat_dev":5, "lstat_ino":9, "lstat_size":12,
            "lstat_mtime_secs":-1, "lstat_mtime_nanos":1, "lstat_ctime_secs":7, "lstat_ctime_nanos":1
        });
        if let Some(field) = bad {
            // Narrowing this to u32 would make it look like the valid 1 ns.
            entry[field] = 4_294_967_297_u64.into();
        }
        let read = std::thread::spawn(|| rex::stat(&fs::RexPath::new("Build", "/docs/link")).unwrap());
        assert!(pending(&listener, 10000));
        assert_eq!(answer(&listener, json!({"ok":true, "exists":true, "endpoint_id":"work", "entry":entry}))["op"], "stat");
        let found = read.join().unwrap();
        assert_eq!(found.ctime_nanos, (bad != Some("ctime_nanos")).then_some(1));
        assert_eq!(rex::RemoveExpect::from_stat(&found).is_ok(), matches!(bad, None | Some("ctime_nanos")), "{bad:?}");
    }
}

#[test]
fn a_rex_listing_keeps_the_real_replacement_character_and_counts_unreadable_names() {
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    let _lint = lint::Lint::new();
    let real = json!({"name":"note\u{fffd}.txt", "size":13, "lstat_dev":1, "lstat_ino":10});
    let alias = json!({"name":"note\u{fffd}.txt", "size":5, "lstat_dev":1, "lstat_ino":11});
    let plain = json!({"name":"plain.txt", "size":4});
    for old in [true, false] {
        let window = olo_kit::open_window(WindowOptions::new("Docs", 720., 480.), |cx| FolderWin::new(1, fs::RexPath::new("Build", "/docs").to_path_buf(), ViewMode::List, false, cx));
        let reply = if old { json!({"ok":true, "entries":[alias, real, plain]}) } else { json!({"ok":true, "omitted_names":1, "entries":[real, plain]}) };
        assert!(pending(&listener, 10000));
        assert_eq!(answer(&listener, reply)["op"], "list");
        let until = std::time::Instant::now() + lint::DRAWN_GUARD;
        let mut rows = loop {
            if pending(&listener, 10) {
                let check = answer(&listener, json!({"ok":true,"exists":true,"entry":real}));
                assert!(old && check["op"] == "stat", "{check}");
                assert_eq!(check["path"], "/docs/note\u{fffd}.txt");
            }
            if let Some(rows) = lint::drawn(&window, |cx| {
                cx.update_main_view(|view: &mut FolderWin, _| (!view.loading).then(|| view.entries.iter().map(|e| (e.name.clone(), e.size, e.ident)).collect::<Vec<_>>())).unwrap()
            }) {
                break rows;
            }
            assert!(std::time::Instant::now() < until, "waiting for the remote folder");
        };
        rows.sort();
        assert_eq!(rows, [("note\u{fffd}.txt".to_owned(), 13, Some((1, 10))), ("plain.txt".to_owned(), 4, None)]);
        assert!(lint::nodes(&window).iter().any(|node| node.name.as_ref().is_some_and(|s| s.contains("1 file couldn’t be read."))));
        window.close();
    }
}

#[test]
fn a_rex_rename_preserves_confirmed_refusals_but_never_retries_an_uncertain_outcome() {
    use rex::NameError::{Refused, Unconfirmed};
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    let rename = |reply| {
        let result = std::thread::spawn(|| rex::edit_name(Path::new("rex://Build/docs/Report%20A"), "Report B"));
        assert!(pending(&listener, 10000), "checking the source");
        let stat = answer(&listener, json!({"ok":true,"host":"Build","resolved":"/docs/Report A","exists":true,"entry":{"name":"Report A"}}));
        assert_eq!(stat, json!({"op":"stat","host":"Build","path":"/docs/Report A"}));
        assert!(pending(&listener, 10000), "waiting for the rename");
        let request = answer(&listener, reply);
        assert_eq!(request, json!({"op":"rename","host":"Build","from":"/docs/Report A","to":"/docs/Report B","unique":false}));
        result.join().unwrap()
    };
    let clash = "a file with that name already exists";
    assert!(matches!(rename(json!({"ok":false,"error":clash})), Err(Refused("That name is already in the destination folder."))));
    for refusal in [
        "the file system can’t move the file without risking an overwrite",
        "atomic no-replace rename is not supported on this filesystem",
        "atomic no-replace rename is not supported for directories on this filesystem",
    ] {
        assert!(matches!(rename(json!({"ok":false,"error":refusal})), Err(Refused("Renaming on this drive could replace another file."))));
    }
    let partial = "destination published at /docs/Report B, but removing source failed: Permission denied (os error 13)";
    for why in [partial, "Invalid argument (os error 22)", "Operation not supported (os error 95)"] {
        assert!(matches!(rename(json!({"ok":false,"error":why})), Err(Unconfirmed(detail)) if detail == why));
    }
    for reply in [
        json!({"error":clash}),
        json!({"ok":false,"cancelled":true,"error":clash}),
        json!({"ok":false,"host":"build","error":clash}),
        json!({"ok":true}),
        json!({"ok":true,"host":"Build","path":"/docs/Another"}),
    ] {
        assert!(matches!(rename(reply), Err(Unconfirmed(_))));
    }
    // A legacy host without identity fields can still rename a file.
    let (moved, change) = rename(json!({"ok":true,"host":"Build","path":"/docs/Report B"})).unwrap();
    assert_eq!(moved, Path::new("rex://Build/docs/Report%20B"));
    let (kind, sources, targets) = change.inverse().unwrap();
    let (send, done) = std::sync::mpsc::channel();
    let _job = ops::start(1, kind, sources, None, targets, move |o| send.send(o).unwrap());
    let refused = done.recv_timeout(Duration::from_secs(10)).expect("an unverified inverse must not contact the host");
    assert!(refused.error.is_some() && refused.stale_source && refused.moved.is_empty());
    assert!(!pending(&listener, 0));
}

#[test]
fn the_root_tilde_entry_cannot_open_home_but_a_tilde_inside_home_is_a_file() {
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    for (path, resolved) in [("~", "/home/kim"), ("/", "/")] {
        let listing = std::thread::spawn(move || rex::list(&fs::RexPath::new("Build", path), true));
        assert!(pending(&listener, 10000));
        let reply = json!({"ok":true, "resolved":resolved, "entries":[{"name":"~"}, {"name":"..foo"}]});
        let request = answer(&listener, reply);
        assert_eq!(request["path"], path);
        let result = listing.join().unwrap().unwrap();
        let paths: Vec<_> = result.entries.iter().map(|e| e.path.to_str().unwrap()).collect();
        if path == "/" {
            assert_eq!(paths, ["rex://Build/..foo"]);
            assert_eq!(result.omitted_names, 1);
        } else {
            assert_eq!(paths, ["rex://Build/home/kim/~", "rex://Build/home/kim/..foo"]);
            assert_eq!(result.omitted_names, 0);
        }
    }
}

#[test]
fn a_broken_rex_link_shows_its_status_and_checks_the_host_again_on_open() {
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    let listing = std::thread::spawn(|| fs::list(std::path::Path::new("rex://Build/docs"), false));
    let broken = json!({"name": "lost.txt", "is_link": true, "mode": 0o120777, "size": 12, "broken": true, "link_target": "/other/report.txt"});
    let old = json!({"name": "old.txt", "is_link": true, "mode": 0o120777, "size": 9});
    let good = json!({"name": "back.txt", "is_link": true, "mode": 0o100644, "size": 40});
    assert!(pending(&listener, 10000));
    let request = answer(&listener, json!({"ok": true, "entries": [broken, old, good]}));
    assert_eq!(request["op"], "list");
    let entries = listing.join().unwrap().unwrap();
    assert_eq!(entries.len(), 3);
    for entry in &entries[..2] {
        assert_eq!(entry.kind_text(), "Broken Link");
        assert_eq!(entry.size_text(), "—");
    }
    assert!(!entries[2].broken);

    for (mut entry, current) in entries.into_iter().zip([broken, old, good]) {
        // A target can disappear or return after the folder was listed.
        entry.broken = !entry.broken;
        let path = entry.path.clone();
        let read = std::thread::spawn(move || fs::reachable(vec![entry]));
        assert!(pending(&listener, 10000), "checking {path:?}");
        let request = answer(&listener, json!({"ok": true, "exists": true, "entry": current}));
        assert_eq!(request["op"], "stat");
        assert_eq!(request["host"], "Build");
        let (fine, unopened) = read.join().unwrap();
        if path.ends_with("back.txt") {
            assert_eq!(fine.len(), 1);
            assert!(!fine[0].broken && unopened.is_empty());
        } else {
            assert!(fine.is_empty());
            let alert = fs::cannot_open_text(&unopened).unwrap();
            assert!(alert.contains(path.to_str().unwrap()), "{alert}");
            if path.ends_with("lost.txt") {
                assert!(alert.contains("rex://Build/other") && alert.contains("report.txt"), "{alert}");
            } else {
                assert!(alert.contains("can’t be reached"), "{alert}");
            }
        }
    }
}

#[test]
fn opening_a_directory_link_after_its_target_is_gone_keeps_the_original_folder() {
    if !in_private_home() {
        return;
    }
    let _lint = lint::Lint::new();
    olo_folder_view::set_holder(holder::Tracker { hosted: false });
    let target = fs::home().join("Project");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, fs::home().join("Shortcut")).unwrap();
    let window = olo_kit::open_window(WindowOptions::new("Home", 720., 480.), |cx| FolderWin::new(1, fs::home(), ViewMode::List, false, cx));
    lint::until_drawn(&window, "the directory link", |view, _| view.entries.iter().any(|e| e.is_link && e.is_dir));
    std::fs::remove_dir(&target).unwrap();
    let folder = lint::drawn(&window, |cx| {
        cx.update_main_view(|view: &mut FolderWin, cx| {
            let item = view.entries.iter().find(|e| e.is_link).unwrap().clone();
            view.open(&item, cx);
            view.location()
        })
        .unwrap()
    });
    assert_eq!(folder, fs::home());
    let until = std::time::Instant::now() + lint::DRAWN_GUARD;
    loop {
        let alerts = olo_kit::ask_windows_with(until.saturating_duration_since(std::time::Instant::now()), |cx, to| {
            cx.flush_then(move |cx| {
                let tree = olo_kit::agent::tree(cx);
                if tree.nodes.iter().any(|node| node.name.as_ref().is_some_and(|s| s.contains("can’t be opened"))) {
                    let _ = to.send(());
                    cx.close_window();
                }
            });
        });
        if !alerts.is_empty() {
            break;
        }
        assert!(std::time::Instant::now() < until, "the missing target had no warning");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    window.close();
}

#[test]
fn the_rex_browser_keeps_hosts_with_the_same_label_distinct() {
    use serde_json::json;
    let Some(listener) = private_rex() else { return };
    let listing = std::thread::spawn(|| fs::list(std::path::Path::new("rex://"), false));
    assert!(pending(&listener, 10000), "waiting for the host list");
    let hosts = json!([
        {"label": "Build", "authority": "id:Prod", "state": "connected"},
        {"label": "Build", "authority": "id:prod", "state": "connected"},
        {"label": "Local", "authority": "id:far", "state": "connected"},
        {"label": "local", "authority": "id:other", "state": "connected"},
        {"label": "Old server", "state": "connected"}
    ]);
    assert_eq!(answer(&listener, json!({"ok": true, "hosts": hosts}))["op"], "hosts");
    let entries = listing.join().unwrap().unwrap();
    assert_eq!(entries.len(), 5);
    let (next, ended) = tracker();
    let mut windows = Vec::new();
    for (label, authority) in [("Build", "id:Prod"), ("Build", "id:prod"), ("Local", "id:far"), ("local", "id:other"), ("Old server", "Old server")] {
        let row = entries.iter().find(|e| e.path == fs::RexPath::new(authority, "/").to_path_buf()).unwrap_or_else(|| panic!("missing host {authority}"));
        assert!(row.label().contains(label) && row.label().contains(authority), "{}", row.label());
        // Tracker resolves a supplied path and opens a browser row by different routes.
        let path = row.path.clone();
        let resolved = std::thread::spawn(move || found(&path, false));
        assert!(pending(&listener, 10000), "waiting for stat on {authority}");
        let stat = answer(&listener, json!({"ok":true, "host":authority, "exists":true, "entry":{"is_dir":true}}));
        assert_eq!(stat["op"], "stat");
        assert_eq!(stat["host"], authority);
        assert_eq!(stat["path"], "/");
        assert!(matches!(resolved.join().unwrap(), Found::Folder(dir) if dir == row.path));

        // Keep earlier windows open. Reusing a same-named host's window would skip the listing.
        assert!(row.is_dir && fs::is_remote(&row.path));
        fs::open(row);
        let window = next.recv_timeout(lint::DRAWN_GUARD).expect("a separate window for the chosen host");
        assert!(pending(&listener, 10000), "waiting for list on {authority}");
        let list = answer(&listener, json!({"ok":true, "host":authority, "entries":[{"name":"Project","is_dir":true}]}));
        assert_eq!(list["op"], "list");
        assert_eq!(list["host"], authority);
        assert_eq!(list["path"], "/");
        lint::until_drawn(&window, "the selected host's folder", |view, _| !view.loading && !view.entries.is_empty());
        let (folder, child) = lint::drawn(&window, |cx| cx.update_main_view(|view: &mut FolderWin, _| (view.location(), view.entries[0].path.clone())).unwrap());
        assert_eq!(folder, row.path);
        assert_eq!(child, fs::RexPath::new(authority, "/Project").to_path_buf());
        windows.push(window);
    }
    for window in windows {
        window.close();
    }
    ended.recv_timeout(lint::DRAWN_GUARD).expect("Tracker closed");
}

#[test]
fn dragging_between_distinct_rex_hosts_offers_a_copy() {
    use olo_folder_view::items;
    use olo_kit::{DragAction, DropOffer};
    let from = fs::RexPath::new("id:Prod", "/src/Notes 1.txt").to_path_buf();
    let drag = items::offered(std::slice::from_ref(&from), false);
    let list = drag.types.iter().find(|(kind, _)| kind == "text/uri-list").unwrap();
    assert_eq!(olo_kit_base::files::uri_list_paths(std::str::from_utf8(&list.1).unwrap()), [from]);
    let offer = DropOffer { from_us: true, copy: drag.copy, move_: drag.move_, types: drag.types.into_iter().map(|(mime, _)| mime).collect(), ..Default::default() };
    let action = |to: &str| items::take_drop(&offer, std::path::Path::new(to)).unwrap().action;
    assert_eq!(action("rex://id:Prod/docs"), DragAction::Move);
    assert_eq!(action("rex://id:prod/docs"), DragAction::Copy);
    assert_eq!(action("armada://id:Prod/~/docs"), DragAction::Copy);
}

#[test]
fn an_unpromised_armada_copy_never_uses_rex_for_either_end() {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    let Some(listener) = private_rex() else { return };
    let here = std::env::current_dir().unwrap();
    let local = here.join("Notes");
    std::fs::write(&local, "old").unwrap();
    let to = here.join("Drop");
    std::fs::create_dir(&to).unwrap();
    let file = PathBuf::from("armada://Build/~/Notes");
    let folder = PathBuf::from("armada://Build/~/docs");
    let mut sent = Vec::new();
    let mut results = Vec::new();
    for (src, dst) in [(vec![file.clone()], to.clone()), (vec![local.clone()], folder.clone()), (vec![PathBuf::from("rex://Build/~/Notes")], folder), (vec![local.clone(), file], to.clone())] {
        let (send, done) = mpsc::channel();
        let _job = ops::start(1, ops::Kind::Copy, src, Some(dst), vec![], move |o| send.send(o).unwrap());
        let until = Instant::now() + Duration::from_secs(10);
        let result = loop {
            if let Ok(out) = done.try_recv() {
                break out;
            }
            assert!(Instant::now() < until, "waiting for the refused copy");
            if pending(&listener, 10) {
                let request = answer(&listener, serde_json::json!({"ok":false,"error":"not a Rex path"}));
                sent.push(request["op"].clone());
            }
        };
        results.push(result);
    }
    assert!(sent.is_empty(), "Tracker sent these requests for Armada addresses to Rex: {sent:?}");
    for result in results {
        assert!(result.error.as_deref().is_some_and(|s| s.contains("Olo Agent Armada")), "{:?}", result.error);
        assert!(result.created.is_empty() && result.moved.is_empty());
    }
    assert_eq!(std::fs::read(&local).unwrap(), b"old");
    assert!(std::fs::read_dir(&to).unwrap().next().is_none(), "part of a refused drop was copied");
}

#[test]
fn a_move_between_distinct_rex_hosts_never_renames_on_the_source() {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    let Some(listener) = private_rex() else { return };
    for kind in [ops::Kind::Move, ops::Kind::Copy] {
        let from = fs::RexPath::new("id:Prod", "/src/Notes.txt").to_path_buf();
        let to = fs::RexPath::new("id:prod", "/docs").to_path_buf();
        let (send, done) = mpsc::channel();
        let _job = ops::start(1, kind, vec![from], Some(to), vec![], move |o| send.send(o).unwrap());
        // The source has disappeared. A local operation on the first host
        // would put the file in the wrong place if it returned.
        let until = Instant::now() + Duration::from_secs(10);
        let mut asked = Vec::new();
        let result = loop {
            if let Ok(result) = done.try_recv() {
                break result;
            }
            assert!(Instant::now() < until, "waiting for {kind:?}");
            if pending(&listener, 10) {
                let request = answer(&listener, serde_json::json!({"ok": true, "exists": false}));
                asked.push(request["op"].as_str().unwrap().to_owned());
            }
        };
        assert!(asked.iter().any(|op| op == "stat") && !asked.iter().any(|op| op == "rename" || op == "copy_remote"), "{asked:?}");
        assert!(result.error.is_some() && result.moved.is_empty() && result.created.is_empty());
    }
}

#[test]
fn open_with_offers_the_local_copy_of_a_rex_file() {
    use std::{
        io::{BufRead, BufReader, Write},
        time::{Duration, Instant},
    };

    let Some(listener) = private_rex() else { return };
    listener.set_nonblocking(true).unwrap();
    let _lint = lint::Lint::new();
    let local = std::env::current_dir().unwrap().join("Cached copy.txt");
    std::fs::write(&local, "Notes").unwrap();
    let mut entry = fs::entry(&local).unwrap();
    entry.path = fs::RexPath::new("dev", "/Reports/Notes.txt").to_path_buf();
    entry.name = "Notes.txt".to_owned();
    open_with(olo_kit::open_with::OTHER, &[entry]);

    // The chooser names the file it would hand to the selected app.
    // Give the copy a different name so the two paths are distinguishable.
    let until = Instant::now() + lint::DRAWN_GUARD;
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["op"], "read_to_cache");
                assert_eq!(request["path"], "/Reports/Notes.txt");
                writeln!(stream, "{}", serde_json::json!({"ok": true, "local": local})).unwrap();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("the private Rex socket: {e}"),
        }
        let names = olo_kit::ask_windows_with(until.saturating_duration_since(Instant::now()), |cx, to| {
            cx.flush_then(move |cx| {
                if let Some(name) = olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "CheckBox").and_then(|n| n.name) {
                    let _ = to.send(name);
                    cx.close_window();
                }
            });
        });
        if let Some(name) = names.first() {
            assert!(name.contains("Cached copy.txt"), "the chooser offered {name:?}");
            break;
        }
        assert!(Instant::now() < until, "Open With did not show its choice");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn restoring_remote_columns_lists_one_folder_at_a_time_and_keeps_the_selection() {
    use std::{
        io::{BufRead, BufReader, Write},
        time::Duration,
    };
    let Some(listener) = private_rex() else { return };
    let _lint = lint::Lint::new();
    let at = |path| fs::RexPath::new("dev", path).to_path_buf();
    let final_dir = at("/src/lib/tests");
    let selected = at("/src/lib/tests/input.txt");
    let folder = final_dir.clone();
    let file = selected.clone();
    let window = olo_kit::open_window(WindowOptions::new("Files", 820., 420.), move |cx| {
        let mut view = FolderWin::new(1, at("/src"), ViewMode::Columns, false, cx);
        view.restore_columns(Some(&folder), &[file]);
        view
    });
    for (path, name, is_dir) in [("/src", "lib", true), ("/src/lib", "tests", true), ("/src/lib/tests", "input.txt", false)] {
        assert!(pending(&listener, 10000), "waiting for {path}");
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["op"], "list");
        assert_eq!(request["path"], path);
        assert!(!pending(&listener, 50), "another request arrived before {path} was listed");
        writeln!(stream, "{}", serde_json::json!({"ok": true, "entries": [{"name": name, "is_dir": is_dir}]})).unwrap();
    }
    lint::until_drawn(&window, "the file in the last column", move |v, _| v.location() == final_dir && v.selected_paths() == std::slice::from_ref(&selected));
    window.close();
}

impl View for Host {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().child(&self.pane)
    }
}

fn in_private_home() -> bool {
    // The folder starts at Home. Run this test alone with its own Home,
    // settings and sockets, without changing other tests' environment.
    let mut folder = None;
    lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let scratch = folder.insert(test_dir::new("folder-pane-"));
        let home = scratch.path().join("Home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("Private note"), "Friday").unwrap();
        child
            .env_clear()
            .env("HOME", &home)
            .env("TMPDIR", scratch.path())
            .env("XDG_RUNTIME_DIR", scratch.path())
            .env("XDG_STATE_HOME", scratch.path().join("state"))
            .env("XDG_CONFIG_HOME", scratch.path().join("config"))
            .env("XDG_CACHE_HOME", scratch.path().join("cache"))
            .env("XDG_DATA_HOME", scratch.path().join("data"))
            .env("OLO_POOL_PORT", "0");
    })
    .is_none()
}

type Release = std::sync::mpsc::Sender<()>;
static READING: std::sync::OnceLock<std::sync::mpsc::Sender<Release>> = std::sync::OnceLock::new();

pub(super) fn hold_disk() -> std::sync::mpsc::Receiver<Release> {
    let (reading, held) = std::sync::mpsc::channel();
    READING.set(reading).unwrap();
    held
}

/// Hold a local file operation until the hub answers another message.
pub(super) fn before_disk() {
    if let Some(reading) = READING.get() {
        let (release, held) = std::sync::mpsc::channel();
        reading.send(release).unwrap();
        held.recv_timeout(std::time::Duration::from_secs(30)).expect("the test released the disk");
    }
}

#[test]
fn a_slow_local_open_keeps_the_tracker_hub_responsive() {
    if !in_private_home() {
        return;
    }
    use std::{sync::mpsc, time::Duration};
    struct Ping;
    let held = hold_disk();
    let (answer, heard) = mpsc::channel();
    let (opened, folder) = mpsc::channel();
    let (renamed, finished) = mpsc::channel();
    let (closed, gone) = mpsc::channel();
    let ended = lint::program_that_ends(move |app| {
        olo_folder_view::set_holder(holder::Tracker { hosted: false });
        let mut hub = Hub::new(Default::default(), None, Notifier::new(olo_kit::proxy(), "Tracker", APP_ID));
        let mut opened = Some(opened);
        olo_kit::message_handler(app, move |message, _| {
            if message.is::<Ping>() {
                let _ = answer.send(HostedFolders::busy());
                return;
            }
            if matches!(message.downcast_ref::<ToHub>(), Some(ToHub::Asked(FolderAsk::Closed(_)))) {
                let _ = closed.send(());
            }
            let completed = matches!(message.downcast_ref::<ToHub>(), Some(ToHub::Renamed { .. }));
            hub.message(message);
            if completed {
                let _ = renamed.send(HostedFolders::busy());
            }
            if let Some(Shown { id, win: Win::Folder(window), .. }) = hub.windows.first()
                && let Some(send) = opened.take()
            {
                let _ = send.send((*id, window.clone()));
            }
        });
    });
    let check = |last: Option<&WindowHandle<FolderWin>>| {
        let release = held.recv_timeout(Duration::from_secs(10)).expect("the disk operation started");
        if let Some(window) = last {
            window.close();
            gone.recv_timeout(Duration::from_secs(10)).expect("the last folder closed");
        }
        olo_kit::proxy().send(Ping);
        let reply = heard.recv_timeout(Duration::from_secs(5));
        release.send(()).unwrap();
        assert_eq!(reply.expect("the hub stopped answering until the disk replied"), last.is_some());
    };
    olo_kit::proxy().send(Launch::new(vec![fs::home().join("missing").into_os_string().into_string().unwrap()], None));
    check(None);
    to_hub(FolderAsk::Open { path: fs::home(), from: None });
    check(None);
    let (id, window) = folder.recv_timeout(Duration::from_secs(10)).expect("the requested folder opened");
    let old = fs::home().join("Private note");
    olo_folder_view::holder().rename_local(id, old.clone(), "Plans".into(), 1);
    check(Some(&window));
    assert!(!finished.recv_timeout(Duration::from_secs(10)).expect("the rename finished"));
    assert!(!old.exists());
    assert_eq!(std::fs::read(fs::home().join("Plans")).unwrap(), b"Friday");
    ended.recv_timeout(Duration::from_secs(10)).expect("Tracker closed");
}

#[test]
fn a_hosted_folder_has_tracker_menus_and_keeps_paths_out_of_script_events() {
    if !in_private_home() {
        return;
    }

    let _lint = lint::Lint::new();
    olo_folder_view::set_holder(holder::Tracker { hosted: true });
    let window = olo_kit::open_window(WindowOptions::new("Tracker (otalk)", 720., 480.), |cx: &mut Cx<Host>| {
        let pane = cx.new_view(FolderPane::embedded);
        cx.subscribe(&pane, |host, event: &String, _| host.changes.push(event.clone()));
        cx.subscribe(&pane, |host, event: &NewFolderWindow, _| host.opened = Some(event.0.clone()));
        Host { pane, changes: vec![], opened: None }
    });
    lint::until_drawn(&window, "the home folder", |host, cx| host.pane.read(cx).entries.iter().any(|e| e.path.ends_with("Private note")));
    let (menus, accepted, saved) = lint::drawn(&window, |cx| {
        cx.update_main_view(|host: &mut Host, cx| {
            host.pane.update(cx, |folder, cx| {
                folder.configure("list", true, cx);
                let menus = folder.otalk_menus(cx).iter().flat_map(|menu| menu.entries("").entries).collect::<Vec<_>>();
                let accepted = ["trash", "go-to:/", "go-place:/not-a-real-place", "otalk:open", "view-mini", "navigator", "new"].map(|cmd| folder.otalk_command(cmd, cx));
                folder.configure("list", true, cx);
                (menus, accepted, folder.opaque_state().unwrap())
            })
        })
        .unwrap()
    });
    for command in ["new-folder", "open", "quick-look", "info", "rename", "duplicate", "undo", "view-list", "view-icons", "view-columns", "view-mini", "navigator", "back", "forward"] {
        assert!(menus.iter().any(|item| item.command == command), "Missing {command}");
    }
    assert_eq!(accepted, [false, false, false, false, true, true, true]);
    lint::until_drawn(&window, "a trusted new window request", |host, _| host.opened.is_some());
    let (changes, opened) = lint::drawn(&window, |cx| cx.update_main_view(|host: &mut Host, _| (host.changes.clone(), host.opened.clone().unwrap())).unwrap());
    assert!(changes.iter().all(|s| matches!(s.as_str(), "navigated" | "mini" | "navigator-off")));
    assert!(changes.iter().any(|s| s == "mini"));
    assert!(changes.iter().any(|s| s == "navigator-off"));
    for raw in [saved, opened] {
        let kept: SavedFolder = serde_json::from_str(&raw).unwrap();
        assert_eq!(kept.root_path(), fs::home());
        assert_eq!(kept.view, ViewMode::MiniIcons);
        let (view, navigator) = lint::drawn(&window, move |cx| {
            cx.update_main_view(|_: &mut Host, cx| {
                let sibling = cx.new_view(|cx| FolderPane::restored(&raw, cx));
                sibling.update(cx, |folder, cx| {
                    folder.configure("columns", true, cx);
                    let checked = folder.otalk_menus(cx).into_iter().flat_map(|menu| menu.entries("").entries).any(|item| item.command == "navigator" && item.checked);
                    (folder.view, checked)
                })
            })
            .unwrap()
        });
        assert_eq!(view, ViewMode::MiniIcons);
        assert!(!navigator);
    }
    // A personal app can keep its list in one mode and show its own
    // navigation commands, or just the file view with no surrounding UI.
    use olo_kit::parts::Part;
    let leaf = |kind: &str| Part { kind: kind.into(), ..Part::default() };
    let mut items = leaf("FolderItems");
    items.props.insert("fixed".into(), true.into());
    let mut navigator = leaf("FolderNavigator");
    navigator.children = vec![leaf("FolderHome"), leaf("FolderLocation"), leaf("FolderQuickLook"), leaf("FolderInfo")];
    let mut count = leaf("FolderStatus");
    count.children.push(leaf("FolderCount"));
    let inspection = Part { children: vec![count, navigator, items.clone()], ..leaf("FolderModel") };
    let (mode, other, root) = lint::drawn(&window, move |cx| {
        cx.update_main_view(|h: &mut Host, cx| {
            h.pane.update(cx, |folder, cx| {
                folder.set_composition(Some(Arc::new(inspection)), cx);
                folder.configure("list", false, cx);
                folder.configure("list", true, cx);
                let other = folder.otalk_command("view-icons", cx);
                (folder.view, other, folder.opaque_state().unwrap())
            })
        })
        .unwrap()
    });
    assert_eq!(mode, ViewMode::List);
    assert!(!other);
    let kept: SavedFolder = serde_json::from_str(&root).unwrap();
    assert_eq!(kept.root_path(), fs::home());
    let controls = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    let nodes = controls();
    let button = |name: &str| nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).unwrap();
    let location = nodes.iter().find(|n| n.name.as_deref().is_some_and(|s| s.starts_with("Path: "))).unwrap();
    assert!(!location.clickable);
    assert!(button("Home").x < location.x && location.x < button("Quick Look").x);
    assert!(button("Quick Look").x < button("Get Info").x);
    assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Back")));
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("1 item") && n.y < location.y));

    let minimal = Part { children: vec![items], ..leaf("FolderModel") };
    window.update(move |h, cx| h.pane.update(cx, |folder, cx| folder.set_composition(Some(Arc::new(minimal)), cx)));
    let nodes = controls();
    assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("Private note"))));
    assert!(!nodes.iter().any(|n| matches!(n.name.as_deref(), Some("Home" | "1 item" | "Quick Look" | "Get Info"))));
    let events = lint::drawn(&window, |cx| cx.update_main_view(|h: &mut Host, _| h.changes.clone()).unwrap());
    assert!(events.iter().all(|s| matches!(s.as_str(), "navigated" | "mini" | "list" | "navigator-off" | "navigator-on")));
    window.close();
}

#[test]
fn a_rex_rename_undo_allows_edits_but_leaves_a_reused_file_number_alone() {
    use serde_json::{Value, json};
    let Some(listener) = private_rex() else { return };
    let stat = |name: &str, changed: u32, born: u32| {
        json!({"ok":true,"host":"Build","endpoint_id":"private","resolved":format!("/docs/{name}"),"exists":true,
            "entry":{"name":name,"lstat_dev":8,"lstat_ino":41,"lstat_ctime_secs":10,"lstat_ctime_nanos":changed,
                "lstat_btime_secs":-1,"lstat_btime_nanos":born}})
    };
    let respond = |expected: Value, reply: Value| {
        assert!(pending(&listener, 10000), "waiting for {expected}");
        assert_eq!(answer(&listener, reply), expected);
    };
    let check = |name: &str| json!({"op":"stat","host":"Build","path":format!("/docs/{name}")});
    let moved = |from: &str, to: &str| {
        respond(
            json!({"op":"rename","host":"Build","from":format!("/docs/{from}"),"to":format!("/docs/{to}"),"unique":false,"expect_endpoint":"private"}),
            json!({"ok":true,"host":"Build","path":format!("/docs/{to}"),"endpoint_id":"private"}),
        );
    };
    let start = |reply| {
        let (send, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(rex::edit_name(Path::new("rex://Build/docs/old"), "new")).unwrap());
        respond(check("old"), reply);
        result
    };
    let mut incomplete = stat("old", 1, 0);
    incomplete["entry"].as_object_mut().unwrap().remove("lstat_btime_nanos");
    let absent = json!({"ok":true,"host":"Build","endpoint_id":"private","resolved":"/docs/old","exists":false});
    for reply in [incomplete, stat("old", 1, 1_000_000_000), absent.clone()] {
        assert!(start(reply).recv_timeout(Duration::from_secs(10)).unwrap().is_err());
        assert!(!pending(&listener, 0), "a missing or malformed stat caused a write");
    }
    for (at_publication, replaced) in [(true, true), (false, true), (false, false)] {
        let result = start(stat("old", 1, 0));
        moved("old", "new");
        respond(check("new"), stat("new", 2, u32::from(at_publication)));
        let (_, change) = result.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        let (kind, sources, targets) = change.inverse().unwrap();
        let (send, done) = std::sync::mpsc::channel();
        let _job = ops::start(1, kind, sources, None, targets, move |o| send.send(o).unwrap());
        if !at_publication {
            respond(check("old"), absent.clone());
            respond(check("new"), stat("new", 3, u32::from(replaced)));
        }
        if !replaced {
            moved("new", "old");
            respond(check("old"), stat("old", 4, 0));
        }
        let outcome = done.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(outcome.rename_question.is_none(), "the original file was identified");
        assert_eq!(outcome.stale_source, replaced);
        assert_eq!(outcome.error.is_some(), replaced);
        assert_eq!(outcome.moved.is_empty(), replaced);
        assert!(!pending(&listener, 0));
    }
}

#[test]
fn rex_undo_and_redo_follow_the_moved_link_only_on_the_original_host() {
    use ops::{Kind, Targets};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};

    let Some(listener) = private_rex() else { return };
    let at = |path: &str| fs::RexPath::new("Build", path).to_path_buf();
    let mut files = HashMap::from([("/in/one".to_owned(), (7_u64, 11_u64)), ("/in/two".to_owned(), (7, 12)), ("/in/three".to_owned(), (7, 13)), ("/in/four".to_owned(), (7, 14))]);
    // All four links point to the same file. Only lstat tells them apart.
    let run = |(kind, sources, targets): (Kind, Vec<PathBuf>, Targets), files: &mut HashMap<String, (u64, u64)>, fault: &str| {
        let (tx, rx) = std::sync::mpsc::channel();
        let dest = (kind == Kind::Move).then(|| at("/out"));
        let _job = ops::start(1, kind, sources, dest, targets, move |o| tx.send(o).unwrap());
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(out) = rx.try_recv() {
                return out;
            }
            assert!(Instant::now() < end, "waiting for {kind:?} on the private Rex socket");
            if !pending(&listener, 10) {
                continue;
            }
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["host"], "Build");
            let host = if fault == "other host" { "other" } else { "build" };
            let endpoint = format!("v2|au=sam|u=sam|h=Build|p=22|s=|vh={host}|vp=22|k=fixture");
            // The account's home moved after the original operation.
            let resolve = |key: &str| {
                let raw = request[key].as_str().unwrap();
                if raw == "~/one" { if kind == Kind::Move { "/in/one" } else { "/later/one" } } else { raw }
            };
            let mut reply = json!({"ok":true, "host":"Build", "endpoint_id":endpoint});
            match request["op"].as_str().unwrap() {
                "stat" => {
                    let path = resolve("path");
                    reply["resolved"] = json!(path);
                    reply["exists"] = json!(files.contains_key(path));
                    if let Some(&(dev, ino)) = files.get(path) {
                        let changed = if fault == "new change time" {
                            4
                        } else if path.starts_with("/out/") {
                            2
                        } else {
                            3
                        };
                        let name = path.rsplit('/').next().unwrap();
                        reply["entry"] = json!({"name":name, "is_link":true, "is_dir":false, "dev":1, "ino":9, "size":4, "mode":33188,
                            "link_target":"/same", "lstat_dev":dev, "lstat_ino":ino, "lstat_size":5, "lstat_mtime_secs":1,
                            "lstat_mtime_nanos":0, "lstat_ctime_secs":changed, "lstat_ctime_nanos":0});
                        if fault == "partial stat" {
                            reply["entry"].as_object_mut().unwrap().remove("lstat_ino");
                        }
                    }
                }
                "rename" => {
                    assert!(fault.is_empty(), "a failed identity check must not send a rename");
                    assert_eq!(request["expect_endpoint"], endpoint);
                    let from = resolve("from");
                    let to = resolve("to");
                    assert!(!files.contains_key(to));
                    let moved = files.remove(from).unwrap();
                    files.insert(to.to_owned(), moved);
                    reply["path"] = json!(to);
                }
                op => panic!("unexpected Rex operation {op}"),
            }
            writeln!(stream, "{reply}").unwrap();
        }
    };
    let names = ["~/one", "/in/two", "/in/three", "/in/four"].map(at).to_vec();
    let moved = run((Kind::Move, names, Targets::Paths(Vec::new())), &mut files, "");
    assert!(moved.error.is_none(), "{:?}", moved.error);
    let mut history = undo::History::default();
    undo::finish(&mut history, None, undo::Purpose::Do, "Move".into(), Kind::Move, &moved);
    let turn = |history: &mut undo::History<undo::Change>, files: &mut HashMap<String, (u64, u64)>, redo: bool, fault: &str| {
        let step = if redo { history.take_redo() } else { history.take_undo() }.unwrap();
        let purpose = if redo { undo::Purpose::Redo } else { undo::Purpose::Undo };
        let outcome = run(step.change.inverse().unwrap(), files, fault);
        undo::finish(history, Some(step.change), purpose, step.name, Kind::PutBack, &outcome);
        outcome
    };
    for reason in ["other host", "partial stat", "occupied"] {
        if reason == "occupied" {
            files.insert("/in/one".into(), (7, 91));
        }
        let refused = turn(&mut history, &mut files, false, reason);
        assert!(refused.error.is_some() && refused.moved.is_empty());
        assert_eq!(history.next_undo().unwrap().change.inverse().unwrap().1.len(), 4);
    }
    files.remove("/in/one");
    files.insert("/out/two".into(), (7, 99));
    let partly = turn(&mut history, &mut files, false, "");
    assert!(partly.error.is_some());
    assert_eq!(partly.moved, [(at("/out/one"), at("/in/one"))]);
    assert_eq!(files["/out/two"], (7, 99));
    assert_eq!(history.next_undo().unwrap().change.inverse().unwrap().1, [at("/out/three"), at("/out/four")]);
    let uncertain = turn(&mut history, &mut files, false, "new change time");
    assert!(uncertain.error.is_some() && uncertain.moved.is_empty());
    assert_eq!(history.next_undo().unwrap().change.inverse().unwrap().1, [at("/out/four")]);
    files.remove("/out/four");
    let missing = turn(&mut history, &mut files, false, "");
    assert!(missing.error.is_some() && history.next_undo().is_none());
    assert_eq!(history.next_redo().unwrap().change.inverse().unwrap().1, [at("/in/one")]);
    files.insert("/in/one".into(), (8, 11));
    let refused = turn(&mut history, &mut files, true, "");
    assert!(refused.error.is_some() && history.next_redo().is_none());
    assert_eq!(files["/in/one"], (8, 11));
    assert!(!files.contains_key("/out/one"));
}

#[test]
fn stopping_a_rex_move_interrupts_checks_but_keeps_a_confirmed_move() {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};

    let Some(listener) = private_rex() else { return };
    let next = |expected: Value| {
        assert!(pending(&listener, 10000), "waiting for {expected}");
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut line = String::new();
        BufReader::new(&mut stream).read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), expected);
        stream
    };
    let original = PathBuf::from("rex://Build/in/draft");
    let moved = PathBuf::from("rex://Build/out/draft");
    let source = json!({"ok":true,"host":"Build","endpoint_id":"private","resolved":"/in/draft","exists":true,
        "entry":{"name":"draft","lstat_dev":8,"lstat_ino":41,"lstat_ctime_secs":10,"lstat_ctime_nanos":0}});
    let published = json!({"ok":true,"host":"Build","endpoint_id":"private","path":"/out/draft"});
    for stop in ["source", "rename", "destination"] {
        let (send, done) = std::sync::mpsc::channel();
        let job = ops::start(1, ops::Kind::Move, vec![original.clone()], Some("rex://Build/out".into()), vec![], move |o| send.send(o).unwrap());
        let mut peer = next(json!({"op":"stat","host":"Build","path":"/in/draft"}));
        if stop != "source" {
            writeln!(peer, "{source}").unwrap();
            peer = next(json!({"op":"rename","host":"Build","from":"/in/draft","to":"/out/draft","unique":true,"expect_endpoint":"private"}));
            if stop == "destination" {
                writeln!(peer, "{published}").unwrap();
                peer = next(json!({"op":"stat","host":"Build","path":"/out/draft"}));
            }
        }
        job.request_cancel();
        if stop == "rename" {
            writeln!(peer, "{published}").unwrap();
        }
        // Leave the requested stat unanswered until the worker stops.
        let out = done.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| panic!("Stop waited for the {stop} reply"));
        assert!(out.cancelled && out.error.is_none(), "{stop}: {out:?}");
        if stop == "source" {
            assert!(out.moved.is_empty() && out.created.is_empty());
        } else {
            assert_eq!(out.moved, [(original.clone(), moved.clone())]);
            assert_eq!(out.created, [moved.clone()]);
            assert_eq!(out.identities, [undo::Identity::Unverified]);
        }
        assert!(!pending(&listener, 0), "Stop started another request");
        drop(peer);
    }
}

#[test]
fn rex_undo_rename_checks_the_warned_file_again_and_never_replays_a_lost_reply() {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader};

    let Some(listener) = private_rex() else { return };
    let respond = |expected: Value, reply: Value| {
        assert!(pending(&listener, 10000), "waiting for {expected}");
        assert_eq!(answer(&listener, reply), expected);
    };
    let check = |name: &str| json!({"op":"stat","host":"Build","path":format!("/docs/{name}")});
    let absent = |name: &str| json!({"ok":true,"host":"Build","endpoint_id":"private","resolved":format!("/docs/{name}"),"exists":false});
    let request = |from: &str, to: &str| json!({"op":"rename","host":"Build","from":format!("/docs/{from}"),"to":format!("/docs/{to}"),"unique":false,"expect_endpoint":"private"});
    let moved = |name: &str| json!({"ok":true,"host":"Build","endpoint_id":"private","path":format!("/docs/{name}")});
    for older in [false, true] {
        let stat = |name: &str, stamp: i64| {
            let mut reply = absent(name);
            reply["exists"] = json!(true);
            reply["entry"] = json!({"name":name,"is_link":false,"is_dir":false,"mode":33188,"size":19,"mtime_secs":stamp,"mtime_nanos":0});
            if !older {
                reply["entry"]["lstat_dev"] = json!(8);
                reply["entry"]["lstat_ino"] = json!(41);
                reply["entry"]["lstat_ctime_secs"] = json!(stamp);
                reply["entry"]["lstat_ctime_nanos"] = json!(0);
            }
            reply
        };
        let (tx, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(rex::edit_name(Path::new("rex://Build/docs/old"), "new")).unwrap());
        respond(check("old"), stat("old", 1));
        respond(request("old", "new"), moved("new"));
        respond(check("new"), stat("new", 2));
        let (_, change) = result.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        let start = |approval: Option<ops::Targets>, destination, observed| {
            let (kind, sources, targets) = change.inverse().unwrap();
            let (send, done) = std::sync::mpsc::channel();
            let _job = ops::start(1, kind, sources, None, approval.unwrap_or(targets), move |o| send.send(o).unwrap());
            respond(check("old"), destination);
            respond(check("new"), observed);
            move || done.recv_timeout(Duration::from_secs(10)).unwrap()
        };
        let ask = |stamp| {
            let outcome = start(None, absent("old"), stat("new", stamp))();
            assert!(outcome.moved.is_empty() && outcome.error.is_none() && !outcome.stale_source);
            assert!(!pending(&listener, 0));
            let question = outcome.rename_question.unwrap();
            assert!(question.identity_uncertain());
            assert_eq!(question.destination_risk(), older);
            question.approved()
        };
        // Without a file number, even unchanged size and date need an answer.
        let first = ask(if older { 2 } else { 3 });
        let refused = start(Some(first), absent("old"), stat("new", 4))();
        assert!(refused.moved.is_empty() && refused.error.is_some() && !refused.stale_source && refused.rename_question.is_none());
        let mut elsewhere = stat("new", 4);
        elsewhere["endpoint_id"] = json!("another");
        let denied = start(Some(ask(4)), absent("old"), elsewhere)();
        assert!(denied.moved.is_empty() && denied.error.is_some() && denied.rename_question.is_none());
        let occupied = start(Some(ask(4)), stat("old", 4), stat("new", 4))();
        assert!(occupied.error.is_some() && occupied.moved.is_empty() && !occupied.stale_source && occupied.rename_question.is_none());
        if older {
            let mut link = stat("new", 4);
            link["entry"]["is_link"] = json!(true);
            let refused = start(None, absent("old"), link)();
            assert!(refused.error.is_some() && refused.moved.is_empty() && refused.rename_question.is_none());
        }
        // The profile can change after both stat replies. A definite
        // refusal before dispatch keeps Undo and needs a fresh answer.
        let blocked = start(Some(ask(4)), absent("old"), stat("new", 4));
        respond(request("new", "old"), json!({"ok":false,"error":"ssh error: the SSH endpoint changed before rename"}));
        let denied = blocked();
        assert!(denied.error.is_some() && !denied.stale_source && denied.moved.is_empty() && denied.rename_question.is_none());
        let finish = start(Some(ask(4)), absent("old"), stat("new", 4));
        let mut history = undo::History::default();
        if older {
            respond(request("new", "old"), moved("old"));
            respond(check("old"), stat("old", 4));
        } else {
            assert!(pending(&listener, 10000));
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), request("new", "old"));
            // The host may have moved the file before its reply was lost.
        }
        let outcome = finish();
        undo::finish(&mut history, Some(change), undo::Purpose::Undo, "Rename".into(), ops::Kind::PutBack, &outcome);
        assert!(history.next_undo().is_none());
        assert_eq!(history.next_redo().is_some(), older);
        assert_eq!(outcome.stale_source, !older);
        assert_eq!(outcome.error.is_some(), !older);
        assert_eq!(outcome.moved.len(), usize::from(older));
        assert!(!pending(&listener, 0));
    }
}
