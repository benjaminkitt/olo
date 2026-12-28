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

impl View for Host {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div().size_full().child(&self.pane)
    }
}

#[test]
fn a_hosted_folder_has_tracker_menus_and_keeps_paths_out_of_script_events() {
    // The folder starts at Home. Run this test alone with its own Home,
    // settings and sockets, without changing other tests' environment.
    const CHILD: &str = "OLO_TRACKER_PANE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let scratch = test_dir::new("folder-pane-");
        let home = scratch.path().join("Home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("Private note"), "Friday").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", scratch.path())
            .env("XDG_STATE_HOME", scratch.path().join("state"))
            .env("XDG_CONFIG_HOME", scratch.path().join("config"))
            .env("XDG_CACHE_HOME", scratch.path().join("cache"))
            .env("XDG_DATA_HOME", scratch.path().join("data"))
            .env("OLO_POOL_PORT", "0")
            .status()
            .unwrap();
        assert!(status.success());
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
    window.close();
}
