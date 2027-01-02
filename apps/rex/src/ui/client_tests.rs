//! A real headless workspace and the client.reply frames it sends to an in-memory server.
use super::*;
use olo_kit::lint::{Lint, drawn};
use olo_rex_client::ControlClient;

mod activity_signals;
mod agent_help;
mod diagnostics;
mod key_input;
mod key_workflows;
mod mode_status;
mod notices;
mod prompts;
mod terminal_controls;

const WAIT: Duration = Duration::from_secs(5);

/// The child uses only its own settings, runtime directory and headless display.
/// Keep the test binary's library path when Cargo supplies one.
pub(super) fn isolated(test: &str, demo: bool) -> bool {
    isolated_in(test, demo, None)
}

pub(super) fn isolated_in(test: &str, demo: bool, language: Option<&str>) -> bool {
    let home = crate::test_dir::new("rex-ui-");
    if olo_kit::lint::own_program_with(test, |cmd| {
        cmd.env_clear().env("OLO_HEADLESS", "1");
        // The test program may live in a temporary build directory with
        // no catalogs beside it. Use the same words as the checkout.
        let data = std::path::Path::new("../../data");
        if data.join("words/en.txt").is_file() {
            cmd.env("OLO_DATA", data.canonicalize().unwrap());
        }
        if demo {
            cmd.env("OLO_REX_DEMO", "1");
        }
        for key in ["LD_LIBRARY_PATH", "OLO_LANGUAGE"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if let Some(language) = language {
            cmd.env("OLO_LANGUAGE", language);
        }
        for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            cmd.env(key, home.path());
        }
    })
    .is_some()
    {
        return false;
    }
    assert!(olo_protocol::socket_path().is_none());
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    assert_eq!(home.path().parent().unwrap().join("olo"), olo_xdg::config_dir());
    true
}

pub(super) struct Desk {
    _lint: Lint,
    pub(super) hub: Arc<RexHub>,
    pub(super) window: WindowHandle<RexWindow>,
    ctrl: ControlClient,
    replies: tokio::sync::mpsc::UnboundedReceiver<Value>,
}

impl Desk {
    /// These shortcut tests drive the provider without running a VM.
    /// Supply its View menu explicitly, as a running OTalk window does.
    pub(super) fn install_sidebar_menu(&self) {
        use super::menu_provider::{MenuEntry, MenuRole, WorkspaceMenu};
        drawn(&self.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, _| {
                assert!(v.presentation.menus.is_empty());
                v.presentation.menus =
                    Arc::from([WorkspaceMenu { title: "View".into(), role: MenuRole::Standard, items: vec![MenuEntry::Item { label: "Show Sidebar".into(), command: "app.toggle_sidebar".into() }] }]);
            })
            .unwrap()
        });
    }

    pub(super) fn open(test: &str) -> Option<Self> {
        Self::open_sized(test, 900.0, 640.0)
    }

    fn open_sized(test: &str, width: f32, height: f32) -> Option<Self> {
        Self::start(test, width, height, false)
    }

    pub(super) fn open_otalk(test: &str) -> Option<Self> {
        Self::start(test, 1040., 680., true)
    }

    fn start(test: &str, width: f32, height: f32, otalk: bool) -> Option<Self> {
        let filter = if test.starts_with("ui::") { test.to_owned() } else { format!("ui::client_tests::{test}") };
        if !isolated(&filter, true) {
            return None;
        }
        let lint = Lint::new();
        if otalk {
            // Initialize the settings before the window builds its command catalog.
            let root = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("test-profile");
            crate::HostedRex::prepare(&root).unwrap();
        }
        let hub = RexHub::test_offline(handle_hub_notice);
        let (ctrl, replies) = hub.rt.block_on(hub.test_replies());
        let mut host = crate::hub::HostRuntime::test_connected("local", HashMap::new());
        host.is_local = true;
        host.control = Some(ctrl.clone());
        hub.state.lock().unwrap().hosts.insert("local".into(), host);
        assert!(HUB.set(hub.clone()).is_ok());
        assert!(ASKPASS.set(OloAskpass::new(|| {}, || {})).is_ok());
        assert!(RUN_APPROVALS.set(crate::bridge_run::RunApprovals::new(|| {}, || {})).is_ok());
        let attention = if otalk { Attention::offline() } else { Attention::new() };
        let app = RexApp { keymap: KeymapEngine::new(&[], &[], &[]), keymap_version: None, ssh_agent: Default::default(), renaming: None, attention, broadcast_windows: HashSet::new() };
        assert!(APP.set(Mutex::new(app)).is_ok());
        let id = next_win_id();
        let window = olo_kit::open_window(WindowOptions::new("Rex client requests", width, height), move |cx| RexWindow::new_workspace(id, None, cx));
        wins().map.insert(id, WinSlot { role: WinRole::Workspace, handle: window.clone(), selection: WorkspaceSelection { host: "local".into(), ..Default::default() } });
        drawn(&window, |_| ());
        Some(Self { _lint: lint, hub, window, ctrl, replies })
    }

    fn grant(&self, enabled: bool) {
        let mut state = self.hub.state.lock().unwrap();
        let mut policy = state.settings.policy_for_host("local", true);
        policy.allow_ui_remote_control = enabled;
        state.settings.host_policies.insert("local".into(), policy);
    }

    fn event(&self, kind: &str, payload: Value) {
        self.hub.rt.block_on(self.hub.test_event(&self.ctrl, kind, payload));
    }

    fn prompt(&self, id: &str, prompt: Value) {
        self.event("client_prompt_requested", json!({"call_id": id, "prompt": prompt, "timeout_ms": 30000}));
        drawn(&self.window, |_| ());
    }

    fn key(&self, key: &'static str) {
        drawn(&self.window, move |cx| cx.headless_key(key)).recv_timeout(WAIT).unwrap();
        // The display acknowledges queueing. Read the keymap only after
        // the window has handled both the press and release.
        drawn(&self.window, |_| ());
    }

    fn click(&self, label: &'static str) {
        let at =
            drawn(&self.window, move |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == label)).expect("the picker shows this choice").bounds.center());
        for down in [true, false] {
            drawn(&self.window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
        }
    }

    fn perform(&self, id: &str, action: &str) {
        self.request(id, action, Value::Null, 0);
    }

    fn request(&self, id: &str, action: &str, args: Value, timeout_ms: u64) {
        self.event(
            "client_perform_requested",
            json!({
                "call_id": id, "action": action, "origin": "api", "args":args, "timeout_ms":timeout_ms,
                "requester": {"client_id":"other", "principal": {"kind":"local","transport":"unix","display":"test"}}
            }),
        );
    }

    fn reply(&mut self, id: &str) -> Value {
        let reply = self.hub.rt.block_on(async { tokio::time::timeout(WAIT, self.replies.recv()).await }).unwrap_or_else(|_| panic!("no client.reply for {id}")).unwrap();
        assert_eq!(reply["call_id"], id, "{reply}");
        assert_ne!(reply.get("result").is_some(), reply.get("error").is_some(), "{reply}");
        reply
    }

    fn run(&self, action: &'static str) -> Value {
        let result = drawn(&self.window, move |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.run_command(action, None, cx)).unwrap());
        self.hub.rt.block_on(async { tokio::time::timeout(WAIT, result.finish()).await.unwrap().unwrap_or_else(|e| panic!("{action}: {}", e.message)) })
    }

    fn shown(&self) -> bool {
        drawn(&self.window, |cx| cx.update_main_view(|view: &mut RexWindow, _| !view.side_pane.collapsed()).unwrap())
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.window.close();
    }
}

pub(super) fn select_copy_test_pane(desk: &Desk) -> Arc<Mutex<crate::hub::BlockRuntime>> {
    let target = crate::hub::files::install_test_pane(&desk.hub, desk.ctrl.clone());
    let block = {
        let mut state = desk.hub.state.lock().unwrap();
        state.host_order = vec!["local".into(), target.host_key.clone()];
        let host = state.hosts.get_mut(&target.host_key).unwrap();
        host.session_summaries.push(olo_rex_client::SessionSummary { session_id: target.session_id.clone(), label: "Studio".into() });
        state.blocks[&target].clone()
    };
    {
        let mut pane = block.lock().unwrap();
        pane.data_connected = true;
        pane.input_ready = true;
    }
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::SelectSession(target.host_key, target.session_id), cx)).unwrap();
    });
    block
}

