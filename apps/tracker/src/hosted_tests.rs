use super::*;
use olo_kit::{Child, Cx, Element, ParentElement as _, Styled as _, View, div, lint};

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
    let mut scratch = None;
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let home = scratch.insert(test_dir::with_limit("rex-folder-", 100)).path();
        child.env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).env("OLO_REX_FILES_SOCKET", home.join("files")).current_dir(home);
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
    use std::io::{BufRead, BufReader, Write};
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    let request = serde_json::from_str(&line).unwrap();
    writeln!(stream, "{reply}").unwrap();
    request
}

#[test]
fn the_rex_browser_keeps_hosts_with_the_same_label_distinct() {
    let Some(listener) = private_rex() else { return };
    let listing = std::thread::spawn(|| fs::list(std::path::Path::new("rex://"), false));
    assert!(pending(&listener, 10000), "waiting for the host list");
    let hosts = serde_json::json!([
        {"label": "Build", "authority": "id:Prod", "state": "connected"},
        {"label": "Build", "authority": "id:prod", "state": "connected"},
        {"label": "local", "authority": "id:other", "state": "connected"},
        {"label": "Old server", "state": "connected"}
    ]);
    assert_eq!(answer(&listener, serde_json::json!({"ok": true, "hosts": hosts}))["op"], "hosts");
    let entries = listing.join().unwrap().unwrap();
    assert_eq!(entries.len(), 4);
    for (label, authority) in [("Build", "id:Prod"), ("Build", "id:prod"), ("local", "id:other"), ("Old server", "Old server")] {
        let row = entries.iter().find(|e| e.path == fs::RexPath::new(authority, "/").to_path_buf()).unwrap_or_else(|| panic!("missing host {authority}"));
        assert!(row.label().contains(label) && row.label().contains(authority), "{}", row.label());
    }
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

/// Hold a local lookup until the hub answers another message.
pub(super) fn before_open() {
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
    let (reading, held) = mpsc::channel();
    READING.set(reading).unwrap();
    let (answer, heard) = mpsc::channel();
    let (opened, folder) = mpsc::channel();
    let ended = lint::program_that_ends(move |app| {
        olo_folder_view::set_holder(holder::Tracker { hosted: false });
        let mut hub = Hub::new(Default::default(), None, Notifier::new(olo_kit::proxy(), "Tracker", APP_ID));
        let mut opened = Some(opened);
        olo_kit::message_handler(app, move |message, _| {
            if message.is::<Ping>() {
                let _ = answer.send(());
                return;
            }
            hub.message(message);
            if let Some(Shown { win: Win::Folder(window), .. }) = hub.windows.first()
                && let Some(send) = opened.take()
            {
                let _ = send.send(window.clone());
            }
        });
    });
    let check = || {
        let release = held.recv_timeout(Duration::from_secs(10)).expect("the disk lookup started");
        olo_kit::proxy().send(Ping);
        let reply = heard.recv_timeout(Duration::from_secs(5));
        release.send(()).unwrap();
        reply.expect("the hub stopped answering until the disk replied");
    };
    olo_kit::proxy().send(Launch::new(vec![fs::home().join("missing").into_os_string().into_string().unwrap()], None));
    check();
    to_hub(FolderAsk::Open { path: fs::home(), from: None });
    check();
    folder.recv_timeout(Duration::from_secs(10)).expect("the requested folder opened").close();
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