#[test]
fn prompt_jumps_keep_an_unmarked_viewport_and_stop_at_the_first_mark() {
    let Some(desk) = Desk::open("prompt_jumps_keep_an_unmarked_viewport_and_stop_at_the_first_mark") else { return };
    let profile = crate::test_dir::new("rex-unmarked-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let block = select_copy_test_pane(&desk);
    drawn(&desk.window, |_| ());
    {
        let mut b = block.lock().unwrap();
        b.terminal.vt_write(&b"plain output\r\n".repeat(320));
        b.terminal.scroll_to_row(12).unwrap();
    }
    let top = || block.lock().unwrap().terminal.scrollbar().offset;
    assert_eq!(top(), 12);
    for command in ["client.prompt.previous", "client.prompt.next"] {
        desk.run(command);
        assert_eq!(top(), 12);
    }
    {
        let mut b = block.lock().unwrap();
        b.terminal.scroll_to_bottom().unwrap();
        b.terminal.vt_write(b"\x1b]133;A\x07first\x1b]133;B\x07\r\n\x1b]133;C\x07");
        b.terminal.vt_write(&b"output\r\n".repeat(6));
        b.terminal.vt_write(b"\x1b]133;D;0\x07\x1b]133;A\x07second\x1b]133;B\x07\r\n\x1b]133;C\x07");
        b.terminal.vt_write(&b"output\r\n".repeat(320));
    }
    for (command, expected) in [("client.prompt.previous", "second"), ("client.prompt.previous", "first"), ("client.prompt.previous", "first"), ("client.prompt.next", "second")] {
        desk.run(command);
        assert_eq!(block.lock().unwrap().terminal.viewport_row_text(0).trim_end(), expected);
    }
    // Start in plain output beyond the last marked prompt.
    let after = top() + 12;
    block.lock().unwrap().terminal.scroll_delta(12).unwrap();
    desk.run("client.prompt.next");
    assert_eq!(top(), after);
}

#[test]
fn literal_wide_search_and_keyboard_yank_follow_the_selected_cells_across_a_soft_wrap() {
    let Some(desk) = Desk::open("literal_wide_search_and_keyboard_yank_follow_the_selected_cells_across_a_soft_wrap") else { return };
    let profile = crate::test_dir::new("rex-wide-yank-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let block = select_copy_test_pane(&desk);
    drawn(&desk.window, |_| ());
    let cols = {
        let mut b = block.lock().unwrap();
        let cols = b.terminal.size().0;
        assert!(cols >= 10);
        b.terminal.vt_write("aa界b界c\r\n".as_bytes());
        b.terminal.vt_write(&vec![b'x'; usize::from(cols - 2)]);
        b.terminal.vt_write("界e\u{301}nd".as_bytes());
        cols
    };
    let cursor = || {
        let b = block.lock().unwrap();
        let c = b.copy_mode.as_ref().unwrap();
        (c.col, c.row)
    };
    let copied = || {
        let (tx, rx) = std::sync::mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|v| v.text())).unwrap());
        rx.recv_timeout(WAIT).unwrap().unwrap()
    };
    desk.run("pane.copy_mode.enter");
    desk.key("g->g");
    desk.key("f->f");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("界".into())));
    assert_eq!(cursor(), (2, 0));
    desk.key(";->;");
    assert_eq!(cursor(), (5, 0));
    desk.key(",->,");
    assert_eq!(cursor(), (2, 0));
    desk.key("v->v");
    desk.key("l->l");
    assert_eq!(cursor(), (4, 0));
    desk.key("y->y");
    assert_eq!(copied(), "界b");
    desk.run("pane.copy_mode.enter");
    desk.key("g->g");
    desk.key("down");
    desk.key("end");
    assert_eq!(cursor(), (cols - 2, 1));
    desk.key("v->v");
    desk.key("down");
    desk.key("home");
    assert_eq!(cursor(), (0, 2));
    desk.key("enter");
    assert_eq!(copied(), "界e\u{301}");
    assert!(block.lock().unwrap().copy_mode.is_none());
    desk.run("pane.copy_mode.enter");
    desk.key("g->g");
    desk.key("down");
    desk.key("end");
    desk.key("shift-d->D");
    assert_eq!(copied(), "界");
}

#[test]
fn committed_words_are_literal_in_copy_mode() {
    let Some(desk) = Desk::open("committed_words_are_literal_in_copy_mode") else { return };
    let profile = crate::test_dir::new("rex-committed-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let block = select_copy_test_pane(&desk);
    desk.run("pane.copy_mode.enter");
    block.lock().unwrap().terminal.vt_write(&b"one two\r\n".repeat(320));
    let insert = |text: &'static str| drawn(&desk.window, move |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(text.into())));
    desk.key("/->/");
    for text in ["j", "enter", "backspace", "escape"] {
        insert(text);
    }
    assert_eq!(block.lock().unwrap().copy_mode.as_ref().unwrap().status_text(), "/jenterbackspaceescape");
    desk.key("escape");
    let before = block.lock().unwrap().copy_mode.clone().unwrap();
    for text in ["yes", "left", "word"] {
        insert(text);
        assert_eq!(block.lock().unwrap().copy_mode.as_ref(), Some(&before));
    }
    assert!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.copy_history.is_none()).unwrap()));
    insert("/");
    assert_eq!(block.lock().unwrap().copy_mode.as_ref().unwrap().status_text(), "/");
}

#[test]
fn return_commits_the_copy_query_before_a_configured_exit() {
    let Some(desk) = Desk::open("return_commits_the_copy_query_before_a_configured_exit") else { return };
    let profile = crate::test_dir::new("rex-search-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let block = select_copy_test_pane(&desk);
    let command = |name: &'static str, args: Value| {
        let run = drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command(name, Some(args), cx)).unwrap());
        desk.hub.rt.block_on(async { tokio::time::timeout(WAIT, run.finish()).await.unwrap().unwrap_or_else(|e| panic!("{name}: {}", e.message)) });
    };
    let exit = olo_rex_client::KeymapBinding { keys: vec!["enter".into()], action: "pane.copy_mode.exit".into(), ..Default::default() };
    app().keymap.rebuild(&[exit], &[], &[]);
    desk.run("pane.copy_mode.enter");
    {
        let mut b = block.lock().unwrap();
        b.terminal.vt_write(b"jadeoslo\r\n");
        b.terminal.vt_write(&b"sample\r\n".repeat(320));
        b.terminal.vt_write(b"jadepune\r\n  box-box peach\r\na_a_a_a_a\r\nf(o)z\r\n\r\nzulu\r\nlima\r\nready");
        assert!(b.terminal.scrollbar().history_rows() > 0);
    }
    command("pane.copy_mode.move", json!({"to":"history_bottom"}));
    command("pane.copy_mode.search", json!({"direction":"backward"}));
    for key in ["j->j", "a->a", "d->d", "e->e"] {
        desk.key(key);
    }
    assert_eq!(block.lock().unwrap().copy_mode.as_ref().unwrap().status_text(), "?jade");
    desk.key("enter");
    let deadline = Instant::now() + WAIT;
    while drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.copy_history.is_some()).unwrap()) {
        assert!(Instant::now() < deadline, "The history search did not finish.");
        std::thread::sleep(Duration::from_millis(5));
    }
    let check_hit = |expected: &str| {
        let b = block.lock().unwrap();
        let cursor = b.copy_mode.as_ref().expect("Return must leave the copy cursor active.");
        assert_eq!(cursor.search_prompt, None);
        assert_eq!(cursor.last_search, Some((false, "jade".into())));
        assert_eq!(cursor.col, 0);
        assert_eq!(b.terminal.viewport_row_text(cursor.row).trim_end(), expected);
    };
    check_hit("jadepune");
    command("pane.copy_mode.search_again", json!({"direction":"same"}));
    check_hit("jadeoslo");
    command("pane.copy_mode.search_again", json!({"direction":"opposite"}));
    check_hit("jadepune");
    desk.key("enter");
    assert!(block.lock().unwrap().copy_mode.is_none());
}

#[test]
fn reopening_find_searches_the_retained_query_without_an_edit() {
    let Some(desk) = Desk::open("reopening_find_searches_the_retained_query_without_an_edit") else { return };
    let key = crate::hub::files::install_test_pane(&desk.hub, desk.ctrl.clone());
    let block = {
        let mut st = desk.hub.state.lock().unwrap();
        st.hosts.get_mut(&key.host_key).unwrap().session_summaries.push(olo_rex_client::SessionSummary { session_id: key.session_id.clone(), label: "Fixture".into() });
        st.blocks[&key].clone()
    };
    block.lock().unwrap().terminal.vt_write(b"one needle and another needle");
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            v.active_host = key.host_key;
            v.active_session = Some(key.session_id);
            v.local_action("terminal.find", cx);
            v.find_field.as_ref().unwrap().update(cx, |f, cx| f.set_text("needle", cx));
            v.run_find_query(cx);
            v.message(WinMsg::FindClose, cx);
            assert!(!v.find_open);
            assert_eq!(v.find_field.as_ref().unwrap().read(cx).text(), "needle");
            assert!(!block.lock().unwrap().finding);
            v.local_action("terminal.find", cx);
            let b = block.lock().unwrap();
            assert!(b.finding || b.search.total_matches() == 2);
            drop(b);
            v.message(WinMsg::FindClose, cx);
        })
        .unwrap()
    });
}

#[test]
fn reopening_find_shows_and_selects_the_first_match_after_layout() {
    let Some(desk) = Desk::open("reopening_find_shows_and_selects_the_first_match_after_layout") else { return };
    let profile = crate::test_dir::new("rex-find-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let block = select_copy_test_pane(&desk);
    {
        let mut b = block.lock().unwrap();
        b.terminal.vt_write(b"jadeoslo\r\n");
        b.terminal.vt_write(&b"sample\r\n".repeat(320));
        b.terminal.vt_write(b"jadepune\r\nready");
    }
    let hit = |index: usize| {
        let count = ["1 of 2", "2 of 2"][index];
        let deadline = Instant::now() + WAIT;
        while !drawn(&desk.window, move |cx| {
            let nodes = cx.agent_nodes();
            nodes.iter().any(|n| n.role == "TextInput" && n.focused && n.value.as_ref().is_some_and(|s| s.as_ref() == "jade"))
                && nodes.iter().any(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.as_ref() == count))
        }) {
            assert!(Instant::now() < deadline, "Find did not show {count}.");
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = block.lock().unwrap();
        assert!(!b.finding);
        assert_eq!(b.search.selected_index(), Some(index));
        let selected = b.search.viewport_matches(&b.terminal).into_iter().find(|m| m.selected).expect("Find should highlight the current match.");
        assert_eq!(b.terminal.viewport_row_text(selected.start_row).trim_end(), ["jadepune", "jadeoslo"][index]);
    };
    desk.run("client.find.open");
    drawn(&desk.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("jade".into())));
    hit(0);
    desk.key("escape");
    assert_eq!(block.lock().unwrap().search.total_matches(), 0);
    desk.run("client.scroll.bottom");
    desk.run("client.find.open");
    hit(0);

    desk.key("enter");
    hit(1);
    drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.message(WinMsg::Redraw, cx)).unwrap());
    hit(1);
}

#[test]
fn prompt_answers_reach_the_asking_connection() {
    let Some(mut desk) = Desk::open("prompt_answers_reach_the_asking_connection") else { return };
    desk.grant(true);
    desk.prompt("name", json!({"kind":"input", "title":"Name", "value":"Alice"}));
    desk.key("enter");
    assert_eq!(desk.reply("name")["result"], json!({"text":"Alice"}));
    let items = json!([{"id":"east","title":"London","subtitle":"office"},{"id":"west","title":"Paris","detail":"home"}]);
    desk.prompt("place", json!({"kind":"pick","title":"Place","items":items,"value":"home"}));
    desk.key("enter");
    assert_eq!(desk.reply("place")["result"], json!({"ids":["west"]}));
    desk.prompt("button", json!({"kind":"pick","title":"Place","items":items,"value":"office"}));
    desk.click("London");
    assert_eq!(desk.reply("button")["result"], json!({"ids":["east"]}));
    desk.prompt("other", json!({"kind":"pick","title":"Place","items":items,"allow_other":true,"value":"Rome"}));
    desk.key("enter");
    assert_eq!(desk.reply("other")["result"], json!({"text":"Rome"}));
    desk.prompt("close", json!({"kind":"input","title":"Name"}));
    desk.run("client.close");
    assert_eq!(desk.reply("close")["result"], json!({"cancelled":true}));
    assert!(desk.window.is_open());
    desk.prompt("cancel", json!({"kind":"input","title":"Name"}));
    desk.key("escape");
    assert_eq!(desk.reply("cancel")["result"], json!({"cancelled":true}));
    desk.prompt(
        "many",
        json!({"kind":"pick","title":"Places","multiple":true,"items":[
            {"id":"z","title":"London","selected":true},{"id":"a","title":"Paris","selected":true}
        ]}),
    );
    desk.key("enter");
    assert_eq!(desk.reply("many")["result"], json!({"ids":["z","a"]}));
}

#[test]
fn each_prompt_has_its_own_undo_and_redo_history() {
    let Some(mut desk) = Desk::open("each_prompt_has_its_own_undo_and_redo_history") else { return };
    desk.grant(true);
    let prompt = |value: &str| json!({"kind":"input", "title":"Name", "value":value});
    desk.prompt("one", prompt("old"));
    desk.key("x->x");
    desk.key("escape");
    assert_eq!(desk.reply("one")["result"], json!({"cancelled":true}));

    desk.prompt("two", prompt("new"));
    desk.key("ctrl-z");
    desk.key("enter");
    assert_eq!(desk.reply("two")["result"], json!({"text":"new"}));

    desk.prompt("three", prompt("edit"));
    desk.key("s->s");
    desk.key("ctrl-z");
    desk.key("enter");
    assert_eq!(desk.reply("three")["result"], json!({"text":"edit"}));

    desk.prompt("four", prompt("last"));
    desk.key("ctrl-y");
    desk.key("enter");
    assert_eq!(desk.reply("four")["result"], json!({"text":"last"}));
}

#[test]
fn free_text_survives_filtering_and_duplicate_titles_until_a_row_is_chosen() {
    let Some(mut desk) = Desk::open("free_text_survives_filtering_and_duplicate_titles_until_a_row_is_chosen") else { return };
    desk.grant(true);
    let place = |value: &str| {
        json!({
            "kind":"pick", "title":"Place", "allow_other":true, "value":value,
            "items":[
                {"id":"west","title":"Paris","detail":"home"},
                {"id":"uk","title":"London","subtitle":"England"},
                {"id":"ca","title":"London","subtitle":"Ontario"}
            ]
        })
    };
    desk.prompt("other", place("Rome"));
    assert!(drawn(&desk.window, |cx| !cx.agent_nodes().iter().any(|n| n.role == "Row" && n.value.as_ref().is_some_and(|v| v.as_ref() == "west"))));
    desk.key("enter");
    assert_eq!(desk.reply("other")["result"], json!({"text":"Rome"}));
    desk.prompt("edit", place("Par"));
    desk.key("down");
    desk.key("i->i");
    desk.key("enter");
    assert_eq!(desk.reply("edit")["result"], json!({"text":"Pari"}));
    desk.prompt("exact", place("Paris"));
    desk.key("enter");
    assert_eq!(desk.reply("exact")["result"], json!({"ids":["west"]}));
    desk.prompt("click", place("Pa"));
    desk.click("Paris");
    assert_eq!(desk.reply("click")["result"], json!({"ids":["west"]}));
    desk.prompt("ambiguous", place("London"));
    desk.key("enter");
    assert_eq!(desk.reply("ambiguous")["result"], json!({"text":"London"}));
    desk.prompt("picked", place("London"));
    desk.key("down");
    desk.key("down");
    desk.key("enter");
    assert_eq!(desk.reply("picked")["result"], json!({"ids":["ca"]}));
}

#[test]
fn a_short_window_keeps_the_selected_row_and_confirmation_in_view() {
    let Some(mut desk) = Desk::open_sized("a_short_window_keeps_the_selected_row_and_confirmation_in_view", 380.0, 234.0) else { return };
    desk.grant(true);
    let items = (0..12)
        .map(|i| {
            json!({
                "id": format!("id-{i}"), "title": format!("Folder {i}"),
                "subtitle":"Projects/My very long folder name/Field notes/Research/More notes",
                "detail":"Last opened Saturday 24 October at 11:43:00 UTC"
            })
        })
        .collect::<Vec<_>>();
    desk.event(
        "client_prompt_requested",
        json!({
            "call_id":"small", "action":"workspace.choose", "timeout_ms":30000,
            "prompt":{"kind":"pick","title":"Choose a directory","items":items,"confirm":"Select Folder"}
        }),
    );
    let check = |expected: usize| {
        drawn(&desk.window, move |cx| {
            let nodes = cx.agent_nodes();
            let rows = nodes.iter().filter(|n| n.role == "Row" && n.name.as_ref().is_some_and(|s| s.starts_with("Folder "))).collect::<Vec<_>>();
            assert!(!rows.is_empty() && rows.len() < 10);
            let row = rows.iter().find(|n| n.selected == Some(true)).expect("selected row");
            let value = row.value.as_ref().unwrap();
            assert_eq!(value.as_ref(), format!("id-{expected}"));
            let submit = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == "Select Folder")).expect("confirm button");
            assert!(row.bounds.bottom() < submit.bounds.top());
            assert!(submit.bounds.bottom() <= cx.viewport_size().height);
            assert!(submit.bounds.left() >= px(0.0) && submit.bounds.right() <= cx.viewport_size().width);
        })
    };
    check(0);
    for _ in 0..11 {
        desk.key("down");
    }
    check(11);
    desk.key("enter");
    assert_eq!(desk.reply("small")["result"], json!({"ids":["id-11"]}));
}

#[test]
fn a_queued_action_waits_for_the_window_and_rechecks_its_grant() {
    let Some(mut desk) = Desk::open("a_queued_action_waits_for_the_window_and_rechecks_its_grant") else { return };
    let before = desk.shown();
    desk.grant(true);
    let (ready, paused) = std::sync::mpsc::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    desk.window.update(move |_, _| {
        ready.send(()).unwrap();
        wait.recv_timeout(WAIT).unwrap();
    });
    paused.recv_timeout(WAIT).unwrap();
    desk.perform("held", "app.toggle_sidebar");
    let early = desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_millis(150), desk.replies.recv()).await });
    desk.grant(false);
    resume.send(()).unwrap();
    assert!(early.is_err(), "the server was answered before the window ran the action: {early:?}");
    assert_eq!(desk.reply("held")["error"]["code"], "refused");
    assert_eq!(desk.shown(), before);
    desk.perform("off", "app.toggle_sidebar");
    assert_eq!(desk.reply("off")["error"]["code"], "refused");
    desk.grant(true);
    desk.perform("on", "client.sidebar.toggle");
    assert_eq!(desk.reply("on")["result"], json!({"shown":!before}));
    assert_ne!(desk.shown(), before);
    // A repeated delivery must neither toggle the sidebar again nor reply twice.
    desk.perform("on", "client.sidebar.toggle");
    desk.perform("unknown", "not.an.action");
    assert_eq!(desk.reply("unknown")["error"]["code"], "not_supported");
    assert_ne!(desk.shown(), before);
}

#[test]
fn an_answer_on_another_client_and_an_old_connection_cannot_answer_a_new_prompt() {
    let Some(mut desk) = Desk::open("an_answer_on_another_client_and_an_old_connection_cannot_answer_a_new_prompt") else { return };
    desk.grant(true);
    desk.prompt("first", json!({"kind":"input","title":"Old"}));
    desk.event("client_prompt_ended", json!({"call_id":"first","reason":"answered"}));
    desk.prompt("second", json!({"kind":"input","title":"Current","value":"secret-free test"}));
    let (other, _answers) = desk.hub.rt.block_on(desk.hub.test_replies());
    desk.hub.rt.block_on(desk.hub.test_event(&other, "client_prompt_ended", json!({"call_id":"second","reason":"answered"})));
    desk.key("enter");
    assert_eq!(desk.reply("second")["result"], json!({"text":"secret-free test"}));
    desk.prompt("third", json!({"kind":"input","title":"Name","value":"unsubmitted"}));
    desk.grant(false);
    desk.key("enter");
    assert_eq!(desk.reply("third")["error"]["code"], "refused");
}

#[test]
fn a_remote_client_cannot_drive_desktop_updates_or_choose_a_server_channel() {
    let Some(mut desk) = Desk::open("a_remote_client_cannot_drive_desktop_updates_or_choose_a_server_channel") else { return };
    desk.grant(true);
    for action in ["client.update.status", "client.update.check", "client.update.accept", "client.update.accept_when_idle", "client.update.install"] {
        desk.perform(action, action);
        assert_eq!(desk.reply(action)["error"]["code"], "refused", "{action}");
    }
    for (id, argument) in [("client.update.set_channel", json!({"channel":"snapshot"})), ("client.update.set_automation", json!({"level":"install"}))] {
        for revision in [19, 31, 64, 69, 75] {
            assert!(keymap::register_actions_for(revision).iter().all(|action| action.name != id));
        }
        assert!(keymap::decode_action(id, Some(argument.clone())).is_err());
        desk.request(id, id, argument, 0);
        assert_eq!(desk.reply(id)["error"]["code"], "not_supported");
    }
}

#[test]
fn dropping_a_deferred_review_clears_its_notice_without_opening_preferences() {
    let Some(desk) = Desk::open("dropping_a_deferred_review_clears_its_notice_without_opening_preferences") else { return };
    let pending = || {
        drawn(&desk.window, |cx| {
            let label = olo_kit::words::of("Cancel Update Review");
            cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref() == Some(&label))
        })
    };
    let (permit, submission) = automation::Permit::test(Instant::now() + WAIT);
    let review = drawn(&desk.window, move |cx| cx.update_main_view(|view: &mut RexWindow, cx| permit.invoke(|| view.run_command("client.update.accept_when_idle", None, cx)).unwrap()).unwrap());
    assert!(pending());
    // The caller drops a waiting future on cancellation. Never poll it
    // here, so this fixture cannot reach the desktop's update service.
    submission.cancel();
    drop(review);
    assert!(!pending());
}

#[test]
fn cancellation_prevents_a_queued_desktop_job_from_starting() {
    let (permit, submission) = automation::Permit::test(Instant::now() + WAIT);
    let (sent, started) = std::sync::mpsc::channel();
    let job = permit
        .invoke(|| {
            windows::blocking(move || {
                sent.send(()).unwrap();
                Ok(Value::Null)
            })
        })
        .unwrap();
    submission.cancel();
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    assert!(rt.block_on(job.finish()).is_err());
    assert!(started.try_recv().is_err());
}

#[test]
fn the_startup_session_leaves_ssh_in_front_and_a_later_launch_raises_rex() {
    let Some(desk) = Desk::open("the_startup_session_leaves_ssh_in_front_and_a_later_launch_raises_rex") else { return };
    select_copy_test_pane(&desk);
    {
        let mut state = desk.hub.state.lock().unwrap();
        let work = state.hosts.get_mut("work").unwrap();
        let mut next = work.sessions["S"].clone();
        next.session_id = "review".into();
        work.session_summaries.push(olo_rex_client::SessionSummary { session_id: "review".into(), label: "Review".into() });
        work.sessions.insert("review".into(), next);
    }
    let raises = || drawn(&desk.window, |cx| cx.headless_activations()).recv_timeout(WAIT).unwrap();
    let shown = || drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.active_session.clone()).unwrap());
    assert_eq!(shown().as_deref(), Some("S"));
    let before = raises();
    select_session_from_cli("work".into(), "review".into(), LaunchTarget::Opening);
    assert_eq!(shown().as_deref(), Some("review"));
    assert_eq!(raises(), before, "opening the initial session raised the workspace over SSH Authentication");
    select_session_from_cli("work".into(), "S".into(), LaunchTarget::Existing);
    assert_eq!(shown().as_deref(), Some("S"));
    assert_eq!(raises(), before + 1, "the forwarded command left its workspace behind");
}

#[test]
fn new_window_returns_the_workspace_that_opened_without_creating_a_session() {
    let Some(mut desk) = Desk::open("new_window_returns_the_workspace_that_opened_without_creating_a_session") else { return };
    let opened = desk.run("client.window.new");
    let id = WinId(opened["window_id"].as_u64().unwrap());
    let other = {
        let windows = wins();
        assert_eq!(windows.map.len(), 2);
        windows.map[&id].handle.clone()
    };
    let host = drawn(&other, |cx| cx.update_main_view(|view: &mut RexWindow, _| view.active_host.clone()).unwrap());
    assert_eq!(host, "local");
    assert!(desk.hub.state.lock().unwrap().hosts["local"].sessions.is_empty());
    desk.grant(true);
    desk.perform("close", "client.window.close");
    assert_eq!(desk.reply("close")["error"]["code"], "refused");
    assert!(desk.window.is_open() && other.is_open());
    other.close();
}

#[test]
fn a_remote_session_keeps_the_local_keymap_server_and_its_reload_result() {
    let Some(desk) = Desk::open("a_remote_session_keeps_the_local_keymap_server_and_its_reload_result") else { return };
    let (local, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests());
    {
        let mut state = desk.hub.state.lock().unwrap();
        let mut work = crate::hub::HostRuntime::test_connected("work", HashMap::new());
        work.control = Some(desk.ctrl.clone());
        state.hosts.insert("work".into(), work);
        state.hosts.get_mut("local").unwrap().control = Some(local.clone());
    }
    let result = drawn(&desk.window, |cx| {
        cx.update_main_view(|view: &mut RexWindow, cx| {
            view.active_host = "work".into();
            view.run_command("client.config.reload", None, cx)
        })
        .unwrap()
    });
    desk.hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            let expected = json!({"generation":8,"diagnostics":[{"source":"init.lua","severity":"warning","message":"Unknown binding"}]});
            let (outcome, ()) = tokio::join!(result.finish(), async {
                let (request, reply) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "server.config_reload");
                reply.send(expected.clone()).unwrap();
            });
            assert_eq!(outcome.unwrap_or_else(|e| panic!("{}", e.message)), expected);
        })
        .await
        .unwrap();
    });
}

#[test]
fn control_follows_only_an_assigned_and_visible_rex_command_after_sequences() {
    let Some(desk) = Desk::open_otalk("control_follows_only_an_assigned_and_visible_rex_command_after_sequences") else { return };
    select_copy_test_pane(&desk);
    desk.install_sidebar_menu();
    olo_kit_base::keys::use_command_profile("olo.rex");
    let mut profile = olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Mac);
    profile.shortcuts.insert("rex.sidebar".into(), vec!["Ctrl+F8".into()]);
    olo_kit_base::keys::set(&profile);
    let before = desk.shown();
    drawn(&desk.window, |cx| cx.headless_command_key("ctrl-f8")).recv_timeout(WAIT).unwrap();
    assert_eq!(desk.shown(), before, "Command must not choose a Control shortcut");
    for is_held in [false, true] {
        let event = KeyDownEvent { keystroke: olo_kit::Keystroke::parse("ctrl-f8").unwrap(), is_held };
        drawn(&desk.window, move |cx| cx.headless_key_event(event)).recv_timeout(WAIT).unwrap();
        assert_ne!(desk.shown(), before, "the first press hides the sidebar and a repeat leaves it hidden");
    }
    let up = olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("ctrl-f8").unwrap() };
    drawn(&desk.window, move |cx| cx.headless_key_event(up)).recv_timeout(WAIT).unwrap();
    desk.key("ctrl-f8");
    assert_eq!(desk.shown(), before);

    let sequence = olo_rex_client::KeymapBinding { keys: vec!["ctrl+f8".into(), "x".into()], action: "client.sidebar.toggle".into(), ..Default::default() };
    app().keymap.rebuild(&[sequence], &[], &[]);
    desk.key("ctrl-f8");
    assert!(app().keymap.pending());
    assert_eq!(desk.shown(), before);
    desk.key("escape");
    assert!(!app().keymap.pending());

    // Control and Command reach the kit as the same menu modifier.
    // A Control shortcut on an absent item cannot trigger Command+F8.
    profile.shortcuts.insert("rex.sidebar".into(), vec!["Cmd+F8".into()]);
    profile.shortcuts.insert("rex.new-tab".into(), vec!["Ctrl+F8".into()]);
    olo_kit_base::keys::set(&profile);
    app().keymap.rebuild(&[], &[], &[]);
    desk.key("ctrl-f8");
    assert_eq!(desk.shown(), before);
    profile.shortcuts.clear();
    olo_kit_base::keys::set(&profile);
    desk.key("ctrl-f8");
    assert_eq!(desk.shown(), before);
}

#[test]
fn a_configured_sequence_takes_priority_over_the_hosted_menu() {
    let Some(desk) = Desk::open("a_configured_sequence_takes_priority_over_the_hosted_menu") else { return };
    let profile = crate::test_dir::new("rex-shortcut-order-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    desk.install_sidebar_menu();
    olo_kit_base::keys::use_command_profile("olo.rex");
    olo_kit_base::keys::set(&olo_protocol::KeyboardProfile::builtin(olo_protocol::Platform::Windows));
    let owner = drawn(&desk.window, |cx| {
        cx.update_main_view(|v: &mut RexWindow, cx| {
            menu::menus_beginning(cx, v.build_menu_bar());
            menu::shortcut_command(cx, &olo_kit::Keystroke::parse("ctrl-shift-b").unwrap())
        })
        .unwrap()
    });
    assert_eq!(owner.as_deref(), Some("app.toggle_sidebar"));
    let binding = olo_rex_client::KeymapBinding { keys: vec!["ctrl+shift+b".into(), "x".into()], action: "client.sidebar.toggle".into(), ..Default::default() };
    app().keymap.rebuild(&[binding], &[], &[]);
    let before = desk.shown();
    desk.key("ctrl-shift-b");
    assert!(app().keymap.pending());
    assert_eq!(desk.shown(), before);
    desk.key("x->x");
    assert_ne!(desk.shown(), before);
}

#[test]
fn a_key_uses_its_fallback_when_the_active_host_lacks_undo_close() {
    let Some(desk) = Desk::open("a_key_uses_its_fallback_when_the_active_host_lacks_undo_close") else { return };
    assert_eq!(desk.ctrl.api_revision(), 19);
    let binding = |action: &str| olo_rex_client::KeymapBinding { keys: vec!["ctrl+j".into()], action: action.into(), ..Default::default() };
    app().keymap.rebuild(&[binding("session.undo_close"), binding("client.sidebar.toggle")], &[], &[]);
    let before = desk.shown();
    desk.key("ctrl-j");
    assert_ne!(desk.shown(), before);
}

#[test]
fn clicking_the_key_hint_opens_all_continuations_without_sending_a_key() {
    let Some(desk) = Desk::open_sized("clicking_the_key_hint_opens_all_continuations_without_sending_a_key", 380., 234.) else { return };
    let profile = crate::test_dir::new("rex-show-keys-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let bindings = ('a'..='l').map(|c| olo_rex_client::KeymapBinding { keys: vec!["ctrl+b".into(), c.to_string()], action: "client.sidebar.toggle".into(), ..Default::default() }).collect::<Vec<_>>();
    app().keymap.rebuild(&bindings, &[], &[]);
    let shown = desk.shown();
    desk.key("ctrl-b");
    let (prefix, choices) = app().keymap.pending_hints().expect("the chord starts a sequence");
    assert!(prefix.ends_with('b'));
    assert_eq!(choices[0].next_key, "a");
    drawn(&desk.window, |cx| {
        let nodes = cx.agent_nodes();
        let toast = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == "Show Keys")).unwrap();
        assert!(toast.bounds.top() >= px(0.) && toast.bounds.bottom() <= cx.viewport_size().height);
        let cap = |key: &str| nodes.iter().find(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.starts_with(key))).map(|n| n.bounds);
        let first = cap("a: ").unwrap();
        let cancel = cap("Esc: ").unwrap();
        assert_eq!(first.top(), cancel.top());
        assert!(first.left() >= toast.bounds.left() && cancel.right() <= toast.bounds.right());
        assert!(cap("j: ").is_none());
    });
    desk.click("Show Keys");
    let panel = drawn(&desk.window, |cx| cx.window_state::<hints::Open>().0.clone().expect("the hint opened its panel"));
    assert!(!app().keymap.pending());
    drawn(&panel, move |cx| {
        cx.update_main_view(|v: &mut hints::Keys, _| {
            assert_eq!(v.prefix, prefix);
            assert_eq!(v.choices.len(), 12);
            assert_eq!(v.choices.last().unwrap().next_key, "l");
        })
        .unwrap();
    });
    panel.close();
    assert_eq!(desk.shown(), shown);
}

#[test]
fn a_missing_screen_target_cannot_reuse_a_previous_host() {
    let Some(desk) = Desk::open_otalk("a_missing_screen_target_cannot_reuse_a_previous_host") else { return };
    // The old page is still open while its host and the requested host
    // are gone. A saved key can include colons and the command prefix.
    crate::host::open("alpha:box%2Fone", "Previous", 17);
    let before = crate::host::current().unwrap();
    for (key, action) in [
        ("host.screens:alpha:box%2Fone", "host.screens:host.screens:alpha:box%2Fone:host"),
        ("host.screen:alpha:box%2Fone", "host.screen:host.screen:alpha:box%2Fone:stop:review"),
        ("host.cancel:alpha:box%2Fone", "host.cancel:host.cancel:alpha:box%2Fone:screens"),
        ("alpha:box%2Fone", "host.take:alpha:box%2Fone:screens"),
    ] {
        let warned = drawn(&desk.window, move |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                v.clear_feedback();
                v.command(action, cx);
                v.notice.text().is_some_and(|text| text.contains(key))
            })
            .unwrap()
        });
        assert_eq!(crate::host::current().as_ref(), Some(&before), "{action} reached the old page");
        assert!(warned, "Rex did not name the missing host {key} for {action}");
    }
}

#[test]
fn a_missing_ready_target_cannot_run_on_the_previous_account() {
    let Some(desk) = Desk::open("a_missing_ready_target_cannot_run_on_the_previous_account") else { return };
    crate::account::tests::busy_alpha(&desk.hub);
    // A missing host whose key starts with the command prefix must
    // not resolve to the shorter key of an existing host.
    for (key, action) in [("host.ready:alpha", "host.ready:host.ready:alpha:repos"), ("beta", "host.ready:beta:repos"), ("alpha", "host.ready:alpha:all")] {
        desk.hub.state.lock().unwrap().hosts.remove(key);
        let warned = drawn(&desk.window, move |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                v.clear_feedback();
                v.command(action, cx);
                v.notice.text().is_some()
            })
            .unwrap()
        });
        let account = crate::account::current().unwrap();
        assert!(account.queue.is_empty(), "{action} queued {:?} on {}", account.queue, account.key);
        assert!(warned, "Rex silently ignored the missing target of {action}");
    }
}

#[test]
fn the_host_checklist_stays_open_for_label_clicks_and_restores_by_host_id() {
    let Some(desk) = Desk::open("the_host_checklist_stays_open_for_label_clicks_and_restores_by_host_id") else { return };
    let profile = crate::test_dir::new("rex-host-filter-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.settings.sidebar_mode = SidebarMode::Sessions;
        for (id, name) in [("work", "Studio"), ("lab", "Workshop")] {
            let mut host = crate::hub::HostRuntime::test_connected(id, HashMap::new());
            host.label = name.into();
            state.hosts.insert(id.into(), host);
        }
        state.host_order = vec!["local".into(), "work".into(), "lab".into()];
    }
    desk.window.update(|v, cx| {
        v.side_pane.set_collapsed(false);
        cx.invalidate();
    });
    desk.click("Hosts");
    let check = |name: &'static str, expected: bool| {
        drawn(&desk.window, move |cx| {
            let row = cx.agent_nodes().into_iter().find(|n| n.role == "CheckBox" && n.name.as_ref().is_some_and(|s| s.as_ref() == name)).expect("host filter is open");
            assert_eq!(row.checked, Some(expected));
            assert!(row.bounds.size.width > px(100.0));
            point(row.bounds.right() - px(m::SPACING), row.bounds.center().y)
        })
    };
    let visible = |name: &'static str| drawn(&desk.window, move |cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == name)));
    for name in ["Studio", "Workshop"] {
        assert!(visible(name));
        let at = check(name, true);
        for down in [true, false] {
            drawn(&desk.window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
        }
        check(name, false);
        assert!(!visible(name));
    }
    {
        let mut state = desk.hub.state.lock().unwrap();
        state.host_order.reverse();
        state.settings.sidebar_mode = SidebarMode::Activity;
    }
    desk.window.update(|_, cx| cx.invalidate());
    check("Studio", false);
    check("Workshop", false);
    let saved: SavedWorkspaceState = drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, cx| serde_json::from_str(&v.workspace_state(cx).unwrap()).unwrap()).unwrap());
    assert_eq!(saved.active_host, "local");
    assert!(!saved.host_filter.shows("work") && !saved.host_filter.shows("lab"));
    assert!(saved.host_filter.shows("local") && saved.host_filter.shows("new"));
    desk.hub.state.lock().unwrap().hosts.get_mut("lab").unwrap().label = "Studio".into();
    desk.window.update(|v, cx| {
        v.activity_search_field.as_ref().unwrap().update(cx, |f, cx| f.set_text("filter", cx));
        cx.invalidate();
    });
    check("Studio (work)", false);
    check("Studio (lab)", false);
    assert!(visible("Show All"));
    desk.click("Show All Hosts");
    check("Studio (work)", true);
    check("Studio (lab)", true);
    assert!(visible("Show All"));
}

#[test]
fn list_commands_respect_the_picker_and_leave_the_field_editable() {
    let Some(mut desk) = Desk::open("list_commands_respect_the_picker_and_leave_the_field_editable") else { return };
    desk.grant(true);
    let binding = |key: &str, action: &str| olo_rex_client::KeymapBinding { keys: vec![key.into()], action: action.into(), ..Default::default() };
    app().keymap.rebuild(&[binding("ctrl+j", "client.list.next"), binding("ctrl+k", "client.list.previous")], &[], &[]);
    let prompt = json!({"kind":"pick","title":"Place","items":[
        {"id":"east","title":"London"},{"id":"west","title":"Paris"},{"id":"home","title":"Work"}
    ]});
    desk.prompt("bound", prompt.clone());
    desk.key("ctrl-j");
    desk.key("ctrl-j");
    desk.key("ctrl-k");
    desk.key("enter");
    assert_eq!(desk.reply("bound")["result"], json!({"ids":["west"]}));
    desk.prompt("remote", prompt);
    for (id, action) in [("next", "client.list.next"), ("next2", "client.list.next"), ("back", "client.list.previous")] {
        desk.perform(id, action);
        assert_eq!(desk.reply(id)["result"], Value::Null);
    }
    desk.key("enter");
    assert_eq!(desk.reply("remote")["result"], json!({"ids":["west"]}));
    desk.perform("closed", "client.list.next");
    assert_eq!(desk.reply("closed")["error"]["code"], "refused");
    desk.prompt("input", json!({"kind":"input","title":"Text"}));
    desk.key("j->j");
    desk.key("k->k");
    desk.key("enter");
    assert_eq!(desk.reply("input")["result"], json!({"text":"jk"}));
}

#[test]
fn a_queued_picker_step_cannot_move_the_selection_in_the_next_prompt() {
    let Some(mut desk) = Desk::open("a_queued_picker_step_cannot_move_the_selection_in_the_next_prompt") else { return };
    desk.grant(true);
    let prompt = json!({"kind":"pick","title":"Folder","items":[{"id":"a","title":"Archive"},{"id":"n","title":"Notes"}]});
    desk.prompt("one", prompt.clone());
    let (ready, paused) = std::sync::mpsc::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    desk.window.update(move |_, _| {
        ready.send(()).unwrap();
        wait.recv_timeout(WAIT).unwrap();
    });
    paused.recv_timeout(WAIT).unwrap();
    // The first command holds the queue until the workspace runs again.
    desk.perform("first", "client.mode.exit_all");
    desk.perform("step", "client.list.next");
    desk.event("client_prompt_ended", json!({"call_id":"one","reason":"answered"}));
    desk.event("client_prompt_requested", json!({"call_id":"two","prompt":prompt,"timeout_ms":30000}));
    resume.send(()).unwrap();
    assert_eq!(desk.reply("first")["result"], Value::Null);
    assert_eq!(desk.reply("step")["error"]["code"], "refused");
    desk.key("enter");
    assert_eq!(desk.reply("two")["result"], json!({"ids":["a"]}));
}

#[test]
fn expired_and_disconnected_prompts_cannot_submit_a_reused_call_id() {
    let Some(mut desk) = Desk::open("expired_and_disconnected_prompts_cannot_submit_a_reused_call_id") else { return };
    desk.grant(true);
    desk.event(
        "client_prompt_requested",
        json!({
            "call_id":"expired","timeout_ms":5,"prompt":{"kind":"input","title":"Name","value":"timed out"}
        }),
    );
    desk.hub.rt.block_on(async { tokio::time::sleep(Duration::from_millis(35)).await });
    desk.prompt("same", json!({"kind":"input","title":"Name","value":"before"}));
    let token = drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, _| view.overlay.as_ref().unwrap().call.token).unwrap());
    let (next, replies) = desk.hub.rt.block_on(desk.hub.test_replies());
    let mut replacement = crate::hub::HostRuntime::test_connected("local", HashMap::new());
    replacement.is_local = true;
    replacement.control = Some(next.clone());
    desk.hub.state.lock().unwrap().hosts.insert("local".into(), replacement);
    desk.ctrl = next;
    let mut old = std::mem::replace(&mut desk.replies, replies);
    desk.prompt("same", json!({"kind":"input","title":"Name","value":"after"}));
    desk.window.messenger().send(WinMsg::ConfirmOverlay(token));
    assert!(drawn(&desk.window, |cx| cx.update_main_view(|v: &mut RexWindow, _| v.overlay.is_some()).unwrap()));
    desk.key("enter");
    assert_eq!(desk.reply("same")["result"], json!({"text":"after"}));
    assert!(old.try_recv().is_err());
}

#[test]
fn copied_selections_and_clipboard_ids_use_their_own_readers_and_report_unavailable_text() {
    if !isolated("ui::client_tests::copied_selections_and_clipboard_ids_use_their_own_readers_and_report_unavailable_text", true) {
        return;
    }
    let _lint = Lint::new();
    let profile = crate::test_dir::new("rex-clipboard-ids-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let (send, mut notices) = tokio::sync::mpsc::unbounded_channel();
    let hub = RexHub::test_offline(move |n| {
        if matches!(n, HubNotice::SetClipboard(_) | HubNotice::Said(_)) {
            send.send(n).unwrap();
        }
    });
    let (ctrl, mut requests) = hub.rt.block_on(hub.test_requests());
    let mut host = crate::hub::HostRuntime::test_connected("local", HashMap::new());
    host.is_local = true;
    host.control = Some(ctrl.clone());
    hub.state.lock().unwrap().hosts.insert("local".into(), host);
    let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() };
    let block = crate::hub::BlockRuntime::new(16, 4, &TerminalTheme::default());
    hub.state.lock().unwrap().blocks.insert(key, Arc::new(Mutex::new(block)));
    let event = |name: &str, id: u64| {
        json!({
            "session_id":"s", "event":{"type":"block_event","payload":{
                "block_id":"b", "creator_name":"com.superlogical.terminal",
                "event":name, "payload":{"id":id, "bytes":5}
            }}
        })
    };
    hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            for (name, id, method) in [("selection_copied", 51, "com.superlogical.terminal.blob_read"), ("clipboard_written", 52, "com.superlogical.terminal.clipboard_read")] {
                hub.test_event(&ctrl, "session_event", event(name, id)).await;
                for (offset, data, eof) in [(0, "é", false), (2, "界", true)] {
                    let (request, reply) = requests.recv().await.unwrap();
                    assert_eq!(request["method"], method);
                    assert_eq!(request["payload"]["args"], json!({"id":id,"offset":offset}));
                    reply.send(json!({"id":id,"data":data,"total":5,"eof":eof})).unwrap();
                }
                let HubNotice::SetClipboard(write) = notices.recv().await.unwrap() else { panic!("missing copy") };
                assert_eq!(write.into_text(&hub).as_deref(), Some("é界"));
            }
            // A replacement payload is never a substitute for the requested ID.
            hub.test_event(&ctrl, "session_event", event("selection_copied", 53)).await;
            let (_, reply) = requests.recv().await.unwrap();
            reply.send(json!({"id":54,"data":"other","total":5,"eof":true})).unwrap();
            assert!(matches!(notices.recv().await.unwrap(), HubNotice::Said(text) if !text.is_empty() && !text.contains("other")));
        })
        .await
        .unwrap();
    });
}

#[test]
fn queued_host_copies_observe_clipboard_revocation_before_writing() {
    let Some(mut desk) = Desk::open("queued_host_copies_observe_clipboard_revocation_before_writing") else { return };
    let profile = crate::test_dir::new("rex-clipboard-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() };
    let block = crate::hub::BlockRuntime::new(16, 4, &TerminalTheme::default());
    desk.hub.state.lock().unwrap().blocks.insert(key, Arc::new(Mutex::new(block)));
    let copied = || {
        let (tx, rx) = std::sync::mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| tx.send(item.and_then(|v| v.text())).unwrap());
        rx.recv_timeout(WAIT).unwrap().unwrap()
    };
    let event = |name: &str, text: &str| {
        json!({
            "session_id":"s", "event":{"type":"block_event","payload":{
                "block_id":"b", "creator_name":"com.superlogical.terminal",
                "event":name, "payload":{"text":text}
            }}
        })
    };
    // Clipboard permission and the permission to run UI actions are independent.
    desk.grant(false);
    desk.request("first", "olo.clipboard.set", json!({"text":"first"}), 0);
    assert_eq!(desk.reply("first")["result"]["ok"], true);
    drawn(&desk.window, |_| ());
    assert_eq!(copied(), "first");
    desk.event("session_event", event("selection_copied", "second"));
    drawn(&desk.window, |_| ());
    assert_eq!(copied(), "second");

    for source in ["bridge", "selection", "later copy"] {
        desk.hub.state.lock().unwrap().settings.host_policies.get_mut("local").unwrap().allow_remote_control = true;
        let (ready, paused) = std::sync::mpsc::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        desk.window.update(move |_, _| {
            ready.send(()).unwrap();
            wait.recv_timeout(WAIT).unwrap();
        });
        paused.recv_timeout(WAIT).unwrap();
        if source == "bridge" {
            desk.request("held", "olo.clipboard.set", json!({"text":"old bridge text"}), 0);
            assert_eq!(desk.reply("held")["result"]["ok"], true);
        } else {
            desk.event("session_event", event("selection_copied", "old selection"));
        }
        let expected = if source == "later copy" {
            olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("new local copy".into()));
            "new local copy"
        } else {
            desk.hub.state.lock().unwrap().settings.host_policies.get_mut("local").unwrap().allow_remote_control = false;
            "second"
        };
        resume.send(()).unwrap();
        drawn(&desk.window, |_| ());
        assert_eq!(copied(), expected, "{source}");
    }

    // Without the permission, a program in the terminal still copies (OSC 52).
    desk.hub.state.lock().unwrap().settings.host_policies.get_mut("local").unwrap().allow_remote_control = false;
    for (name, text) in [("clipboard_written", "by a program"), ("selection_copied", "a selection")] {
        desk.event("session_event", event(name, text));
        drawn(&desk.window, |_| ());
        assert_eq!(copied(), "by a program", "{name}");
    }
}

#[test]
fn nested_modes_and_clipboard_grants_are_checked_at_the_window() {
    let Some(mut desk) = Desk::open("nested_modes_and_clipboard_grants_are_checked_at_the_window") else { return };
    desk.grant(true);
    desk.hub.state.lock().unwrap().settings.host_policies.get_mut("local").unwrap().allow_remote_control = false;
    let modes = ["outer", "inner"].map(|name| olo_rex_client::KeymapMode { name: name.to_owned(), ..Default::default() });
    app().keymap.rebuild(&[], &modes, &[]);
    for (id, args) in [("outer", json!({"name":"outer"})), ("inner", json!({"mode":"inner","once":true}))] {
        desk.request(id, "client.mode.enter", args, 0);
        assert_eq!(desk.reply(id)["result"], Value::Null);
        assert_eq!(app().keymap.active_mode_name(), Some(id));
    }
    desk.perform("pop", "client.mode.exit");
    assert_eq!(desk.reply("pop")["result"], Value::Null);
    assert_eq!(app().keymap.active_mode_name(), Some("outer"));
    desk.request("bad", "client.mode.enter", json!({"name":"outer","mode":"inner"}), 0);
    assert_eq!(desk.reply("bad")["error"]["code"], "refused");
    desk.perform("clear", "client.mode.exit_all");
    assert_eq!(desk.reply("clear")["result"], Value::Null);
    assert_eq!(app().keymap.active_mode_name(), None);
    desk.perform("copy", "client.config.copy_path");
    assert_eq!(desk.reply("copy")["error"]["code"], "refused");
}

#[test]
fn a_late_action_cannot_be_retargeted_to_another_workspace() {
    let Some(mut desk) = Desk::open("a_late_action_cannot_be_retargeted_to_another_workspace") else { return };
    let before = desk.shown();
    desk.grant(true);
    let other = crate::hub::HostRuntime::test_connected("other", HashMap::new());
    desk.hub.state.lock().unwrap().hosts.insert("other".into(), other);
    let (ready, paused) = std::sync::mpsc::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    desk.window.update(move |view, _| {
        ready.send(()).unwrap();
        wait.recv_timeout(WAIT).unwrap();
        view.active_host = "other".into();
    });
    paused.recv_timeout(WAIT).unwrap();
    desk.request("expired", "client.sidebar.toggle", Value::Null, 5);
    desk.perform("stale", "client.sidebar.toggle");
    desk.hub.rt.block_on(async { tokio::time::sleep(Duration::from_millis(35)).await });
    resume.send(()).unwrap();
    assert_eq!(desk.reply("stale")["error"]["code"], "refused");
    assert_eq!(desk.shown(), before);
}

#[test]
fn cancelling_a_queued_server_action_keeps_the_remaining_results_in_order() {
    use crate::hub::client::Source;
    let Some(desk) = Desk::open("cancelling_a_queued_server_action_keeps_the_remaining_results_in_order") else { return };
    desk.grant(true);
    let (ctrl, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests());
    desk.hub.test_action_queue(&ctrl);
    let start = |name: &'static str, permit: automation::Permit| {
        drawn(&desk.window, move |cx| cx.update_main_view(|w: &mut RexWindow, _| permit.invoke(|| w.server_action(name.into(), None, false, "api")).unwrap()).unwrap())
    };
    // This fixture drives the input queue on the test thread. Cancel
    // the middle command before the worker takes any of the three.
    let first = start("first", Default::default());
    let (permit, submission) = automation::Permit::test(Instant::now() + WAIT);
    let middle = start("middle", permit);
    submission.cancel();
    drop(middle);
    let last = start("last", Default::default());
    let source = Source::capture(&desk.hub.state.lock().unwrap(), "local").unwrap();
    let (tx, finished) = tokio::sync::oneshot::channel();
    assert!(desk.hub.queue_client_action(&source, async move {
        let _ = tx.send(());
    }));
    desk.hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            for name in ["first", "last"] {
                let (request, reply) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "client.action");
                assert_eq!(request["payload"]["action"], name);
                reply.send(json!({"result":name})).unwrap();
            }
            finished.await.unwrap();
            let last = last.finish();
            tokio::pin!(last);
            tokio::select! {
                biased;
                _ = &mut last => panic!("the last response overtook the first"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(first.finish().await.unwrap_or_else(|e| panic!("{}", e.message)), "first");
            assert_eq!(last.await.unwrap_or_else(|e| panic!("{}", e.message)), "last");
            assert!(requests.try_recv().is_err());
        })
        .await
        .unwrap();
    });
}

#[test]
fn a_server_action_answers_its_prompt_before_applying_the_returned_command_once() {
    let Some(desk) = Desk::open("a_server_action_answers_its_prompt_before_applying_the_returned_command_once") else { return };
    desk.grant(true);
    let before = desk.shown();
    let (ctrl, mut requests) = desk.hub.rt.block_on(desk.hub.test_requests());
    desk.hub.test_action_queue(&ctrl);
    let action = olo_rex_client::KeymapAction { name: "choose_sidebar".into(), kind: Some("lua".into()), ..Default::default() };
    app().keymap.rebuild_with_actions(&[], &[], &[], &[action]);
    let run = drawn(&desk.window, |cx| cx.update_main_view(|w: &mut RexWindow, cx| w.run_command("choose_sidebar", Some(json!({"label":"Show sidebar"})), cx)).unwrap());
    desk.hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            let server = async {
                let (request, answer) = requests.recv().await.unwrap();
                assert_eq!(request["method"], "client.action");
                assert_eq!(request["payload"]["action"], "choose_sidebar");
                assert_eq!(request["payload"]["origin"], "api");
                let label = &request["payload"]["args"]["label"];
                assert_eq!(label, "Show sidebar");
                desk.hub
                    .test_event(
                        &ctrl,
                        "client_prompt_requested",
                        json!({
                            "action":"choose_sidebar", "call_id":"ask", "timeout_ms":30000,
                            "prompt":{"kind":"pick","title":"Change sidebar","items":[
                                {"id":"stay","title":"Keep current setting"},{"id":"toggle","title":label}
                            ]}
                        }),
                    )
                    .await;
                desk.key("down");
                desk.key("enter");
                let (response, ack) = requests.recv().await.unwrap();
                assert_eq!(response["method"], "client.reply");
                assert_eq!(response["payload"], json!({"call_id":"ask","result":{"ids":["toggle"]}}));
                assert_eq!(desk.shown(), before);
                ack.send(json!({})).unwrap();
                let choice = &response["payload"]["result"]["ids"][0];
                answer.send(json!({"result":{"choice":choice},"client_actions":[{"action":"client.sidebar.toggle"}]})).unwrap();
            };
            let (result, ()) = tokio::join!(run.finish(), server);
            assert_eq!(result.unwrap_or_else(|e| panic!("{}", e.message)), json!({"choice":"toggle"}));
            assert_ne!(desk.shown(), before);
            assert!(requests.try_recv().is_err());
        })
        .await
        .expect("the reply must not wait behind the script that asked the question");
    });
}

#[test]
fn callbacks_use_only_the_declared_server_during_the_action() {
    use crate::hub::client::Source;
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        tokio::time::timeout(WAIT, async {
            let (local, mut incoming) = hub.test_requests().await;
            let (target, mut methods) = hub.test_requests().await;
            let (config, host) = {
                let mut state = hub.state.lock().unwrap();
                for (name, ctrl) in [("local", &local), ("work", &target)] {
                    let mut host = crate::hub::HostRuntime::test_connected(name, HashMap::new());
                    host.control = Some(ctrl.clone());
                    host.is_local = name == "local";
                    state.hosts.insert(name.to_owned(), host);
                    state.settings.host_policies.entry(name.into()).or_default().allow_ui_remote_control = true;
                }
                (Source::capture(&state, "local").unwrap(), Source::capture(&state, "work").unwrap())
            };
            let invoke = hub.invoke_script(&config, &host, "list_tabs", None, "key", None, None);
            let observe = async {
                let (action, complete) = incoming.recv().await.unwrap();
                assert_eq!(action["method"], "client.action");
                let id = &action["payload"]["servers"][0]["id"];
                assert!(id.is_string());
                let callback = |call: &str, server: &Value, method: &str| json!({"call_id":call,"server":server,"method":method,"args":{}});
                hub.test_event(&local, "client_call_requested", callback("wrong", &json!("work"), "session.list")).await;
                let (reply, ack) = incoming.recv().await.unwrap();
                assert_eq!(reply["payload"]["error"]["code"], "refused");
                ack.send(json!({})).unwrap();
                hub.test_event(&local, "client_call_requested", callback("write", id, "session.destroy")).await;
                let (reply, ack) = incoming.recv().await.unwrap();
                assert_eq!(reply["payload"]["error"]["code"], "not_supported");
                ack.send(json!({})).unwrap();
                hub.test_event(&local, "client_call_requested", callback("read", id, "session.list")).await;
                let (method, answer) = methods.recv().await.unwrap();
                assert_eq!(method["method"], "session.list");
                answer.send(json!({"sessions":[]})).unwrap();
                let (reply, ack) = incoming.recv().await.unwrap();
                assert_eq!(reply["payload"], json!({"call_id":"read","result":{"sessions":[]}}));
                ack.send(json!({})).unwrap();
                complete.send(json!({"result":42,"client_actions":[]})).unwrap();
                id.clone()
            };
            let (result, id) = tokio::join!(invoke, observe);
            assert_eq!(result.unwrap().result, Some(json!(42)));
            hub.test_event(&local, "client_call_requested", json!({"call_id":"late","server":id,"method":"session.list"})).await;
            let (reply, ack) = incoming.recv().await.unwrap();
            assert_eq!(reply["payload"]["error"]["code"], "refused");
            assert!(methods.try_recv().is_err());
            ack.send(json!({})).unwrap();

            let invoke = hub.invoke_script(&config, &host, "list_tabs", None, "key", None, None);
            let revoke = async {
                let (action, complete) = incoming.recv().await.unwrap();
                let server = &action["payload"]["servers"][0]["id"];
                hub.test_event(&local, "client_call_requested", json!({"call_id":"held","server":server,"method":"session.list"})).await;
                let (_, answer) = methods.recv().await.unwrap();
                hub.state.lock().unwrap().settings.host_policies.get_mut("work").unwrap().allow_ui_remote_control = false;
                answer.send(json!({"sessions":["private"]})).unwrap();
                let (reply, ack) = incoming.recv().await.unwrap();
                assert_eq!(reply["payload"]["error"]["code"], "refused");
                assert!(reply["payload"].get("result").is_none());
                ack.send(json!({})).unwrap();
                complete.send(json!({"result":42,"client_actions":[]})).unwrap();
            };
            let (result, ()) = tokio::join!(invoke, revoke);
            assert!(result.is_err());
        })
        .await
        .expect("the callback must finish while client.action is still pending");
    });
}

#[test]
fn leaving_the_activity_filter_returns_keys_to_the_workspace() {
    let Some(desk) = Desk::open("leaving_the_activity_filter_returns_keys_to_the_workspace") else { return };
    let profile = crate::test_dir::new("rex-filter-focus-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    desk.run("client.sidebar.activity.by_session");
    desk.run("client.sidebar.filter.focus");
    desk.key("h->h");
    let focus = || {
        drawn(&desk.window, |cx| {
            cx.update_main_view(|v: &mut RexWindow, cx| {
                let field = v.activity_search_field.as_ref().unwrap();
                (v.focus.is_focused(cx), field.is_focused(cx), field.read(cx).text().to_owned())
            })
            .unwrap()
        })
    };
    assert_eq!(focus(), (false, true, "h".to_owned()));
    desk.run("client.sidebar.activity.toggle");
    assert_eq!(focus(), (true, false, "h".to_owned()));
    let binding = olo_rex_client::KeymapBinding { keys: vec!["ctrl+b".into(), "v".into()], action: "client.sidebar.toggle".into(), ..Default::default() };
    app().keymap.rebuild(&[binding], &[], &[]);
    desk.key("ctrl-b");
    assert!(app().keymap.pending());
    desk.key("escape");
    assert!(!app().keymap.pending());
}
