/// `REX-POLL` (1a0567ag): a 1–2 Hz spinner running for minutes must never
/// accumulate past `POURED` and poll `terminal.input_mode` +
/// `terminal.process` every 2 s forever, whereas a real flood (>= 64 KiB
/// over 1.5 s) still triggers catch-up checks and backs off while a real
/// program is still running (`reads == false`).
#[test]
fn pour_watch_ignores_spinners_and_catches_real_floods() {
    use std::time::{Duration, Instant};

    let start = Instant::now();
    let mut watch = super::PourWatch::new(start);
    // 10 minutes of 300 B spinner ticks every 500 ms (360 KiB total):
    // must NEVER arm a check timer.
    for tick in 0..1200u64 {
        let now = start + Duration::from_millis(tick * 500);
        assert!(watch.on_bytes(300, now).is_none(), "spinner tick {tick} must not arm pour check");
    }
    assert_eq!(watch.on_check(start + Duration::from_secs(600)), (false, None));

    // A one-off 20 KiB burst followed by slow spinner ticks must disarm cleanly.
    let t0 = start + Duration::from_secs(700);
    assert!(watch.on_bytes(20 * 1024, t0).is_some());
    let _ = watch.on_bytes(300, t0 + Duration::from_millis(500));
    let (pours, next) = watch.on_check(t0 + Duration::from_millis(1600));
    assert!(!pours && next.is_some());
    let _ = watch.on_bytes(300, t0 + Duration::from_millis(2200));
    assert_eq!(watch.on_check(t0 + Duration::from_millis(3200)), (false, None));

    // A real 80 KB/s flood (>= 64 KiB in 1.5 s) triggers `pours == true`
    // and backs off `looks_apart` when the program is still running.
    let f0 = start + Duration::from_secs(800);
    assert!(watch.on_bytes(32 * 1024, f0).is_some());
    assert!(watch.on_bytes(32 * 1024, f0 + Duration::from_millis(600)).is_none());
    assert!(watch.on_bytes(32 * 1024, f0 + Duration::from_millis(1200)).is_none());
    let (pours, next1) = watch.on_check(f0 + Duration::from_millis(1600));
    assert!(pours, "real 96 KiB / 1.6 s flood must trigger pour check");
    assert_eq!(next1, Some(super::CATCH_UP_LOOK));
    watch.on_answer(false);
    assert!(watch.on_bytes(32 * 1024, f0 + Duration::from_millis(3000)).is_none());
    let (pours2, next2) = watch.on_check(f0 + Duration::from_millis(3600));
    assert!(pours2);
    assert_eq!(next2, Some(super::CATCH_UP_LOOK * 2));
}

/// A pane's timer set again at the instant its time came — a look at
/// the pane does that, and an agent that redraws its question each
/// second is looked at exactly then — doesn't undo what was due: it is
/// done to its end. (Auto Approve's answer was decided, its question let
/// go, and the Return never sent: the box was answered only after a
/// second countdown. QA 031.)
#[tokio::test]
async fn what_is_due_is_done_though_its_timer_is_set_again_as_it_starts() {
    // (What is due says it has begun — the answer decided — then waits,
    // as `agent_due` waits to send its key. Nothing here blocks a
    // thread or waits on the clock: the first form of this test held a
    // lock a runtime thread then slept on, with the test's own timer
    // behind that thread, and hung a release's suite.)
    let (begun, has_begun) = tokio::sync::oneshot::channel::<()>();
    let (go_on, may_go_on) = tokio::sync::oneshot::channel::<()>();
    let (sent, was_sent) = tokio::sync::oneshot::channel::<()>();
    let timer = super::at_its_time(&tokio::runtime::Handle::current(), std::time::Instant::now(), async move {
        let _ = begun.send(());
        let _ = may_go_on.await;
        let _ = sent.send(());
    });
    has_begun.await.expect("what is due begins");
    // (A look sets the timer again, just as the answer is decided.)
    timer.abort();
    let _ = go_on.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), was_sent).await.expect("what was due is done").expect("to its end");
}

/// How long a copy has left, at its pace so far: nothing in its
/// first seconds, minutes as a person says them, then hours.
#[test]
fn a_copys_time_left() {
    let s = Duration::from_secs;
    assert_eq!(super::time_left(100, 1000, s(2)), None, "too soon to say");
    assert_eq!(super::time_left(500, 1000, s(20)).as_deref(), Some("less than a minute left"));
    assert_eq!(super::time_left(100, 1000, s(60)).as_deref(), Some("about 9 minutes left"));
    assert_eq!(super::time_left(1, 1000, s(10)).as_deref(), Some("about 3 hours left"));
    assert_eq!(super::time_left(1000, 1000, s(60)), None, "done");
}

/// A forward holding a port an agent wanted: the port its client says
/// it listens at, and how it is said (by its short id, where it is,
/// how to close it).
#[test]
fn a_forward_holding_a_port_is_said_by_name() {
    assert_eq!(super::listens_at(Some("127.0.0.1:5176")), Some(5176));
    assert_eq!(super::listens_at(Some("[::1]:5176")), Some(5176));
    assert_eq!(super::listens_at(Some("127.0.0.1:0")), None);
    assert_eq!(super::listens_at(None), None);
    let id = "block:01a20c79-0250-7c7e-b2a8-6a5bc2cda661";
    assert_eq!(
        super::forward_said(id, Some("localhost:5176"), "work", "build", false, true),
        "Rex forward cda661 to localhost:5176, of this host's own Rex: `rex forward close cda661 -s work` here closes it"
    );
    assert_eq!(
        super::forward_said(id, None, "my work", "This computer", true, false),
        "Rex forward cda661, of the Olo desktop's own Rex: the person can close it there (`rex forward close cda661 -s 'my work'`)"
    );
    assert_eq!(super::forward_said(id, Some("db:5432"), "session:01ab", "build", false, false), "Rex forward cda661 to db:5432, on build: `rex forward close cda661 -s session:01ab` there closes it");
    assert_eq!(super::shell_word("it's"), "'it'\\''s'");
}

/// What Passwords answers a host's asking for the keys is said as
/// which (by their items' names), or why none.
#[test]
fn what_a_host_is_offered_of_the_keys_is_said() {
    use olo_keychain::{CallError, Response, SshKey};
    let key = |name: &str| SshKey { key: "AAAA".into(), comment: name.into() };
    assert_eq!(super::keys_offered(&Ok(Response::SshKeys { keys: vec![key("work"), key("github")] })), Ok(vec!["work".to_owned(), "github".to_owned()]));
    assert_eq!(super::keys_offered(&Ok(Response::SshKeys { keys: Vec::new() })), Ok(Vec::new()));
    assert_eq!(super::keys_offered(&Ok(Response::Locked)), Err("Passwords is locked".into()));
    assert_eq!(super::keys_offered(&Err(CallError::NotRunning)), Err("Passwords isn’t running".into()));
    assert_eq!(super::keys_offered(&Ok(Response::Error { message: "only Rex asks for a host".into() })), Err("only Rex asks for a host".into()));
}

use super::*;

#[test]
fn changing_language_renames_only_the_generated_local_host() {
    let mut state = HubState::test_empty();
    let mut home = HostRuntime::test_connected("local", HashMap::new());
    home.is_local = true;
    home.label = "This computer".into();
    state.hosts.insert("local".into(), home);
    let mut named = HostRuntime::test_connected("desk", HashMap::new());
    named.label = "This computer".into();
    state.hosts.insert("desk".into(), named);
    let before = state.topology_rev;
    state.set_local_host_label("Dieser Computer");
    state.set_local_host_label("Dieser Computer");
    assert_eq!(state.hosts["desk"].label, "This computer");
    assert_eq!(state.hosts["local"].label, "Dieser Computer");
    assert_eq!(state.topology_rev, before + 1);

    let home = state.hosts.get_mut("local").unwrap();
    home.is_local = false;
    home.label = "remote.home".into();
    state.set_local_host_label("This computer");
    assert_eq!(state.hosts["local"].label, "remote.home");
    assert_eq!(state.topology_rev, before + 1);
}

fn saved_port() -> SavedForward {
    SavedForward {
        host_key: "meridian".into(),
        session_id: "books".into(),
        block_id: "block:forward".into(),
        remote_host: "127.0.0.1".into(),
        remote_port: 8080,
        local_port: 40767,
        made: crate::forwards::Made::Person,
        kept: true,
    }
}

#[test]
fn saved_forward_reserves_a_dynamic_port_until_the_request_is_removed() {
    use olo_protocol::RexKeptForward;

    let saved = saved_port();
    let any = RexKeptForward { host: saved.host_key.clone(), remote_host: saved.remote_host.clone(), remote_port: saved.remote_port, ..Default::default() };
    let fixed = RexKeptForward { local_port: saved.local_port, ..any.clone() };
    assert!(saved.matches(&any) && saved.matches(&fixed));
    assert!(!saved.removed(&[], &[]));
    assert!(!saved.removed(std::slice::from_ref(&any), std::slice::from_ref(&fixed)));
    for changed in [
        RexKeptForward { host: "cove".into(), ..any.clone() },
        RexKeptForward { remote_host: "localhost".into(), ..any.clone() },
        RexKeptForward { remote_port: 8081, ..any.clone() },
        RexKeptForward { local_port: 40768, ..any.clone() },
    ] {
        assert!(!saved.matches(&changed));
        assert!(saved.removed(std::slice::from_ref(&any), &[changed]));
    }
    assert!(saved.removed(std::slice::from_ref(&any), &[]));
    assert!(!SavedForward { kept: false, ..saved }.removed(&[any], &[]));
}

#[test]
fn saved_forward_can_outlive_its_session_only_when_kept() {
    use olo_rex_client::{ApiError, RexError};

    let api = |status, code: &str| RexError::Api(ApiError { code: code.into(), message: "response".into(), status });
    for kept in [true, false] {
        let saved = SavedForward { kept, ..saved_port() };
        assert!(saved.can_replace(&api(404, "not_found")));
        assert_eq!(saved.can_replace(&api(404, "session_not_found")), kept);
        assert!(!saved.can_replace(&api(403, "not_found")));
        assert!(!saved.can_replace(&api(404, "permission_denied")));
        assert!(!saved.can_replace(&RexError::Protocol("another owner".into())));
        assert!(!saved.can_replace(&RexError::Timeout));
    }
}

mod agent_forward;
mod alert_focus;
mod program_panels;
mod remote_reveal;

#[test]
fn companion_streams_follow_the_socket_chosen_for_this_control_connection() {
    let mut host = HostRuntime::test_connected("local", HashMap::new());
    host.endpoint = Some(RexEndpoint::Local { autostart: true });
    host.server_socket = None;
    assert!(host.stream_endpoint().is_none());
    for name in ["first.sock", "second.sock"] {
        host.server_socket = Some(name.into());
        assert!(matches!(host.stream_endpoint(), Some(RexEndpoint::Unix(path)) if path == PathBuf::from(name)));
        assert!(matches!(host.endpoint, Some(RexEndpoint::Local { autostart: true })));
    }
    host.endpoint = Some(RexEndpoint::Unix("chosen.sock".into()));
    assert!(matches!(host.stream_endpoint(), Some(RexEndpoint::Unix(path)) if path == PathBuf::from("chosen.sock")));
}

impl BlockRuntime {
    pub(crate) fn test_accepted_grid(&self) -> Option<TermSize> {
        self.size.host.filter(|&size| !self.size.asker && self.size.wanted == Some(size))
    }

    pub(crate) fn test_failed_stream(&mut self, control: ControlClient) {
        self.input_ready = false;
        self.data_connected = false;
        self.stream_retry = Some(Arc::new(StreamRetry { attempt: 1, control }));
    }
}

#[test]
fn a_manual_retry_belongs_to_one_stopped_stream_on_its_original_pane_and_connection() {
    let hub = RexHub::test_offline(|_| {});
    let (control, _wire) = hub.rt.block_on(hub.test_requests_at(Some(31)));
    let (other, _second) = hub.rt.block_on(hub.test_requests_at(Some(31)));
    let key = files::install_test_pane(&hub, control.clone());
    let pane = hub.state.lock().unwrap().blocks[&key].clone();
    let old = Arc::new(StreamRetry { attempt: 3, control: control.clone() });
    let failed = Arc::new(StreamRetry { attempt: 4, control: control.clone() });
    pane.lock().unwrap().stream_retry = Some(failed.clone());
    let attempts = || hub.inner.stream_gen.load(std::sync::atomic::Ordering::SeqCst);

    hub.retry_terminal(&key, &pane, &old, "W");
    hub.retry_terminal(&key, &pane, &failed, "other tab");
    hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(other);
    hub.retry_terminal(&key, &pane, &failed, "W");
    hub.state.lock().unwrap().hosts.get_mut("work").unwrap().control = Some(control);
    let replacement = Arc::new(Mutex::new(BlockRuntime::new(80, 24, &TerminalTheme::default())));
    hub.state.lock().unwrap().blocks.insert(key.clone(), replacement);
    hub.retry_terminal(&key, &pane, &failed, "W");
    hub.state.lock().unwrap().blocks.insert(key.clone(), pane.clone());
    pane.lock().unwrap().ended = true;
    hub.retry_terminal(&key, &pane, &failed, "W");
    assert_eq!(attempts(), 0);
    assert!(Arc::ptr_eq(pane.lock().unwrap().stream_retry.as_ref().unwrap(), &failed));

    // The offline hub only runs queued work under block_on. Check admission
    // without polling the worker or opening a terminal socket.
    pane.lock().unwrap().ended = false;
    hub.retry_terminal(&key, &pane, &failed, "W");
    hub.retry_terminal(&key, &pane, &failed, "W");
    let block = pane.lock().unwrap();
    assert_eq!(attempts(), 1);
    assert!(block.data_connected && !block.input_ready && block.stream_retry.is_none());
}

#[test]
fn a_quiet_stream_refreshes_its_pane_only_when_input_readiness_changes() {
    let key = BlockKey { host_key: "local".into(), session_id: "studio".into(), block_id: "desk".into() };
    let (tx, rx) = std::sync::mpsc::channel();
    let hub = RexHub::test_offline(move |notice| {
        if let HubNotice::BlockOutput(key) = notice {
            tx.send(key).unwrap();
        }
    });
    let block = Mutex::new(BlockRuntime::new(80, 24, &TerminalTheme::default()));
    hub.inner.stream_input(&key, &block, true);
    assert!(!block.lock().unwrap().input_ready && rx.try_recv().is_err());
    block.lock().unwrap().data_connected = true;
    for ready in [true, false, true] {
        hub.inner.stream_input(&key, &block, ready);
        assert_eq!(rx.try_recv().unwrap(), key);
        assert_eq!(block.lock().unwrap().input_ready, ready);
        hub.inner.stream_input(&key, &block, ready);
        assert!(rx.try_recv().is_err());
    }
    block.lock().unwrap().ended = true;
    hub.inner.stream_input(&key, &block, true);
    assert_eq!(rx.try_recv().unwrap(), key);
    assert!(!block.lock().unwrap().input_ready && rx.try_recv().is_err());
}

#[test]
fn screen_references_keep_readable_tracker_names() {
    let over_ssh = |key: &str, label: &str| {
        let mut h = HostRuntime::test_connected(key, HashMap::new());
        h.label = label.into();
        h.is_local = false;
        h
    };
    let mut here = HostRuntime::test_connected("local", HashMap::new());
    here.is_local = true;
    let hosts: HashMap<String, HostRuntime> = [
        ("local".to_owned(), here),
        ("k1".to_owned(), over_ssh("k1", "dev-box")),
        ("k2".to_owned(), over_ssh("k2", "lab")),
        ("k3".to_owned(), over_ssh("k3", "lab")),
        ("k4".to_owned(), over_ssh("k4", "local")),
        ("k5".to_owned(), over_ssh("k5", "")),
    ]
    .into();
    let named = |key: &str| reference_authority_in(&hosts, key);
    assert_eq!(named("local").as_deref(), Some("local"));
    assert_eq!(named("k1").as_deref(), Some("dev-box"));
    assert_eq!((named("k2").as_deref(), named("k3").as_deref()), (Some("id:k2"), Some("id:k3")), "two hosts of one label");
    assert_eq!(named("k4").as_deref(), Some("id:k4"), "a host labelled as this computer is");
    assert_eq!(named("k5").as_deref(), Some("id:k5"), "no label");
    assert_eq!(named("gone"), None);
    assert_eq!(screen_reference(&named("k1").unwrap(), "scratch", "scratch"), "rex-screen://dev-box/scratch");
    assert_eq!(screen_reference(&named("k2").unwrap(), "qa", ""), "rex-screen://id%3Ak2/qa");
    assert_eq!(screen_reference("local", "qa-local", "Checkout QA"), "rex-screen://local/qa-local?title=Checkout%20QA");
}

fn reference_session(session: &str, block: &str) -> SessionView {
    serde_json::from_value(json!({
        "revision": 1, "session_id": session, "label": "Work",
        "windows": [{"window_id": "tab", "label": "Same title", "layers": [{"kind": "tiled", "layer_id": "split",
            "blocks": [{"creator_name": "com.superlogical.terminal", "block_id": block}]}]}]
    }))
    .unwrap()
}

#[test]
fn pane_references_use_the_saved_key_and_full_id_across_renames() {
    use olo_rex_link::agents::AgentReference;
    let hub = RexHub::test_offline(|_| {});
    let block = "01a21e9f-7628-7e12-bed7-d7d88603aa70";
    let key = |host: &str| BlockKey { host_key: host.into(), session_id: "work".into(), block_id: block.into() };
    for (id, label) in [("local", "Here"), ("lab west", "Office"), ("other", "Home")] {
        let (ctrl, _requests) = hub.rt.block_on(hub.test_requests());
        let mut host = HostRuntime::test_connected(id, [("work".into(), reference_session("work", block))].into());
        host.label = label.into();
        host.is_local = id == "local";
        host.control = Some(ctrl);
        hub.state.lock().unwrap().hosts.insert(id.into(), host);
    }
    let title = "  résumé / 'a' & b? #1  ";
    let west = hub.pane_reference(&key("lab west"), title).unwrap();
    let expected = "rex-agent://id%3Alab%20west/block:01a21e9f-7628-7e12-bed7-d7d88603aa70?name=r%C3%A9sum%C3%A9%20%2F%20%27a%27%20%26%20b%3F%20%231";
    assert_eq!(hub.resolve_reference(&west).as_deref(), Some(expected));
    {
        let mut st = hub.state.lock().unwrap();
        let host = st.hosts.get_mut("lab west").unwrap();
        host.label = "Home".into();
        host.sessions.get_mut("work").unwrap().windows[0].label = "New title".into();
    }
    assert_eq!(hub.resolve_reference(&west).as_deref(), Some(expected));
    for (host, authority) in [("local", "local"), ("lab west", "id:lab west"), ("other", "id:other")] {
        let chosen = hub.pane_reference(&key(host), title).unwrap();
        let reference = AgentReference::parse(&hub.resolve_reference(&chosen).unwrap()).unwrap();
        assert_eq!(reference.host.as_deref(), Some(authority));
        assert_eq!(reference.block, format!("block:{block}"));
        assert_eq!(reference.name.as_deref(), Some(title.trim()));
    }
}

#[test]
fn a_pane_reference_cannot_follow_a_closed_ambiguous_or_replaced_terminal() {
    let hub = RexHub::test_offline(|_| {});
    let (ctrl, _requests) = hub.rt.block_on(hub.test_requests());
    let (next, _other) = hub.rt.block_on(hub.test_requests());
    let key = BlockKey { host_key: "box".into(), session_id: "work".into(), block_id: "block:one".into() };
    let mut host = HostRuntime::test_connected("box", [("work".into(), reference_session("work", "block:one"))].into());
    // A plain HTTP connection can display a shell without Agent Screens.
    host.endpoint_raw = "http://127.0.0.1:8123".into();
    host.screens_conn_id = 0;
    host.control = Some(ctrl);
    let mut st = hub.state.lock().unwrap();
    st.hosts.insert("box".into(), host);
    let choice = st.pane_reference(&key, "Shell").unwrap();
    assert_eq!(st.resolve_reference(&choice).as_deref(), Some("rex-agent://id%3Abox/block:one?name=Shell"));
    st.hosts.get_mut("box").unwrap().sessions.insert("other".into(), reference_session("other", "one"));
    assert!(st.resolve_reference(&choice).is_none(), "the address must identify one pane on this host");
    st.hosts.get_mut("box").unwrap().sessions.remove("other");
    st.hosts.get_mut("box").unwrap().sessions.insert("work".into(), reference_session("work", "block:two"));
    assert!(st.resolve_reference(&choice).is_none(), "a new pane has the same title");
    st.hosts.get_mut("box").unwrap().sessions.insert("work".into(), reference_session("work", "block:one"));
    let runtime = || Arc::new(Mutex::new(BlockRuntime::new(80, 24, &TerminalTheme::default())));
    st.blocks.insert(key.clone(), runtime());
    let choice = st.pane_reference(&key, "Shell").unwrap();
    st.blocks.insert(key.clone(), runtime());
    assert!(st.resolve_reference(&choice).is_none(), "a different terminal has the same block ID");
    let choice = st.pane_reference(&key, "Shell").unwrap();
    st.hosts.get_mut("box").unwrap().conn_state = HostConnState::Disconnected;
    assert!(st.resolve_reference(&choice).is_none() && st.pane_reference(&key, "Shell").is_none());
    let host = st.hosts.get_mut("box").unwrap();
    host.conn_state = HostConnState::Connected;
    host.control = Some(next);
    assert!(st.resolve_reference(&choice).is_none(), "a reconnect can reuse all IDs");
    let choice = st.pane_reference(&key, "Shell").unwrap();
    st.hosts.get_mut("box").unwrap().host_instance_id = crate::screens_sock::next_host_instance_id();
    assert!(st.resolve_reference(&choice).is_none(), "a saved host was replaced");
}

/// The wheel over a pane goes where a local terminal sends it.
#[test]
fn the_wheel_goes_as_in_a_local_terminal() {
    assert_eq!(wheel_goes(false, false, false, true), Wheel::Scrollback, "a shell: its history");
    assert_eq!(wheel_goes(true, false, false, false), Wheel::Report, "a program with the mouse");
    assert_eq!(wheel_goes(true, true, false, false), Wheel::Scrollback, "Shift keeps it from the program");
    assert_eq!(wheel_goes(false, false, true, true), Wheel::Arrows, "a pager: arrows");
    assert_eq!(wheel_goes(false, false, true, false), Wheel::Nothing, "the alternate screen has no history");
    assert_eq!(wheel_goes(true, false, true, true), Wheel::Report, "an editor with the mouse");
    assert_eq!(arrows(true, 2, false), b"\x1b[A\x1b[A");
    assert_eq!(arrows(false, 1, true), b"\x1bOB");
}

/// A program that asked for the mouse is told of presses, drags and
/// releases where they are, and of the wheel; one that hasn't, of
/// nothing.
/// A pane's program in a title: a coding agent by its own name, Claude
/// Code's program being named by its version; any other by its name.
#[test]
fn an_agent_program_is_titled_by_the_agent() {
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    assert_eq!(b.program_title(), None);
    let running = |name: &str, path: &str| TerminalProcessSnapshot {
        foreground: Some(olo_rex_client::ProcessInfo { pid: 4210, name: name.to_owned(), path: Some(path.to_owned()), ..Default::default() }),
        ..Default::default()
    };
    b.process = Some(running("2.1.331", "/home/u/.local/share/claude/versions/2.1.331"));
    assert_eq!(b.program_title().as_deref(), Some("Claude Code"));
    b.process = Some(running("agy", "/home/u/.local/bin/agy"));
    assert_eq!(b.program_title().as_deref(), Some("Antigravity"));
    b.process = Some(running("htop", "/usr/bin/htop"));
    assert_eq!(b.program_title().as_deref(), Some("htop"));
    // (What the pane's head says by it, a folder after.)
    b.process = Some(running("2.1.331", "/home/u/.local/share/claude/versions/2.1.331"));
    assert_eq!(b.heading(None), ("Claude Code".to_owned(), false));
    b.pwd = "/home/you/work".to_owned();
    let name = "Claude Code — ~/work".to_owned();
    assert_eq!(b.heading(Some("/home/you")), (name.clone(), true));
    // A program can supply exactly the same text as its own title.
    b.title = name.clone();
    assert_eq!(b.heading(Some("/home/you")), (name, false));
}

#[test]
fn the_mouse_is_reported_to_a_program_that_asked() {
    use olo_rex_vt::input::{KeyMods, MouseAction, MouseButton};
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    assert_eq!(b.mouse_report(MouseAction::Press, Some(MouseButton::Left), KeyMods::NONE, (2, 3)), None, "not asked");
    // Button events and SGR's encoding, as vim and tmux ask.
    b.terminal.vt_write(b"\x1b[?1002h\x1b[?1006h");
    assert_eq!(b.mouse_report(MouseAction::Press, Some(MouseButton::Left), KeyMods::NONE, (2, 3)).as_deref(), Some(&b"\x1b[<0;3;4M"[..]));
    assert_eq!(b.mouse_held, Some(MouseButton::Left));
    assert_eq!(b.mouse_report(MouseAction::Motion, Some(MouseButton::Left), KeyMods::NONE, (4, 3)).as_deref(), Some(&b"\x1b[<32;5;4M"[..]), "dragged");
    assert_eq!(b.mouse_report(MouseAction::Release, Some(MouseButton::Left), KeyMods::NONE, (4, 3)).as_deref(), Some(&b"\x1b[<0;5;4m"[..]));
    assert_eq!(b.mouse_held, None);
    assert_eq!(b.mouse_report(MouseAction::Press, Some(MouseButton::Four), KeyMods::NONE, (0, 0)).as_deref(), Some(&b"\x1b[<64;1;1M"[..]), "the wheel up");
    assert_eq!(b.mouse_held, None, "a wheel's step isn't held");
    // Plain tracking: a move with no button isn't wanted.
    b.terminal.vt_write(b"\x1b[?1002l\x1b[?1000h");
    assert_eq!(b.mouse_report(MouseAction::Motion, None, KeyMods::NONE, (1, 1)), None);
}

/// Ben's case (2026-12-02: "i seleted stuff and now it wont
/// unselect"): everything selected in a pane whose program has the
/// mouse, then a click. The click is the program's and what was
/// selected is let go (the pane told, to draw again); where the program
/// hasn't the mouse nothing is reported and the selection is the
/// pane's own click's to let go of; a move and a release let go of
/// nothing; nor does a click in Copy Mode, whose selection is its own.
#[test]
fn a_press_told_to_the_program_lets_go_of_what_is_selected() {
    use olo_rex_vt::input::{KeyMods, MouseAction, MouseButton};
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    b.terminal.vt_write(b"one two three\r\nfour\r\n");
    b.terminal.select_all().expect("select all");
    assert_eq!(b.press_report(MouseButton::Left, KeyMods::NONE, (2, 1)), None, "not asked: the pane's own click");
    assert!(b.terminal.has_selection());
    b.terminal.vt_write(b"\x1b[?1002h\x1b[?1006h");
    assert!(b.mouse_report(MouseAction::Motion, None, KeyMods::NONE, (3, 1)).is_none() && b.terminal.has_selection(), "a move");
    assert_eq!(b.press_report(MouseButton::Left, KeyMods::NONE, (2, 1)), Some((b"\x1b[<0;3;2M".to_vec(), true)));
    assert!(!b.terminal.has_selection());
    // (Nothing selected: nothing to draw again for.)
    assert!(b.mouse_report(MouseAction::Release, Some(MouseButton::Left), KeyMods::NONE, (2, 1)).is_some());
    assert_eq!(b.press_report(MouseButton::Right, KeyMods::NONE, (2, 1)).map(|(_, unselected)| unselected), Some(false));
    // The wheel's step too: what the program shows moves under it.
    b.terminal.select_all().expect("select all");
    assert_eq!(b.press_report(MouseButton::Four, KeyMods::NONE, (0, 0)).map(|(_, unselected)| unselected), Some(true));
    // Copy Mode's selection stays.
    b.terminal.select_all().expect("select all");
    b.copy_mode = Some(crate::copy_mode::CopyMode::enter(&b.terminal, 0, 0));
    assert_eq!(b.press_report(MouseButton::Left, KeyMods::NONE, (2, 1)).map(|(_, unselected)| unselected), Some(false));
    assert!(b.terminal.has_selection());
}
use olo_rex_vt::try_decode_snapshot_prefix;

/// Tabs are told apart: by the name given, the program's title, the
/// folder; two that say the same, by their folders; two in the same
/// folder, by their place.
#[test]
fn tabs_are_told_apart() {
    let names = |tabs: &[(Option<&str>, &str, &str)]| tab_names(tabs);
    assert_eq!(names(&[(Some("build"), "cargo", "/w/olo"), (None, "vim", "/w/olo"), (None, "", "/w/rex/"), (None, "", "")]), ["build", "vim", "rex", "Tab 4"]);
    assert_eq!(names(&[(None, "shell", "/w/olo"), (None, "shell", "/w/rex")]), ["shell · olo", "shell · rex"]);
    assert_eq!(names(&[(None, "shell", "/w/olo"), (None, "shell", "/w/olo"), (None, "shell", "")]), ["shell · olo", "shell · olo 2", "shell"]);
    assert_eq!(names(&[(None, "shell", "/w/olo"), (None, "shell", "/w/olo")]), ["shell", "shell 2"], "one folder tells nothing apart");
    assert_eq!(names(&[(None, "shell", ""), (None, "shell", ""), (None, "shell", "")]), ["shell", "shell 2", "shell 3"]);
    // A name the person gave is left alone, twice too.
    assert_eq!(names(&[(Some("a"), "x", ""), (Some("a"), "y", "")]), ["a", "a"]);
    // A folder that is the title already isn't said twice.
    assert_eq!(names(&[(None, "", "/w/olo"), (None, "", "/w/olo")]), ["olo", "olo 2"]);
}

/// A tab the person named has that name; one the server named by
/// its id has none.
#[test]
fn a_tabs_name_is_one_it_was_given() {
    let tab = |label: &str| olo_rex_client::WindowView { window_id: "window:01a201ce-027a-7b3e-b0f9-261f65bb795d".into(), label: label.into(), ..Default::default() };
    assert_eq!(tab_label(&tab("build")), Some("build"));
    assert_eq!(tab_label(&tab("Window 65bb795d")), None);
    assert_eq!(tab_label(&tab("")), None);
    assert_eq!(tab_label(&tab("Window 12345678")), Some("Window 12345678"), "a name of that shape that isn't its id's end is a name");
    assert_eq!(tab_label(&tab("Window shopping")), Some("Window shopping"));
}

/// What was typed while a request was on its way goes together, in
/// order; a key event, another pane's text and a change of focus
/// keep their places between.
#[test]
fn a_silent_host_is_said_by_the_second_then_by_the_minute() {
    let said = |local, secs| silent_said(if local { "This computer" } else { "far" }, local, Duration::from_secs(secs));
    assert_eq!(said(false, 2), "“far” hasn’t answered for 2 seconds");
    assert_eq!(said(false, 59), "“far” hasn’t answered for 59 seconds");
    assert_eq!(said(false, 60), "“far” hasn’t answered for over a minute");
    assert_eq!(said(false, 119), "“far” hasn’t answered for over a minute");
    assert_eq!(said(false, 185), "“far” hasn’t answered for over 3 minutes");
    assert_eq!(said(true, 4), "This computer hasn’t answered for 4 seconds");
    // (On the host's own row, without its name.)
    assert_eq!(silent_tip(Duration::from_secs(4)), "Hasn’t answered for 4 seconds");
    assert_eq!(silent_tip(Duration::from_secs(75)), "Hasn’t answered for over a minute");
    assert_eq!(silent_tip(Duration::from_secs(185)), "Hasn’t answered for over 3 minutes");
}

#[test]
fn what_waits_is_written_together_in_order() {
    use std::collections::VecDeque;
    let text = |block: &str, text: &str| HostInputOp::Write { session_id: "s".into(), block_id: block.into(), text: text.into(), seq: 0 };
    let key = || HostInputOp::Key {
        session_id: "s".into(),
        block_id: "a".into(),
        seq: 0,
        event: RexKeyEvent { key: "key_c".into(), mods: "ctrl".into(), consumed_mods: String::new(), text: String::new(), unshifted_codepoint: 99, composing: false, action: "press".into() },
    };
    let mut waiting: VecDeque<HostInputOp> =
        [text("a", "e"), text("a", "c"), text("a", "ho"), key(), text("a", " x"), text("b", "ls"), text("a", "\r"), HostInputOp::Otalk(Box::pin(async {})), text("a", "after")].into();
    let mut out = Vec::new();
    while let Some(op) = typed_together(&mut waiting) {
        out.push(match op {
            HostInputOp::Write { block_id, text, .. } => format!("{block_id}:{text}"),
            HostInputOp::Key { .. } => "key".to_owned(),
            HostInputOp::Own { .. } => "own".to_owned(),
            HostInputOp::Otalk(_) => "otalk".to_owned(),
        });
    }
    assert_eq!(out, ["a:echo", "key", "a: x", "b:ls", "a:\r", "otalk", "a:after"]);
    assert!(typed_together(&mut waiting).is_none());
}

#[test]
fn a_terminal_notification_may_have_only_a_body() {
    let mut pane = BlockRuntime::new(40, 12, &TerminalTheme::default());
    let now = Instant::now();
    let blank = serde_json::json!({"title":"  ", "body":"\n"});
    assert!(pane.terminal_notice(1, now, false, &blank).is_none());
    assert!(!pane.unread);
    let invalid = serde_json::json!({"title":1, "body":"Message"});
    assert!(pane.terminal_notice(2, now, false, &invalid).is_none());
    assert!(!pane.unread);
    let body = serde_json::json!({"body":"Reminder\n"});
    assert_eq!(pane.terminal_notice(3, now, false, &body), Some((olo_kit::words::tr("Terminal").to_owned(), "Reminder".into())));
    assert!(pane.unread);
    let duplicate = serde_json::json!({"title":"", "body":"Reminder"});
    assert!(pane.terminal_notice(4, now, false, &duplicate).is_none());
    let other = serde_json::json!({"title":"", "body":"Event"});
    assert_eq!(pane.terminal_notice(5, now, false, &other), Some((olo_kit::words::tr("Terminal").to_owned(), "Event".into())));
}

#[test]
fn terminal_notices_only_merge_matching_messages_and_never_replay_muted_input() {
    let mut pane = BlockRuntime::new(40, 12, &TerminalTheme::default());
    let now = Instant::now();
    let first = serde_json::json!({"title":"Build\n", "body":"done"});
    let other = serde_json::json!({"title":"Deploy", "body":"done"});
    assert_eq!(pane.terminal_notice(1, now, false, &first), Some(("Build".into(), "done".into())));
    assert!(pane.terminal_notice(2, now, false, &first).is_none());
    assert!(pane.terminal_notice(3, now, false, &other).is_some());
    assert!(pane.terminal_notice(4, now, true, &Value::Null).is_some());
    assert!(pane.terminal_notice(1, now, true, &Value::Null).is_none());
    pane.muted = true;
    pane.set_user_unread(false);
    assert!(pane.terminal_notice(5, now, false, &first).is_none());
    pane.muted = false;
    assert!(pane.terminal_notice(5, now, false, &first).is_none());
    assert!(!pane.unread);
    assert!(pane.terminal_notice(6, now, false, &first).is_some());
    assert!(pane.unread);
}

/// A pane unread because its agent asked leave is unread no longer
/// once it stops asking; one that failed, or whose bell rang, stays
/// unread until it is seen.
#[test]
fn a_pane_unread_for_a_question_is_read_once_it_is_answered() {
    use AgentActivity::{Blocked, Error, Idle, Working};
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    // Asked, and answered by somebody else: nothing left to see.
    b.marked_unread(Some(Blocked));
    assert!(b.unread && b.unread_cleared_at.is_none());
    b.activity_went(Blocked, Working);
    assert!(!b.unread && b.unread_cleared_at.is_some(), "its question answered, the pane is read");
    // Still asking: still unread (a change that isn't an answer changes nothing).
    b.marked_unread(Some(Blocked));
    b.activity_went(Working, Blocked);
    assert!(b.unread);
    // It failed: news until seen, whatever it does next.
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    b.marked_unread(Some(Error));
    b.activity_went(Error, Idle);
    assert!(b.unread, "a failure is unread until it is seen");
    // Asked, and its bell rang besides: the bell is still to be seen.
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    b.marked_unread(Some(Blocked));
    b.marked_unread(None);
    b.activity_went(Blocked, Working);
    assert!(b.unread, "a bell is unread until it is seen");
    // Failed first, then asked: the failure is still to be seen.
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    b.marked_unread(Some(Error));
    b.marked_unread(Some(Blocked));
    b.activity_went(Blocked, Working);
    assert!(b.unread);
}

#[test]
fn reorders_and_recovered_metadata_follow_the_server() {
    let mut rows = ["a", "b", "c"].map(|id| SessionSummary { session_id: id.into(), label: id.into() }).to_vec();
    move_session(&mut rows, "c", Some("b"));
    assert_eq!(rows[1].session_id, "c");
    let mut block = BlockRuntime::new(40, 12, &TerminalTheme::default());
    block.set_ports(3, PortsSnapshot { status: "current".into(), ..Default::default() });
    block.set_ports(2, PortsSnapshot::default());
    assert_eq!(block.ports.status, "current");
    block.status_snapshot(Some(olo_rex_client::RpcResult { seq: 5, payload: vec![ProgramStatusRecord { state: "done".into(), ..Default::default() }] }));
    block.status_snapshot(Some(olo_rex_client::RpcResult { seq: 4, payload: vec![] }));
    assert_eq!(block.agent_activity, AgentActivity::Done);
}
#[test]
fn transfer_references_use_the_wire_format() {
    for direction in ["upload", "download"] {
        let r = transfer_reference(direction);
        let uuid = r.strip_prefix(&format!("{direction}:")).unwrap();
        assert_eq!(uuid, uuid::Uuid::parse_str(uuid).unwrap().to_string());
    }
}

#[test]
fn foreground_event_preserves_snapshot_fields() {
    let mut p = Some(serde_json::from_value(json!({"child":{"pid":1,"name":"shell"},"home":"/fixture","last_exit":{"exit_code":7}})).unwrap());
    assert_eq!(merge_process(&mut p, &json!({"generation":3,"foreground":{"pid":2,"name":"editor","cwd":"/fixture/work"}})).as_deref(), Some("/fixture/work"));
    let p = p.unwrap();
    assert_eq!(p.child.unwrap().pid, 1);
    assert_eq!(p.home.as_deref(), Some("/fixture"));
    assert_eq!(p.last_exit.unwrap().exit_code, 7);
    assert!(!crate::settings::HostBridgePolicy::remote_default().allow_remote_control);
}

#[test]
fn only_a_complete_download_can_become_a_preview() {
    let mut bytes = Vec::new();
    assert!(!preview_complete(&mut bytes, 2, Ok(Some(vec![1, 2]))).unwrap());
    assert!(preview_complete(&mut bytes, 2, Err(olo_rex_client::RexError::Closed("interrupted".into()))).is_err());
    assert!(preview_complete(&mut bytes, 3, Ok(None)).is_err());
    assert!(preview_complete(&mut bytes, 2, Ok(None)).unwrap());
    assert_eq!(bytes, [1, 2]);
}

/// Open in Tracker opens where the pane's program works now, else
/// where its agent was started, else home: on this computer as a
/// folder, on a host as `rex://HOST/PATH`.
#[test]
fn open_in_tracker_goes_to_the_agents_own_folder() {
    let live = |dirs: &[&str]| dirs.iter().map(|d| (*d).to_owned()).collect::<Vec<_>>();
    let here = |p: &str| TrackerPlace::Here(PathBuf::from(p));
    // Where it works now first; a folder gone (" (deleted)") isn't one.
    assert_eq!(tracker_place(true, "local", &live(&["/home/you/worktrees/agent-a"]), Some("/home/you/src/olo"), Some("/home/you")), here("/home/you/worktrees/agent-a"));
    assert_eq!(tracker_place(true, "local", &live(&["/var/tmp/x (deleted)", "/home/you/worktrees/b"]), None, Some("/home/you")), here("/home/you/worktrees/b"));
    // Then where its agent was started: an exited child, or one whose host hasn't said yet.
    assert_eq!(tracker_place(true, "local", &live(&[]), Some("/home/you/worktrees/agent-a"), Some("/home/you")), here("/home/you/worktrees/agent-a"));
    assert_eq!(tracker_place(true, "local", &live(&[""]), Some("~/worktrees/b"), Some("/home/you")), here("/home/you/worktrees/b"));
    // Then home.
    assert_eq!(tracker_place(true, "local", &live(&[]), None, Some("/home/you")), here("/home/you"));
    assert_eq!(tracker_place(true, "local", &live(&[]), Some(""), None), here("/"));
    // A host's: its own path, as Tracker reaches it, spaces and all.
    assert_eq!(tracker_place(false, "dev-box", &live(&["/srv/work tree"]), Some("/srv/other"), None), TrackerPlace::There("rex://dev-box/srv/work%20tree".into()));
    assert_eq!(tracker_place(false, "dev-box", &live(&[]), Some("/srv/worktrees/agent-a"), None), TrackerPlace::There("rex://dev-box/srv/worktrees/agent-a".into()));
    assert_eq!(tracker_place(false, "Dev Box", &live(&[]), None, Some("/home/you")), TrackerPlace::There("rex://Dev%20Box/~".into()));
}

#[test]
fn remote_pane_links_cannot_enter_desktop_path_or_app_dispatch() {
    use olo_rex_term::links::{LinkTarget, hover};

    let hosts = ["build-a", "build-a.example.test"];
    let printed = vec![("sample://example.test/report".chars().collect(), false)];
    let named = vec![("a report".chars().collect(), false)];
    let plain = hover(&printed, 0, 1, &|_, _| None).expect("the plain URL candidate");
    let osc = hover(&named, 0, 1, &|_, _| Some("reports/fixture.txt".into())).expect("the named URL candidate");
    let mut outcomes: Vec<_> = [plain, osc]
        .into_iter()
        .map(|link| match link.target {
            LinkTarget::Url(url) => classify_pane_link(false, &hosts, &url),
            LinkTarget::FilePath { .. } => panic!("a URL candidate became a path"),
        })
        .collect();
    outcomes.push(classify_pane_link(false, &hosts, "rex://local/fixture/report.txt"));
    assert!(outcomes.iter().all(|action| matches!(action, PaneLinkAction::Invalid(_))), "{outcomes:?}");
}

#[test]
fn pane_file_links_resolve_on_remote_host_instead_of_local_desktop() {
    let host_a = ["build-a", "build-a.example.com"];
    // Remote OSC 8 file: URI (triple-slash and single-slash) reveals on that remote host.
    assert_eq!(
        classify_pane_link(false, &host_a, "file:///var/tmp/olo-agents/opus-mail/search-light-1.png"),
        PaneLinkAction::RevealRemoteAbsPath("/var/tmp/olo-agents/opus-mail/search-light-1.png".into())
    );
    assert_eq!(classify_pane_link(false, &host_a, "file:/var/tmp/shot.png"), PaneLinkAction::RevealRemoteAbsPath("/var/tmp/shot.png".into()));
    // Same-host authority + percent-encoding + trailing space + fragment.
    assert_eq!(classify_pane_link(false, &host_a, "FILE://build-a/var/tmp/shot%201.png#L4"), PaneLinkAction::RevealRemoteAbsPath("/var/tmp/shot 1.png".into()));
    assert_eq!(classify_pane_link(false, &host_a, "file:///var/tmp/report%20"), PaneLinkAction::RevealRemoteAbsPath("/var/tmp/report ".into()));
    assert_eq!(classify_pane_link(false, &host_a, "file://localhost/var/tmp/a.png"), PaneLinkAction::RevealRemoteAbsPath("/var/tmp/a.png".into()));
    // Foreign remote host authority is rejected instead of opening A's copy.
    assert!(matches!(classify_pane_link(false, &host_a, "file://build-b/srv/report.pdf"), PaneLinkAction::Invalid(_)));
    // Literal root `/~` cannot be distinguished from `$HOME` in rex://HOST/~/… and is rejected.
    assert!(matches!(classify_pane_link(false, &host_a, "file:///~/notes"), PaneLinkAction::Invalid(_)));
    // Malformed, relative, dot-only, invalid-%-escape, and NUL remote file: URIs never fall through.
    for bad in ["file://", "file:relative.png", "file://./var/tmp/a.png", "file:///var/tmp/a%00b", "file:///var/tmp/a%2G.png", "file:///var/tmp/a%+0.png"] {
        assert!(matches!(classify_pane_link(false, &host_a, bad), PaneLinkAction::Invalid(_)), "expected Invalid for remote {bad}");
    }
    // Local file: URI keeps direct local-handler dispatch (OpenLocalFile) and rejects foreign/dot-only authorities.
    assert_eq!(classify_pane_link(true, &[], "file:///home/dev/a.png"), PaneLinkAction::OpenLocalFile(PathBuf::from("/home/dev/a.png")));
    assert_eq!(classify_pane_link(true, &[], "file:/home/dev/a.png"), PaneLinkAction::OpenLocalFile(PathBuf::from("/home/dev/a.png")));
    assert_eq!(classify_pane_link(true, &[], "file://localhost/home/dev/a.png"), PaneLinkAction::OpenLocalFile(PathBuf::from("/home/dev/a.png")));
    assert!(matches!(classify_pane_link(true, &[], "file://other-box.invalid/var/tmp/a.png"), PaneLinkAction::Invalid(_)));
    assert!(matches!(classify_pane_link(true, &[], "file://./etc/passwd"), PaneLinkAction::Invalid(_)));
    // rex:// and https:// keep their dedicated paths.
    assert_eq!(classify_pane_link(false, &host_a, "rex://dev-box/var/tmp/a.png"), PaneLinkAction::OpenTrackerUri("rex://dev-box/var/tmp/a.png".into()));
    assert_eq!(classify_pane_link(false, &host_a, "https://example.com/docs"), PaneLinkAction::OpenUrl);

    // Remote bridge `olo open file:...` on a remote host labeled `Local` uses tagged `id:KEY`
    // for both files and directories, preserves trailing spaces & newlines, and rejects foreign hosts / `/~/…`.
    let mut hosts = HashMap::new();
    let mut host_a_rt = host_over_ssh("remote-k1", "Local", 1, 1);
    host_a_rt.endpoint = Some(RexEndpoint::parse("ssh://you@alpha.example", Arc::new(SshSessionPool::default()), None).unwrap());
    host_a_rt.label = "beta.example".into();
    let mut host_b_rt = host_over_ssh("remote-k2", "Beta", 2, 1);
    host_b_rt.endpoint = Some(RexEndpoint::parse("ssh://you@beta.example", Arc::new(SshSessionPool::default()), None).unwrap());
    hosts.insert("remote-k1".into(), host_a_rt);
    hosts.insert("remote-k2".into(), host_b_rt);
    let names = host_known_names_in(&hosts, "remote-k1");
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    // Host A's display label `beta.example` collides with Host B's actual SSH endpoint and must NOT match Host A.
    assert!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file://beta.example/srv/report").is_err());
    assert!(matches!(classify_pane_link(false, &refs, "file://beta.example/srv/report"), PaneLinkAction::Invalid(_)));
    assert_eq!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file://alpha.example/var/tmp/reports"), Ok("rex://id:remote-k1/var/tmp/reports".into()));
    assert_eq!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file:/var/tmp/report%20"), Ok("rex://id:remote-k1/var/tmp/report%20".into()));
    assert_eq!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file:///var/tmp/report%0A"), Ok("rex://id:remote-k1/var/tmp/report%0A".into()));
    assert!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file://build-b/var/tmp/x.png").is_err());
    assert!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file:///~/notes").is_err());
    assert!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file:///~/../etc/hosts").is_err());
    assert!(classify_remote_bridge_file_uri("remote-k1", true, &refs, "file:///~/..").is_err());
    assert!(classify_remote_bridge_file_uri("remote-k1", false, &refs, "file:///var/tmp/x.png").is_err());

    // Tagged `id:KEY` lookup never falls back to another host labeled `id:KEY` when KEY is removed,
    // and replies to tagged `id:KEY` requests preserve the tagged authority even if the host has a unique label.
    let hub = RexHub::test_offline(|_| {});
    {
        let mut st = hub.state.lock().unwrap();
        st.hosts.insert("a".into(), host_over_ssh("a", "Build", 1, 1));
        st.hosts.insert("b".into(), host_over_ssh("b", "id:missing", 2, 1));
    }
    assert_eq!(crate::files_sock::find_host_key_for_test(&hub.state.lock().unwrap(), "id:missing"), None);
    assert_eq!(crate::files_sock::answers_name_for_test(&hub.state, "id:a").as_deref(), Ok("id:a"));
    assert_eq!(tracker_unreachable_reason(&hub.state.lock().unwrap(), "a"), "That host’s files aren’t reachable in Tracker.");
    assert_eq!(tracker_unreachable_reason(&hub.state.lock().unwrap(), "gone"), "That host is no longer connected.");
}

#[test]
fn agent_reforward_backoff_recovers_fast_after_healthy_run_and_caps_failures() {
    let mut backoff = Duration::from_secs(1);
    // Transient failures / rapid drops double from 1 s up to 30 s.
    assert_eq!(agent_reforward_delay(None, &mut backoff), Duration::from_secs(1));
    assert_eq!(agent_reforward_delay(Some(Duration::from_secs(2)), &mut backoff), Duration::from_secs(2));
    assert_eq!(agent_reforward_delay(None, &mut backoff), Duration::from_secs(4));
    assert_eq!(agent_reforward_delay(None, &mut backoff), Duration::from_secs(8));
    assert_eq!(agent_reforward_delay(None, &mut backoff), Duration::from_secs(16));
    assert_eq!(agent_reforward_delay(None, &mut backoff), Duration::from_secs(30));
    assert_eq!(agent_reforward_delay(None, &mut backoff), Duration::from_secs(30));
    // After a healthy channel (>= 10 s), recover in 250 ms and reset failure backoff to 1 s.
    assert_eq!(agent_reforward_delay(Some(Duration::from_secs(15)), &mut backoff), Duration::from_millis(250));
    assert_eq!(agent_reforward_delay(None, &mut backoff), Duration::from_secs(1));
}

#[test]
fn terminal_reattach_stops_after_host_key_refusal() {
    use olo_rex_client::RexError;

    let host = "ssh.example:22".to_owned();
    let errors = [
        RexError::SshHostUnknown(host.clone()),
        RexError::SshHostChanged { host: host.clone(), line: 1, path: "known_hosts".into() },
        RexError::SshHostRevoked { host, line: 2, path: "known_hosts".into() },
        RexError::Timeout,
    ];
    assert_eq!(errors.each_ref().map(attach_again), [false, false, false, true]);
}

#[test]
fn agent_reforward_stops_after_changed_or_revoked_host_key() {
    use olo_rex_client::RexError;

    let host = "ssh.example:22".to_owned();
    let errors = [
        RexError::SshHostUnknown(host.clone()),
        RexError::SshAgentIdentityChanged(host.clone()),
        RexError::SshHostChanged { host: host.clone(), line: 1, path: "known_hosts".into() },
        RexError::SshHostRevoked { host, line: 2, path: "known_hosts".into() },
        RexError::Timeout,
    ];
    let outcomes = errors.each_ref().map(|error| (agent_reforward_permanent(error, true), agent_reforward_permanent(error, false)));
    assert_eq!(outcomes, [(true, false), (true, false), (true, true), (true, true), (false, false)]);
    assert!(routes::needs_attention(&errors[1]));
    assert!(!attach_again(&errors[1]));
}

/// Minimal RFC 3174 SHA-1 for in-process RFC 6455 WebSocket handshakes in
/// unit tests (avoids spawning external server processes).
fn test_sha1(input: &[u8]) -> [u8; 20] {
    let mut msg = input.to_vec();
    let bit_len = (msg.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// Spin up an in-process mock Rex control endpoint over `tokio::io::duplex`
/// returning a real connected `ControlClient` for hub lifecycle tests.
async fn mock_control_client() -> (ControlClient, tokio::task::JoinHandle<()>) {
    mock_control(None, None).await
}

type Exchange = (Value, tokio::sync::oneshot::Sender<Value>);

impl RexHub {
    pub(crate) fn test_attach_while_finding(&self, block: &Arc<Mutex<BlockRuntime>>, snapshot: &[u8]) {
        let screen = crate::attach::Attachment::snapshot().push(snapshot).unwrap().unwrap();
        let generation = {
            let mut b = block.lock().unwrap();
            b.restore_terminal(screen.terminal.unwrap()).unwrap();
            b.live_output(&screen.live);
            assert!(b.finding);
            b.find_generation
        };
        let _guard = self.rt.enter();
        self.inner.search_on_worker(block.clone(), generation);
    }

    pub(crate) async fn test_requests(&self) -> (ControlClient, tokio::sync::mpsc::UnboundedReceiver<Exchange>) {
        self.test_requests_at(None).await
    }

    pub(crate) async fn test_requests_at(&self, revision: Option<u32>) -> (ControlClient, tokio::sync::mpsc::UnboundedReceiver<Exchange>) {
        let (send, requests) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl, _peer) = mock_control(Some(send), revision).await;
        (ctrl, requests)
    }

    pub(crate) async fn test_requests_between(
        &self,
        offered: olo_rex_client::ApiRange,
        server: olo_rex_client::ApiRange,
        selected: u32,
    ) -> Result<(ControlClient, tokio::sync::mpsc::UnboundedReceiver<Exchange>), olo_rex_client::RexError> {
        let (send, requests) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl, _peer) = mock_control_in(Some(send), Some(selected), offered, server).await?;
        Ok((ctrl, requests))
    }

    pub(crate) async fn test_replies(&self) -> (ControlClient, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        let (ctrl, mut requests) = self.test_requests().await;
        let (send, replies) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some((request, reply)) = requests.recv().await {
                if request["method"] == "client.reply" {
                    let _ = send.send(request["payload"].clone());
                }
                let _ = reply.send(json!({}));
            }
        });
        (ctrl, replies)
    }

    // Capture the FIFO entries before a transport or a server encoder sees them.
    pub(crate) fn test_tab_creation(&self, host: &str) -> impl FnMut(Option<&str>) {
        let (send, mut queue) = tokio::sync::mpsc::unbounded_channel();
        self.state.lock().unwrap().hosts.get_mut(host).unwrap().window_tx = Some(send);
        move |id| {
            let HostWindowOp::CreateWindow { on_created, .. } = queue.try_recv().expect("the New Tab request") else { panic!("expected New Tab") };
            if let Some(completed) = on_created {
                completed(id.map(str::to_owned));
            }
        }
    }

    pub(crate) fn test_size_claims(&self, host: &str) -> impl FnMut() -> Vec<(String, Vec<String>)> {
        let (send, mut commands) = tokio::sync::mpsc::unbounded_channel();
        self.state.lock().unwrap().hosts.get_mut(host).unwrap().input_tx = Some(send);
        move || {
            let mut claims = Vec::new();
            while let Ok(op) = commands.try_recv() {
                if let HostInputOp::Own { session_id, block_ids } = op {
                    claims.push((session_id, block_ids));
                }
            }
            claims
        }
    }

    pub(crate) fn test_terminal_writes(&self, host: &str) -> impl FnMut() -> Vec<Value> {
        let (send, mut commands) = tokio::sync::mpsc::unbounded_channel();
        self.state.lock().unwrap().hosts.get_mut(host).unwrap().input_tx = Some(send);
        move || {
            let mut received = Vec::new();
            while let Ok(op) = commands.try_recv() {
                match op {
                    HostInputOp::Key { session_id, block_id, event, .. } => received.push(json!([session_id, block_id, event])),
                    HostInputOp::Write { session_id, block_id, text, .. } => received.push(json!([session_id, block_id, text])),
                    HostInputOp::Own { .. } => {}
                    HostInputOp::Otalk(_) => panic!("Unexpected queued action in terminal input"),
                }
            }
            received
        }
    }

    // The fixture has no terminal stream. Run the actual action futures
    // in order and leave requests and replies to the control connection.
    pub(crate) fn test_action_queue(&self, ctrl: &ControlClient) {
        self.test_action_queue_on("local", ctrl);
    }

    pub(crate) fn test_action_queue_on(&self, host: &str, ctrl: &ControlClient) {
        let (send, mut commands) = tokio::sync::mpsc::unbounded_channel();
        let mut st = self.state.lock().unwrap();
        let host = st.hosts.get_mut(host).unwrap();
        host.control = Some(ctrl.clone());
        host.input_tx = Some(send);
        self.rt.spawn(async move {
            while let Some(HostInputOp::Otalk(work)) = commands.recv().await {
                work.await;
            }
        });
    }

    pub(crate) async fn test_event(&self, ctrl: &ControlClient, kind: &str, payload: Value) {
        self.test_event_at(ctrl, 1, kind, payload).await;
    }

    pub(crate) async fn test_event_at(&self, ctrl: &ControlClient, seq: u64, kind: &str, payload: Value) {
        // A known unrestricted caller keeps the fixture off the host's agents service.
        if kind == "client_perform_requested" {
            POLICIES_SAID.lock().unwrap().insert(("local".into(), String::new(), 0), (Instant::now(), None));
        }
        self.inner.handle_control_event("local", ctrl, &RexEndpoint::Unix(PathBuf::new()), seq, ControlEvent::parse(kind, payload)).await;
    }
}

async fn mock_control(requests: Option<tokio::sync::mpsc::UnboundedSender<Exchange>>, revision: Option<u32>) -> (ControlClient, tokio::task::JoinHandle<()>) {
    let server = olo_rex_client::ApiRange { min: 1, max: revision.unwrap_or(19) };
    mock_control_in(requests, revision, Default::default(), server).await.expect("mock control connect")
}

async fn mock_control_in(
    requests: Option<tokio::sync::mpsc::UnboundedSender<Exchange>>,
    revision: Option<u32>,
    offered: olo_rex_client::ApiRange,
    server: olo_rex_client::ApiRange,
) -> Result<(ControlClient, tokio::task::JoinHandle<()>), olo_rex_client::RexError> {
    use base64::Engine as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
    let srv = tokio::spawn(async move {
        let mut req = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let Ok(n) = server_io.read(&mut buf).await else { return };
            if n == 0 {
                return;
            }
            req.extend_from_slice(&buf[..n]);
            if req.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&req);
        let key = text.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-key")).map(|(_, v)| v.trim().to_owned())).unwrap();
        let accept = base64::engine::general_purpose::STANDARD.encode(test_sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes()));
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: {}\r\n\r\n",
            olo_rex_client::CONTROL_SUBPROTOCOL
        );
        let _ = server_io.write_all(resp.as_bytes()).await;
        // Read client hello WS frame, then send minimal Welcome text frame.
        let mut hdr = [0u8; 2];
        if server_io.read_exact(&mut hdr).await.is_err() {
            return;
        }
        let mut len = (hdr[1] & 0x7f) as usize;
        if len == 126 {
            let mut b2 = [0u8; 2];
            let _ = server_io.read_exact(&mut b2).await;
            len = u16::from_be_bytes(b2) as usize;
        }
        let masked = (hdr[1] & 0x80) != 0;
        if masked {
            let mut mask = [0u8; 4];
            let _ = server_io.read_exact(&mut mask).await;
        }
        let mut payload = vec![0u8; len];
        let _ = server_io.read_exact(&mut payload).await;
        let mut welcome = json!({"type":"welcome","protocol":"rex.control.v1","limits":{"max_message_bytes":1048576},
            "api_revision":revision.unwrap_or(19),"api_server_revision":server.max,"api_min_revision":server.min});
        if revision.is_some() {
            welcome["client"] = json!({"id":"fixture","reconnect_token":"temporary"});
        }
        let welcome = welcome.to_string();
        let wbytes = welcome.as_bytes();
        let mut frame = vec![0x81u8];
        if wbytes.len() < 126 {
            frame.push(wbytes.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(wbytes.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(wbytes);
        let _ = server_io.write_all(&frame).await;
        let _ = server_io.flush().await;
        if let Some(requests) = requests {
            let (mut server_io, writer) = tokio::io::split(server_io);
            let writer = Arc::new(tokio::sync::Mutex::new(writer));
            while server_io.read_exact(&mut hdr).await.is_ok() {
                let length = match hdr[1] & 127 {
                    126 => usize::from(server_io.read_u16().await.unwrap()),
                    127 => panic!("oversized frame in the reply fixture"),
                    n => usize::from(n),
                };
                let mut mask = [0u8; 4];
                server_io.read_exact(&mut mask).await.unwrap();
                let mut data = vec![0; length];
                server_io.read_exact(&mut data).await.unwrap();
                if hdr[0] & 15 != 1 {
                    continue;
                }
                for (i, byte) in data.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
                let request: Value = serde_json::from_slice(&data).unwrap();
                let id = request["id"].clone();
                let (send, receive) = tokio::sync::oneshot::channel();
                if requests.send((request, send)).is_err() {
                    return;
                }
                let writer = writer.clone();
                tokio::spawn(async move {
                    let Ok(payload) = receive.await else { return };
                    let envelope = match payload.get("$test_rpc_error") {
                        Some(error) => json!({"type":"response","id":id,"seq":0,"error":error}),
                        None => json!({"type":"response","id":id,"seq":0,"payload":payload}),
                    };
                    let answer = serde_json::to_vec(&envelope).unwrap();
                    let mut out = writer.lock().await;
                    if answer.len() < 126 {
                        out.write_all(&[0x81, answer.len() as u8]).await.unwrap();
                    } else {
                        out.write_all(&[0x81, 126]).await.unwrap();
                        out.write_u16(u16::try_from(answer.len()).unwrap()).await.unwrap();
                    }
                    out.write_all(&answer).await.unwrap();
                });
            }
            return;
        }
        // Hold stream open until test drops client or aborts task.
        let mut drain = [0u8; 256];
        while let Ok(n) = server_io.read(&mut drain).await {
            if n == 0 {
                break;
            }
        }
    });
    let identity = olo_rex_client::ClientIdentity::olo_rex(Some("test".into()));
    let (ctrl, _ev) = ControlClient::connect_with_range(client_io, "mock", identity, None, offered).await?;
    Ok((ctrl, srv))
}

/// Rex's tests leave the account's folders alone: the two that let a
/// host go (`detach_host`, which writes the palette's index) run again
/// in a child of this test, with every folder the account's files are
/// in at an empty one of its own, and nothing is in them after. Until
/// 2026-12-09 they wrote this computer's own
/// `~/.local/state/olo/rex/palette-index.json` (found-8).
#[test]
fn letting_a_host_go_in_a_test_leaves_the_accounts_folders_alone() {
    fn files(dir: &std::path::Path, found: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => files(&e.path(), found),
                _ => found.push(e.path().display().to_string()),
            }
        }
    }
    let scratch = crate::test_dir::new("stays-");
    let root = scratch.path().to_owned();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child.args([
        "--exact",
        "hub::tests::give_the_agent_revokes_on_remove_replace_and_hands_off_shared_target",
        "manage::tests::a_pane_is_told_how_the_hosts_stand_and_what_it_asks_is_done",
        "--test-threads=1",
    ]);
    for (var, name) in [("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_CACHE_HOME", "cache"), ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state"), ("XDG_RUNTIME_DIR", "run")] {
        let dir = root.join(name);
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&dir).unwrap();
        child.env(var, dir);
    }
    let out = child.env_remove("OLO_REX_DEMO").env_remove("WAYLAND_DISPLAY").env_remove("DISPLAY").output().unwrap();
    let mut left = Vec::new();
    files(&root, &mut left);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("test result: ok. 2 passed"), "the two didn't both run and pass in the child: {said}");
    assert!(left.is_empty(), "the tests wrote where the account's files are: {left:?}");
}

/// Hub-level SSH agent lifecycle:
/// 1. `give_the_agent_for` installs relay and supervisor; stale owner cannot cancel.
/// 2. Two saved hosts sharing one `SshTarget`: removing the second keeps the
///    relay alive and hands supervision back to the first; removing the last
///    revokes `pool.has_agent(&target)` and clears `agent_socks`.
/// 3. `add_host_as` replacing a connected host cancels its watcher and revokes
///    its relay.
/// 4. `wake_agent_watchers` is generation-scoped so an old event never wakes a
///    subsequent backoff.
#[test]
fn give_the_agent_revokes_on_remove_replace_and_hands_off_shared_target() {
    let scratch = crate::test_dir::with_limit("rex-handoff-", 88);
    let hub = RexHub::test_offline(|_| {});
    let pool = Arc::new(SshSessionPool::default());
    // Unreachable local port with an explicit non-existent agent socket so
    // spawned tasks never query live Passwords or touch ~/.config/olo/rex.json.
    let mut target = olo_rex_client::SshTarget::parse("ssh://tester@127.0.0.1:1").unwrap();
    target.agent_socket = Some(scratch.path().join("no-agent.sock"));
    // (No SSH config of the account's is read: none of its ProxyCommands started.)
    target.config_file = Some(PathBuf::from("/dev/null"));
    let ep = RexEndpoint::Ssh { target: target.clone(), pool: pool.clone(), askpass: None };

    hub.rt.block_on(async {
        let (ctrl_a, srv_a) = mock_control_client().await;
        let (ctrl_b, srv_b) = mock_control_client().await;
        let (ctrl_idle, srv_idle) = mock_control_client().await;

        // Install host A and host B sharing the exact same `SshTarget`, both allowed,
        // plus an ungranted alias `host-idle` on the same target.
        let (inst_a, inst_b) = {
            let mut st = hub.state.lock().unwrap();
            let mut ha = HostRuntime::test_connected("host-a", HashMap::new());
            ha.endpoint = Some(ep.clone());
            ha.control = Some(ctrl_a.clone());
            let inst_a = ha.host_instance_id;
            let mut hb = HostRuntime::test_connected("host-b", HashMap::new());
            hb.endpoint = Some(ep.clone());
            hb.control = Some(ctrl_b.clone());
            let inst_b = hb.host_instance_id;
            let mut hi = HostRuntime::test_connected("host-idle", HashMap::new());
            hi.endpoint = Some(ep.clone());
            hi.control = Some(ctrl_idle.clone());
            st.hosts.insert("host-a".into(), ha);
            st.hosts.insert("host-b".into(), hb);
            st.hosts.insert("host-idle".into(), hi);
            st.settings.host_policies.insert("host-a".into(), crate::settings::HostBridgePolicy { allow_ssh_agent: true, ..Default::default() });
            st.settings.host_policies.insert("host-b".into(), crate::settings::HostBridgePolicy { allow_ssh_agent: true, ..Default::default() });
            (inst_a, inst_b)
        };

        hub.inner.give_the_agent_for("host-a", Some(&ep), Some((inst_a, &ctrl_a)));
        assert!(pool.has_agent(&target), "host-a grant must install SSH relay");
        let gen_a = hub.inner.agent_watchers.lock().unwrap().get("host-a").unwrap().gen_id;

        // Removing an ungranted/inactive alias sharing `target` must NOT disturb
        // host-a's active watcher generation or relay.
        hub.remove_host_as("host-idle", false, false);
        assert!(pool.has_agent(&target));
        assert_eq!(hub.inner.agent_watchers.lock().unwrap().get("host-a").unwrap().gen_id, gen_a);

        // Key-only cancel with a mismatched host_instance_id OR while host-a has a
        // live control on `inst_a` must NOT clobber host-a.
        hub.inner.agent_socks.lock().unwrap().insert("host-a".into(), (inst_a, "/home/tester/.local/state/olo-rex/agent.sock".into()));
        hub.inner.cancel_agent_watcher("host-a", Some(inst_a + 999), Some(&ep));
        hub.inner.cancel_agent_watcher("host-a", Some(inst_a), Some(&ep));
        assert!(pool.has_agent(&target), "stale cancel must not revoke live host-a relay");
        assert!(hub.inner.agent_socks.lock().unwrap().contains_key("host-a"));

        // Grant host-b on the same target, then detach host-b: detach must NOT return
        // `target` to close (host-a is still connected!) and must hand supervision back.
        hub.inner.give_the_agent_for("host-b", Some(&ep), Some((inst_b, &ctrl_b)));
        assert!(pool.has_agent(&target));
        assert!(hub.detach_host("host-b").is_none(), "detaching shared-target alias must not close sibling's SSH pool");
        assert!(pool.has_agent(&target), "detaching second shared-target host must hand off, not revoke");
        assert!(hub.inner.agent_watchers.lock().unwrap().contains_key("host-a"));
        hub.remove_host_as("host-b", false, false);

        // Removing the last host on `target` MUST revoke the pool relay and clear `agent_socks`.
        hub.remove_host_as("host-a", false, false);
        assert!(!pool.has_agent(&target), "removing last host must revoke SSH relay");
        assert!(!hub.inner.agent_socks.lock().unwrap().contains_key("host-a"));
        assert!(!hub.inner.agent_watchers.lock().unwrap().contains_key("host-a"));

        // Replacing a connected host via `add_host_as(..., connect=false)` must cancel
        // its old watcher, clear its cached path, and revoke its relay.
        let (ctrl_c, srv_c) = mock_control_client().await;
        let inst_c = {
            let mut st = hub.state.lock().unwrap();
            let mut hc = HostRuntime::test_connected("host-c", HashMap::new());
            hc.endpoint = Some(ep.clone());
            hc.control = Some(ctrl_c.clone());
            let inst_c = hc.host_instance_id;
            st.hosts.insert("host-c".into(), hc);
            st.settings.host_policies.insert("host-c".into(), crate::settings::HostBridgePolicy { allow_ssh_agent: true, ..Default::default() });
            inst_c
        };
        hub.inner.give_the_agent_for("host-c", Some(&ep), Some((inst_c, &ctrl_c)));
        hub.inner.agent_socks.lock().unwrap().insert("host-c".into(), (inst_c, "/home/tester/.local/state/olo-rex/agent.sock".into()));
        assert!(pool.has_agent(&target));
        hub.add_host_as("host-c".into(), "Host C".into(), "ssh://tester@127.0.0.1:1".into(), false, false, false);
        assert!(!pool.has_agent(&target), "replacing host with connect=false must revoke old relay");
        assert!(!hub.inner.agent_socks.lock().unwrap().contains_key("host-c"));
        assert!(!hub.inner.agent_watchers.lock().unwrap().contains_key("host-c"));

        // Only a new network change can interrupt the next backoff.
        let mut net_rx = hub.inner.agent_net_gen.subscribe();
        hub.inner.wake_agent_watchers();
        net_rx.borrow_and_update();
        assert!(!net_rx.has_changed().unwrap(), "stale network event must not bypass later backoff");
        hub.inner.wake_agent_watchers();
        assert!(net_rx.has_changed().unwrap(), "new network event must wake sleeping supervisor");

        srv_a.abort();
        srv_b.abort();
        srv_idle.abort();
        srv_c.abort();
    });
}

#[test]
fn a_replacement_cannot_inherit_an_agent_settings_plan_or_its_clicks() {
    use crate::{asks, carry};
    use olo_rex_panels::carry::CarryAsk;

    let _turn = crate::account::tests::turn();
    let hub = RexHub::test_offline(|_| {});
    let add = |address: &str| hub.add_host_as("lab".into(), "Build".into(), address.into(), false, false, false);
    add("ssh://old.invalid");
    assert!(asks::show_carry(&hub, Some("lab")).is_ok());
    let old = carry::current().unwrap().host_instance_id;
    // A synthetic inspection lets us test a completed plan without a
    // transport, settings writes or a live account.
    assert!(carry::edit("lab", old, |slot| {
        *slot = carry::demo_shown("lab", "Build");
        slot.host_instance_id = old;
    }));
    assert!(asks::show_carry(&hub, Some("lab")).is_ok());
    assert!(carry::current().unwrap().plan.is_some());
    add("ssh://new.invalid");
    assert!(asks::carry_page().is_null());
    assert!(asks::show_carry(&hub, Some("lab")).is_ok());
    let shown = carry::current().unwrap();
    assert!(shown.plan.is_none());
    let new = shown.host_instance_id;
    assert_ne!(new, old);
    for action in [CarryAsk::Tab(1), CarryAsk::Check, CarryAsk::Apply, CarryAsk::Forget { items: None }] {
        assert!(asks::carry_ask(&hub, "lab", old, action).is_err());
    }
    assert_eq!(asks::carry_page()["tab"], 0);
    assert!(asks::carry_ask(&hub, "lab", new, CarryAsk::Tab(1)).is_ok());
    assert_eq!(asks::carry_page()["tab"], 1);
    hub.remove_host_as("lab", false, false);
    assert!(asks::carry_page().is_null());
}

#[test]
fn account_copy_retires_an_unattended_plan_and_keeps_other_hosts_independent() {
    use crate::{account, asks, carry};
    let _turn = account::tests::turn();
    let hub = RexHub::test_offline(|_| {});
    for key in ["lab", "build"] {
        hub.add_host_as(key.into(), key.into(), format!("ssh://{key}.invalid"), false, false, false);
    }
    assert!(asks::show_account(&hub, Some("lab")));
    let instance = account::current().unwrap().host_instance_id;
    // Copy waits behind another task. Agent Settings cannot slip in
    // before it starts, and stopping the queue releases the comparison.
    let step = account::tests::hold_step(&hub);
    assert!(account::run_on(&hub, &[account::Item::Carry], "lab", instance));
    assert_eq!(account::current().unwrap().queue, [account::Item::Carry]);
    let queued = asks::show_carry(&hub, Some("lab")).unwrap_err();
    assert!(queued.0.contains(olo_kit::words::tr("Queued")));
    assert!(account::stop_for(&hub, "lab", instance));
    hub.rt.block_on(async {
        let ended = tokio::time::timeout(Duration::from_secs(3), step).await.expect("the earlier step did not stop");
        assert!(ended.unwrap_err().is_cancelled());
    });
    let revision = hub.state.lock().unwrap().hosts.get_mut("lab").unwrap().begin_carry_read();
    asks::show_carry(&hub, Some("lab")).unwrap();
    // The new comparison failed. An older account read can still report
    // the account, but it cannot restore the old settings summary.
    {
        let mut st = hub.state.lock().unwrap();
        let report = olo_rex_client::ready::Account { codex: Some("new".into()), ..Default::default() };
        st.update_account("lab", instance, report, (revision, Some(Default::default())), None, None);
        let latest = st.host_stands("lab").unwrap();
        assert_eq!(latest.account.unwrap().codex.as_deref(), Some("new"));
        assert!(latest.carried.is_none());
    }

    // No client is watching this comparison. The private runtime never
    // polls the worker, so Copy remains pending without contacting a host.
    assert!(carry::edit("lab", instance, |slot| {
        *slot = carry::demo_shown("lab", "Lab");
        slot.host_instance_id = instance;
    }));
    let endpoint = RexEndpoint::parse("ssh://you@lab.invalid", Arc::new(SshSessionPool::default()), None).unwrap();
    hub.state.lock().unwrap().hosts.get_mut("lab").unwrap().endpoint = Some(endpoint);
    assert!(account::run_on(&hub, &[account::Item::Carry], "lab", instance));
    assert!(account::current().unwrap().doing(account::Item::Carry).is_some());
    assert!(carry::current().is_none());
    let copying = asks::show_carry(&hub, Some("lab")).unwrap_err();
    assert!(copying.0.contains(olo_kit::words::tr("Copying…")));
    assert!(carry::forget(&hub, "lab", None).is_err());
    asks::show_carry(&hub, Some("build")).unwrap();
    assert_eq!(carry::current().unwrap().key, "build");
    hub.add_host_as("lab".into(), "Replacement".into(), "ssh://other.invalid".into(), false, false, false);
    assert!(account::current().is_none());
    asks::show_carry(&hub, Some("lab")).unwrap();
    assert_ne!(carry::current().unwrap().host_instance_id, instance);
    carry::close();
}

#[test]
fn replacing_an_account_cancels_its_queue_and_discards_late_reports() {
    use crate::{account, asks};
    let _turn = account::tests::turn();
    let (sent, feedback) = std::sync::mpsc::channel();
    let hub = RexHub::test_offline(move |notice| {
        if let HubNotice::Said(message) = notice {
            sent.send(message).unwrap();
        }
    });
    // No transport is created. The first step stays pending while the
    // user edits the address of this saved host.
    let add = |address: &str| hub.add_host_as("lab".into(), "Build".into(), address.into(), false, false, false);
    add("ssh://old.invalid");
    assert!(asks::show_account(&hub, Some("lab")));
    let old = account::current().unwrap().host_instance_id;
    let step = account::tests::hold_step(&hub);
    assert!(account::run_on(&hub, &[account::Item::Repos], "lab", old));
    assert_eq!(account::current().unwrap().queue, [account::Item::Repos]);
    let old_status = || {
        hub.set_pool("lab", old, Err("Old host is unavailable".into()));
        hub.set_backup("lab", old, Err("Old host is unavailable".into()));
    };
    old_status();
    add("ssh://new.invalid");
    let stands = || hub.state.lock().unwrap().host_stands("lab").unwrap();
    let fresh = stands();
    assert!(fresh.pool.is_none() && fresh.backup.is_none());
    hub.rt.block_on(async {
        let joined = tokio::time::timeout(std::time::Duration::from_secs(3), step).await.expect("old step was left running");
        assert!(joined.unwrap_err().is_cancelled());
    });
    assert_eq!(feedback.try_iter().count(), 1, "the interruption should be reported once");
    assert!(asks::account_page(&hub).is_null());
    assert!(asks::show_account(&hub, Some("lab")));
    let new = account::current().unwrap().host_instance_id;
    assert_ne!(old, new);
    assert!(!account::current().unwrap().busy());
    // Release the replacement's refresh first. The old answer arrives
    // afterward and must not replace the new account's details.
    let report = |id, name: &str| {
        let account = olo_rex_client::ready::Account { codex: Some(name.into()), ..Default::default() };
        hub.state.lock().unwrap().update_account("lab", id, account, (0, None), None, None);
    };
    report(new, "new");
    hub.set_pool("lab", new, Ok(Default::default()));
    hub.set_backup("lab", new, Ok(Default::default()));
    report(old, "old");
    old_status();
    let latest = stands();
    assert_eq!(latest.pool, Some(Ok(Default::default())));
    assert_eq!(latest.backup, Some(Ok(Default::default())));
    assert_eq!(asks::account_page(&hub)["stands"]["account"]["codex"], "new");
    assert!(!account::run_on(&hub, &[account::Item::Repos], "lab", old));
    assert_eq!(account::current().unwrap().ran, 0);
    hub.remove_host_as("lab", false, false);
    assert!(asks::account_page(&hub).is_null());
}

/// A connected host reached over SSH, as Tracker reaches it: the
/// tests' own hosts (`HostRuntime::test_connected`) have no endpoint.
fn host_over_ssh(key: &str, label: &str, instance: u64, conn: u64) -> HostRuntime {
    let mut host = HostRuntime::test_connected(key, HashMap::new());
    host.label = label.into();
    (host.is_local, host.host_instance_id, host.screens_conn_id) = (false, instance, conn);
    host.endpoint = Some(RexEndpoint::parse(&format!("ssh://you@{key}"), Arc::new(SshSessionPool::default()), None).unwrap());
    // (This build's helper there, which serves its files.)
    (host.helper, host.helper_current) = (HostHelper::Used, Some(true));
    host
}

fn child_of(host_key: &str, block_id: &str, cwd: &str) -> crate::subagents::NativeSubagent {
    crate::subagents::NativeSubagent {
        id: "sa-000001".into(),
        name: None,
        host_key: host_key.into(),
        session_id: "s1".into(),
        window_id: "w-child".into(),
        block_id: block_id.into(),
        parent_window_id: "w-lead".into(),
        parent_block_id: Some("b-lead".into()),
        cli: crate::subagents::AgentCli::Claude,
        model: String::new(),
        effort: String::new(),
        title: "child".into(),
        role: None,
        cwd: Some(cwd.into()),
        resume_id: None,
        cli_session_id: None,
        transcript_path: None,
        desktop_policy: crate::subagents::DesktopPolicy::None,
        stream_mode: false,
        started_at: 0,
        exited_at: Some(1),
        exit_code: Some(0),
        last_pid: None,
        created_rev: 0,
        seen_live: true,
        exited_by_sync: false,
        session_confidence: None,
        add_dirs: Vec::new(),
        command: Vec::new(),
        minds: None,
        minded_by: None,
        shared_minder: false,
        tab: false,
    }
}

#[test]
fn open_in_tracker_asks_for_the_panes_current_folder_and_rechecks_the_host() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests().await;
        let key = BlockKey { host_key: "work".into(), session_id: "s1".into(), block_id: "b1".into() };
        let mut host = host_over_ssh("work", "work", 10, 4);
        host.control = Some(ctrl);
        let mut pane = BlockRuntime::new(80, 24, &TerminalTheme::default());
        pane.pwd = "/cached".into();
        {
            let mut state = hub.state.lock().unwrap();
            state.hosts.insert(key.host_key.clone(), host);
            state.blocks.insert(key.clone(), Arc::new(Mutex::new(pane)));
            state.subagents.register(child_of("work", "b1", "/launch"));
        }
        let pin = HostPin::MustMatch(hub.tracker_pin("work"));
        let state = hub.state.clone();
        let server = tokio::spawn(async move {
            let active = json!({"foreground":{"pid":12,"name":"vim","cwd":"/live"}, "child":{"pid":11,"name":"sh","cwd":"/shell"}});
            let gone = json!({"foreground":{"pid":12,"name":"vim","cwd":"/cached (deleted)"}, "child":{"pid":11,"name":"sh","cwd":"/launch (deleted)"}});
            for (reply, reconnect) in [(active.clone(), false), (json!({}), false), (gone, false), (active, true)] {
                let (ask, answer) = wire.recv().await.unwrap();
                assert_eq!(ask["method"], "com.superlogical.terminal.process");
                assert_eq!(ask["payload"]["session_id"], "s1");
                assert_eq!(ask["payload"]["block_id"], "b1");
                if reconnect {
                    state.lock().unwrap().hosts.get_mut("work").unwrap().screens_conn_id += 1;
                }
                answer.send(reply).unwrap();
            }
        });
        for path in [Some("live"), Some("cached"), Some("~"), None] {
            let opened = hub.tracker_place(&key, pin).await;
            assert_eq!(opened, path.map(|p| TrackerPlace::There(format!("rex://work/{p}"))));
        }
        tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
    });
}

#[test]
fn open_in_tracker_distinguishes_a_stalled_host_from_a_stalled_local_folder_check() {
    let home = crate::test_dir::new("rex-tracker-");
    if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
        let literal = home.path().join("Project (deleted)");
        std::fs::create_dir(&literal).unwrap();
        cmd.env_clear().env("HOME", home.path()).current_dir(literal);
    })
    .is_some()
    {
        return;
    }
    let literal = std::env::current_dir().unwrap();
    let hub = RexHub::test_offline(|_| {});
    let rt = tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).enable_all().build().unwrap();
    rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests().await;
        let key = BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() };
        let silent = BlockKey { block_id: "silent".into(), ..key.clone() };
        let mut host = HostRuntime::test_connected("local", HashMap::new());
        host.is_local = true;
        host.host_instance_id = 12;
        host.control = Some(ctrl);
        {
            let mut st = hub.state.lock().unwrap();
            st.hosts.insert(key.host_key.clone(), host);
            for target in [&key, &silent] {
                let mut pane = BlockRuntime::new(80, 24, &TerminalTheme::default());
                pane.pwd = "/cached".into();
                st.blocks.insert(target.clone(), Arc::new(Mutex::new(pane)));
            }
        }
        let pin = HostPin::MustMatch(hub.tracker_pin("local"));
        let foreground = json!({"pid":std::process::id(),"name":"program","cwd":literal});
        let server = tokio::spawn(async move {
            for i in 0..3 {
                let (call, answer) = wire.recv().await.unwrap();
                assert_eq!(call["method"], "com.superlogical.terminal.process");
                if call["payload"]["block_id"] == "silent" {
                    continue;
                }
                let mut reply = json!({"foreground":foreground});
                if i > 0 {
                    reply["child"] = json!({"pid":1,"name":"sh","cwd":"/shell"});
                }
                answer.send(reply).unwrap();
            }
        });
        assert_eq!(hub.tracker_place(&key, pin).await, Some(TrackerPlace::Here(literal)));

        // Hold the sole worker until Tracker decides. The live shell is
        // still known even when the foreground inode can't be checked.
        let (release, hold) = std::sync::mpsc::channel();
        let occupied = tokio::task::spawn_blocking(move || hold.recv_timeout(Duration::from_secs(6)));
        let both = async { tokio::join!(hub.tracker_place(&key, pin), hub.tracker_place(&silent, pin)) };
        let (opened, fallback) = tokio::time::timeout(Duration::from_secs(4), both).await.unwrap();
        release.send(()).unwrap();
        occupied.await.unwrap().unwrap();
        assert_eq!(opened, Some(TrackerPlace::Here("/shell".into())));
        assert_eq!(fallback, Some(TrackerPlace::Here("/cached".into())));
        tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
    });
}

/// The hub's answer for a pane: its live folder, else its child's
/// registry folder, else home; and none for a host replaced or
/// reconnected since the menu was made, a menu that had no pin (it
/// failed closed: Neon R1 #6), or a host Tracker can't reach (not
/// over SSH; Olo's helper off there: Astra R1 #16).
#[test]
fn open_in_tracker_is_for_the_host_the_menu_was_made_for() {
    let hub = RexHub::test_offline(|_| {});
    let key = |host: &str, block: &str| BlockKey { host_key: host.into(), session_id: "s1".into(), block_id: block.into() };
    {
        let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut local = HostRuntime::test_connected("local", HashMap::new());
        (local.is_local, local.host_instance_id, local.screens_conn_id) = (true, 11, 0);
        st.hosts.insert("local".into(), local);
        st.hosts.insert("dev-box".into(), host_over_ssh("dev-box", "dev-box", 22, 7));
        let mut web = HostRuntime::test_connected("web-box", HashMap::new());
        (web.is_local, web.host_instance_id, web.screens_conn_id) = (false, 33, 0);
        web.endpoint = Some(RexEndpoint::parse("https://web-box", Arc::new(SshSessionPool::default()), None).unwrap());
        st.hosts.insert("web-box".into(), web);
        let theme = TerminalTheme::default();
        let mut lead = BlockRuntime::new(80, 24, &theme);
        lead.pwd = "/srv/lead".into();
        st.blocks.insert(key("dev-box", "b-lead"), Arc::new(Mutex::new(lead)));
        st.blocks.insert(key("dev-box", "b-child"), Arc::new(Mutex::new(BlockRuntime::new(80, 24, &theme))));
        st.subagents.register(child_of("dev-box", "b-child", "/srv/worktrees/child"));
    }
    let place = |bk: &BlockKey, pin| hub.rt.block_on(hub.tracker_place(bk, pin));
    let pin = hub.tracker_pin("dev-box");
    assert_eq!(pin, Some((22, 7)));
    let made_for = HostPin::MustMatch(pin);
    assert_eq!(place(&key("dev-box", "b-lead"), made_for), Some(TrackerPlace::There("rex://dev-box/srv/lead".into())), "the lead's live folder");
    assert_eq!(place(&key("dev-box", "b-child"), made_for), Some(TrackerPlace::There("rex://dev-box/srv/worktrees/child".into())), "an exited child's worktree");
    assert_eq!(place(&key("dev-box", "b-none"), made_for), Some(TrackerPlace::There("rex://dev-box/~".into())), "home");
    assert!(matches!(place(&key("local", "b-none"), HostPin::MustMatch(hub.tracker_pin("local"))), Some(TrackerPlace::Here(_))));
    // A menu that had no pin opens nothing: never as if unpinned.
    assert_eq!(place(&key("dev-box", "b-lead"), HostPin::MustMatch(None)), None);
    // A host reached otherwise than over SSH: Tracker can't, so no pin and nothing.
    assert_eq!(hub.tracker_pin("web-box"), None);
    assert_eq!(place(&key("web-box", "b-none"), HostPin::Any), None);
    // Olo's helper turned off for the host: the same.
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).settings.helper_hosts.insert("dev-box".into(), "off".into());
    assert_eq!(hub.tracker_pin("dev-box"), None);
    assert_eq!(place(&key("dev-box", "b-lead"), made_for), None);
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).settings.helper_hosts.remove("dev-box");
    // The host connected again (another connection) or replaced since the menu: nothing.
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut("dev-box").unwrap().screens_conn_id = 8;
    assert_eq!(place(&key("dev-box", "b-lead"), made_for), None);
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get_mut("dev-box").unwrap().screens_conn_id = 0;
    assert_eq!(hub.tracker_pin("dev-box"), None, "disconnected: the menu's item is off");
}

/// A host is named in Tracker's URI, and in the files service's
/// answers (by which Tracker names the folder, and asks, from then
/// on), by its label where that names it alone; else by its key,
/// tagged so (`id:KEY`): two hosts of one label went to whichever the
/// files service found first (Astra R1 #3), and one labelled "Local"
/// to this computer's folders. The answers named it by its label
/// all the same (Astra R2 #1, Neon R2 #2). An untagged name is looked
/// up as it always was, its label first: a bookmark made before goes
/// where it went (Astra R2 #2: a key looked up first sent one of a
/// host whose label is another's key to that other).
#[test]
fn tracker_names_each_host_unambiguously() {
    let mut hosts = HashMap::new();
    for (key, label) in [("h-1", "Build"), ("h-2", "Build"), ("h-3", "Local"), ("h-4", "Alpha"), ("h-5", "h-4"), ("h-6", "build")] {
        hosts.insert(key.to_owned(), host_over_ssh(key, label, 1, 1));
    }
    let named = |key: &str| tracker_authority(&hosts, &hosts[key]);
    assert_eq!(named("h-1"), "id:h-1", "a label another host has too");
    assert_eq!(named("h-2"), "id:h-2");
    assert_eq!(named("h-3"), "id:h-3", "this computer's reserved name");
    assert_eq!(named("h-4"), "Alpha", "a label of its own");
    assert_eq!(named("h-5"), "h-4", "its label, though another's key: a label is looked up first");
    assert_eq!(named("h-6"), "build", "another's label in another case: its own exactly");
    let names: Vec<(String, String)> = ["h-1", "h-2", "h-3", "h-4", "h-5", "h-6"].iter().map(|k| ((*k).to_owned(), named(k))).collect();
    assert!(!olo_kit_base::tracker::RexPath::parse(&format!("rex://{}/srv", named("h-3"))).unwrap().is_local(), "not this computer's");
    let hub = RexHub::test_offline(|_| {});
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts = hosts;
    // (Each opened, answered, and asked next by the answer's name: the
    // same host, each time.)
    for (key, name) in &names {
        assert_eq!(crate::files_sock::answers_name_for_test(&hub.state, name).as_deref(), Ok(name.as_str()), "the answers name {key} as it was named");
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(crate::files_sock::find_host_key_for_test(&st, name).as_deref(), Some(key.as_str()), "{name} is {key}");
    }
    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(crate::files_sock::find_host_key_for_test(&st, "h-4").as_deref(), Some("h-5"), "a bookmark of h-5 made before: still h-5");
    assert_eq!(crate::files_sock::find_host_key_for_test(&st, "id:h-4").as_deref(), Some("h-4"));
    assert_eq!(crate::files_sock::find_host_key_for_test(&st, "Alpha").as_deref(), Some("h-4"));
    assert_eq!(crate::files_sock::find_host_key_for_test(&st, "h-1").as_deref(), Some("h-1"), "a key no label has, untagged: as before");
    assert_eq!(crate::files_sock::find_host_key_for_test(&st, "id:nobody"), None, "a key no host has");
}

/// Open in Tracker is offered where the host's files can be served:
/// this build's helper there, or one this build carries that keeps
/// files, to put there (Astra R2 #18: offered where the files service
/// then refused every request).
#[test]
fn tracker_is_offered_where_files_can_be_served() {
    use crate::files_sock::files_served_for_test as served;
    assert!(served(&HostHelper::Used, Some(true), false), "this build's helper there");
    assert!(served(&HostHelper::None, None, true), "one to put there");
    assert!(!served(&HostHelper::None, None, false), "neither");
    assert!(!served(&HostHelper::Ready, Some(false), false), "another build's, and none to put there");
    let hub = RexHub::test_offline(|_| {});
    let mut host = host_over_ssh("h-1", "Build", 1, 1);
    host.helper_current = Some(false);
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.insert("h-1".into(), host);
    let provides = crate::link::carried() && crate::link::syncs();
    assert_eq!(hub.tracker_pin("h-1").is_some(), provides, "this build's own word decides, where the helper there isn't current");
}

/// A tab of two panes side by side whose sizes another client holds,
/// on a test host whose requests land on `in_tx`'s other end.
fn a_tab_held_by_another(zoomed: Option<&str>) -> (Arc<RexHub>, tokio::sync::mpsc::UnboundedReceiver<HostInputOp>) {
    a_tab_with_a_float_held_by_another(zoomed, None)
}

/// [`a_tab_held_by_another`], with a third pane floating over the
/// two (`float`: its layer's state, "normal" or "minimized"), its
/// size another client's too.
fn a_tab_with_a_float_held_by_another(zoomed: Option<&str>, float: Option<&str>) -> (Arc<RexHub>, tokio::sync::mpsc::UnboundedReceiver<HostInputOp>) {
    let hub = RexHub::test_offline(|_| {});
    let pane = |id: &str| BlockInfo {
        block_id: id.into(),
        label: "shell".into(),
        creator_name: "com.superlogical.terminal".into(),
        flavor: "com.superlogical.terminal.shell".into(),
        host_id: String::new(),
        owner: Some("other".into()),
        ..Default::default()
    };
    let leaf = |id: &str| olo_rex_client::LayoutNode { rect: [0.0; 4], block_id: Some(id.into()), split: None };
    let layout = olo_rex_client::LayoutNode {
        rect: [0.0, 0.0, 1.0, 1.0],
        block_id: None,
        split: Some(olo_rex_client::SplitNode {
            split_id: "sp1".into(),
            direction: olo_rex_client::SplitDirection::Horizontal,
            ratio: 0.5,
            before: Box::new(leaf("b-1")),
            after: Box::new(leaf("b-2")),
        }),
    };
    let mut layers =
        vec![olo_rex_client::LayerView { layer_id: "l1".into(), kind: "tiled".into(), bounds: [0.0, 0.0, 1.0, 1.0], state: None, layout: Some(layout), blocks: vec![pane("b-1"), pane("b-2")] }];
    if let Some(state) = float {
        layers.push(olo_rex_client::LayerView { layer_id: "l2".into(), kind: "floating".into(), bounds: [0.1, 0.1, 0.5, 0.5], state: Some(state.into()), layout: None, blocks: vec![pane("b-3")] });
    }
    let window =
        olo_rex_client::WindowView { window_id: "w1".into(), label: "w1".into(), focused_block_id: Some("b-1".into()), zoomed_block_id: zoomed.map(str::to_owned), layers, ..Default::default() };
    let sess = SessionView { session_id: "s1".into(), label: "work".into(), revision: 1, active_window_id: Some("w1".into()), windows: vec![window] };
    let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel::<HostInputOp>();
    {
        let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut host = HostRuntime::test_connected("dev-box", HashMap::from([("s1".into(), sess)]));
        host.input_tx = Some(in_tx);
        st.hosts.insert("dev-box".into(), host);
        for id in ["b-1", "b-2", "b-3"] {
            let mut b = BlockRuntime::new(80, 24, &TerminalTheme::default());
            b.other_size_owner = true;
            st.blocks.insert(BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: id.into() }, Arc::new(Mutex::new(b)));
        }
    }
    (hub, in_rx)
}

#[test]
fn a_delayed_view_cannot_move_the_divider_back_after_release() {
    let (hub, _claims) = a_tab_held_by_another(None);
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests_at(Some(75)).await;
        let view = {
            let mut state = hub.state.lock().unwrap();
            let host = state.hosts.get_mut("dev-box").unwrap();
            host.control = Some(ctrl);
            host.endpoint = Some(RexEndpoint::Unix(PathBuf::new()));
            json!(host.sessions["s1"])
        };
        let drag = |ratio| hub.set_split_ratio("dev-box", "s1", "sp1", ratio);
        let exercise = async {
            drag(0.41);
            let (read, held) = wire.recv().await.unwrap();
            assert_eq!(read["method"], "session.view");
            drag(0.52);
            drag(0.62);
            held.send(view.clone()).unwrap();
            let (resize, held) = wire.recv().await.unwrap();
            assert_eq!(resize["method"], "session.resize_pane");
            assert_eq!(resize["payload"]["ratio"], 0.41);
            drag(0.66);
            drag(0.72);
            held.send(json!({})).unwrap();
            let (read, reply) = wire.recv().await.unwrap();
            assert_eq!(read["method"], "session.view");
            reply.send(view).unwrap();
            let (resize, reply) = wire.recv().await.unwrap();
            assert_eq!(resize["method"], "session.resize_pane");
            assert_eq!(resize["payload"]["before_block_id"], "b-1");
            assert_eq!(resize["payload"]["after_block_id"], "b-2");
            assert_eq!(resize["payload"]["ratio"], 0.72);
            reply.send(json!({})).unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), exercise).await.unwrap();
    });
}

#[test]
fn a_command_that_exits_before_first_paint_survives_leaving_and_returning_to_its_tab() {
    let (hub, _claims) = a_tab_held_by_another(None);
    let key = |id: &str| BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: id.into() };
    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
        let endpoint = RexEndpoint::Unix(PathBuf::new());
        let before = {
            let mut state = hub.state.lock().unwrap();
            let host = state.hosts.get_mut("dev-box").unwrap();
            host.control = Some(ctrl.clone());
            host.window_tx = Some(tx);
            host.sessions["s1"].clone()
        };
        let answer = hub.automation_create("dev-box", &ctrl, Some(&before), None, None, Some("echo result".into()));
        let HostWindowOp::Create(job) = ops.try_recv().unwrap() else { panic!() };
        let server = async {
            let (create, reply) = wire.recv().await.unwrap();
            assert_eq!(create["method"], "session.new_window");
            assert_eq!(create["payload"]["layout"]["block"]["options"]["exit"]["on_completion"], false);
            reply.send(json!({"window_id":"result","block_ids":["b-3"]})).unwrap();
            let (read, reply) = wire.recv().await.unwrap();
            assert_eq!(read["method"], "session.view");
            let mut live = before.clone();
            live.revision += 1;
            live.active_window_id = Some("result".into());
            live.windows.push(
                serde_json::from_value(json!({"window_id":"result","focused_block_id":"b-3",
                "layers":[{"kind":"tiled","layer_id":"result","blocks":[{"block_id":"b-3"}]}]}))
                .unwrap(),
            );
            // A newer view and the exit both beat the RPC reply. The
            // user went back to the shell before the first paint.
            let mut latest = live.clone();
            latest.revision += 1;
            latest.active_window_id = before.active_window_id.clone();
            {
                let mut state = hub.state.lock().unwrap();
                state.hosts.get_mut("dev-box").unwrap().sessions.insert("s1".into(), latest);
                {
                    let mut terminal = state.blocks[&key("b-3")].lock().unwrap();
                    terminal.other_size_owner = false;
                    terminal.ended = true;
                }
            }
            hub.inner.close_tab_if_ended(&key("b-3"));
            reply.send(json!(live)).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(job.run(&hub.inner, "dev-box", &ctrl, &endpoint), server);
        })
        .await
        .unwrap();
        assert_eq!(answer.await.unwrap().active_window_id.as_deref(), Some("result"));
        let HostWindowOp::CloseEnded(cleanup) = ops.try_recv().unwrap() else { panic!() };
        tokio::select! {
            request = wire.recv() => panic!("unexpected cleanup of the command tab: {}", request.unwrap().0["method"]),
            _ = cleanup.run(&hub.inner, "dev-box", &ctrl, &endpoint) => {}
        }
        let win = crate::ui::WinId(1);
        for id in ["b-3", "b-1", "b-3", "b-1"] {
            hub.set_window_front_pane(win, Some(key(id)));
        }
        assert!(ops.try_recv().is_err(), "Leaving the tab should retain its output");
        let (replacement, _peer) = hub.test_requests_at(Some(31)).await;
        hub.state.lock().unwrap().hosts.get_mut("dev-box").unwrap().control = Some(replacement);
        hub.inner.close_tab_if_ended(&key("b-3"));
        assert!(matches!(ops.try_recv(), Ok(HostWindowOp::CloseEnded(_))), "A replacement connection cannot inherit the exception");
    });
}

/// A move creates a temporary tab with an already exited anchor.
/// Hold the window worker at that point. No close may race the move.
#[test]
fn automatic_cleanup_waits_for_the_move_that_created_the_tab() {
    let (hub, _claims) = a_tab_held_by_another(None);
    let key = BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: "b-1".into() };
    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests().await;
        {
            let mut state = hub.state.lock().unwrap();
            {
                let mut terminal = state.blocks[&key].lock().unwrap();
                terminal.other_size_owner = false;
                terminal.ended = true;
            }
            let host = state.hosts.get_mut("dev-box").unwrap();
            host.control = Some(ctrl);
            host.endpoint = Some(RexEndpoint::Unix(PathBuf::new()));
            host.window_tx = Some(tx);
            let layer = &mut host.sessions.get_mut("s1").unwrap().windows[0].layers[0];
            layer.blocks.truncate(1);
            layer.layout = None;
        }
        hub.inner.close_tab_if_ended(&key);
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                operation = ops.recv() => assert!(operation.is_some()),
                request = wire.recv() => panic!("the move is still in progress, but Rex already sent {}", request.unwrap().0["method"]),
            }
        })
        .await
        .expect("a hidden tab with no live panes should be queued for cleanup");
    });
}

#[test]
fn delayed_cleanup_preserves_a_running_pane_that_arrived_after_the_anchor_exited() {
    let (hub, _claims) = a_tab_held_by_another(None);
    let key = BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: "b-1".into() };
    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests_at(Some(31)).await;
        let endpoint = RexEndpoint::Unix(PathBuf::new());
        let moved = {
            let mut state = hub.state.lock().unwrap();
            {
                let mut terminal = state.blocks[&key].lock().unwrap();
                terminal.other_size_owner = false;
                terminal.ended = true;
            }
            let host = state.hosts.get_mut("dev-box").unwrap();
            host.control = Some(ctrl.clone());
            host.endpoint = Some(endpoint.clone());
            host.window_tx = Some(tx);
            let view = host.sessions.get_mut("s1").unwrap();
            let mut moved = view.clone();
            moved.revision += 1;
            let layer = &mut view.windows[0].layers[0];
            layer.blocks.truncate(1);
            layer.layout = None;
            moved
        };
        let pending = || hub.inner.close_tab_if_ended(&key);
        pending();
        let HostWindowOp::CloseEnded(job) = ops.try_recv().unwrap() else { panic!() };
        assert!(!job.matches(&moved));
        let server = async {
            let (request, reply) = wire.recv().await.unwrap();
            assert_eq!(request["method"], "session.view");
            reply.send(json!(moved)).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(job.run(&hub.inner, "dev-box", &ctrl, &endpoint), server);
        })
        .await
        .expect("a changed server view must stop cleanup without another request");

        for revived in [true, false] {
            pending();
            let HostWindowOp::CloseEnded(job) = ops.try_recv().unwrap() else { panic!() };
            if revived {
                let state = hub.state.lock().unwrap();
                state.blocks[&key].lock().unwrap().ended = false;
            } else {
                hub.state.lock().unwrap().visible_panes.insert(crate::ui::WinId(5), key.clone());
            }
            tokio::time::timeout(Duration::from_secs(3), job.run(&hub.inner, "dev-box", &ctrl, &endpoint)).await.unwrap();
            hub.state.lock().unwrap().blocks[&key].lock().unwrap().ended = true;
        }
        assert!(wire.try_recv().is_err(), "no close should have reached the server");

        // An unchanged, exited anchor is still cleaned up. The
        // server sees block.close for the anchor alone.
        let original = {
            let mut state = hub.state.lock().unwrap();
            state.visible_panes.clear();
            state.hosts["dev-box"].sessions["s1"].clone()
        };
        pending();
        let HostWindowOp::CloseEnded(job) = ops.try_recv().unwrap() else { panic!() };
        let server = async {
            for (name, result) in [
                ("session.view", json!(original)),
                ("com.superlogical.terminal.process", json!({"last_exit":{"exit_code":0}})),
                ("com.superlogical.terminal.program_status", json!({"records":[]})),
                ("session.list_clients", json!({"clients":[{"client_id":"fixture"}]})),
                ("block.close", json!({"revision":2})),
                ("session.view", json!({"session_id":"s1","revision":2,"windows":[]})),
            ] {
                let (request, reply) = wire.recv().await.unwrap();
                assert_eq!(request["method"], name);
                assert_eq!(request["payload"]["session_id"], "s1");
                if name == "session.list_clients" {
                    assert_eq!(request["payload"], json!({"session_id":"s1"}));
                } else if name != "session.view" {
                    assert_eq!(request["payload"]["block_id"], "b-1");
                    assert!(request["payload"].get("window_id").is_none());
                }
                reply.send(result).unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(job.run(&hub.inner, "dev-box", &ctrl, &endpoint), server);
        })
        .await
        .unwrap();
    });
}

#[test]
fn hosted_quit_releases_each_reader_but_compositor_loss_does_not() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let state = Arc::new(Mutex::new(HubState::test_empty()));
    let mut pairs = Vec::new();
    for (name, api) in [("local", 31), ("second", 75)] {
        let (ctrl, peer) = runtime.block_on(mock_control(None, Some(api)));
        let mut host = HostRuntime::test_connected(name, HashMap::new());
        host.control = Some(ctrl.clone());
        host.retry = Some(Arc::new(tokio::sync::Notify::new()));
        state.lock().unwrap().hosts.insert(name.to_owned(), host);
        pairs.push((ctrl, peer));
    }

    HubRuntime::release_readers(&runtime, state.clone(), true);
    assert!(pairs.iter().all(|(ctrl, _)| !ctrl.is_closed()));
    assert!(state.lock().unwrap().hosts.values().all(|host| host.control.is_some() && host.retry.is_some()));

    HubRuntime::release_readers(&runtime, state.clone(), false);
    assert!(state.lock().unwrap().hosts.values().all(|host| host.control.is_none() && host.retry.is_none()));
    runtime.block_on(async {
        for (ctrl, peer) in pairs {
            tokio::time::timeout(Duration::from_secs(2), peer).await.unwrap().unwrap();
            assert!(ctrl.is_closed());
        }
    });
}

#[test]
fn cleanup_keeps_another_clients_last_tab_and_an_unread_or_reported_result() {
    let (hub, _claims) = a_tab_held_by_another(None);
    let key = BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: "b-1".into() };
    hub.rt.block_on(async {
        for case in ["shared", "unknown", "missing", "unidentified", "stale", "reported", "unread", "late", "held", "other-owner"] {
            let (ctrl, mut wire) = hub.test_requests_at((case != "unidentified").then_some(75)).await;
            let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
            let (view, terminal) = {
                let mut state = hub.state.lock().unwrap();
                state.retained_commands.remove(&key);
                let terminal = state.blocks[&key].clone();
                {
                    let mut pane = terminal.lock().unwrap();
                    pane.ended = true;
                    pane.other_size_owner = false;
                    pane.set_user_unread(false);
                }
                let host = state.hosts.get_mut("dev-box").unwrap();
                host.control = Some(ctrl.clone());
                host.window_tx = Some(tx);
                let view = host.sessions.get_mut("s1").unwrap();
                let layer = &mut view.windows[0].layers[0];
                layer.blocks.truncate(1);
                layer.layout = None;
                (view.clone(), terminal)
            };
            hub.inner.close_tab_if_ended(&key);
            let HostWindowOp::CloseEnded(job) = ops.try_recv().unwrap() else { panic!() };
            if case == "unread" {
                terminal.lock().unwrap().set_user_unread(true);
            } else if case == "held" {
                hub.state.lock().unwrap().retained_commands.insert(key.clone(), ctrl.clone());
            } else if case == "other-owner" {
                terminal.lock().unwrap().other_size_owner = true;
            }
            let endpoint = RexEndpoint::Unix(PathBuf::new());
            let mut checked_readers = false;
            let mut checked_report = false;
            tokio::time::timeout(Duration::from_secs(4), async {
                let pending = job.run(&hub.inner, "dev-box", &ctrl, &endpoint);
                tokio::pin!(pending);
                loop {
                    let (call, reply) = tokio::select! {
                        _ = &mut pending => break,
                        Some(request) = wire.recv() => request,
                    };
                    assert_eq!(call["payload"]["session_id"], "s1");
                    let payload = match call["method"].as_str().unwrap() {
                        "session.view" => json!(view),
                        "com.superlogical.terminal.process" => json!({"last_exit":{"exit_code":0}}),
                        "com.superlogical.terminal.program_status" => {
                            checked_report = true;
                            if case == "reported" { json!({"records":[{"state":"done"}]}) } else { json!({"records":[]}) }
                        }
                        "session.list_clients" => {
                            checked_readers = true;
                            match case {
                                "shared" => json!({"clients":[{"client_id":"fixture"},{"client_id":"other"}]}),
                                "unknown" => json!({"clients":[{"client_id":null}]}),
                                "missing" => json!({"clients":[]}),
                                "stale" => json!({"clients":[{"client_id":"other"}]}),
                                "late" => {
                                    terminal.lock().unwrap().set_user_unread(true);
                                    json!({"clients":[{"client_id":"fixture"}]})
                                }
                                _ => json!({"clients":[{"client_id":"fixture"}]}),
                            }
                        }
                        method => panic!("{case} cleanup sent {method}"),
                    };
                    reply.send(payload).unwrap();
                }
            })
            .await
            .unwrap();
            if matches!(case, "shared" | "unknown" | "missing" | "stale" | "late") {
                assert!(checked_readers, "{case}");
            }
            if case == "reported" {
                assert!(checked_report);
            }
            assert!(wire.try_recv().is_err());
        }
    });
}

/// The panes claimed (`HostInputOp::Own`) as asked, none if nothing was.
fn claimed(asked: &mut tokio::sync::mpsc::UnboundedReceiver<HostInputOp>) -> Vec<String> {
    match asked.try_recv() {
        Ok(HostInputOp::Own { block_ids, .. }) => block_ids,
        _ => Vec::new(),
    }
}

/// Choosing a tab, as bringing its window forward, takes the panes it
/// shows, never one it hides (Astra R2 #13, Neon R2 #7): a zoomed
/// tab's other splits, chosen, were taken from the desktop that shows
/// them; a floating pane put away (only its button shows) was taken
/// as its window came forward. One brought back by the choice is
/// taken with them.
#[test]
fn a_tab_chosen_claims_only_the_panes_it_shows() {
    let (hub, mut asked) = a_tab_held_by_another(Some("b-2"));
    hub.select("dev-box", "s1", "w1", None);
    assert_eq!(claimed(&mut asked), ["b-2"], "a zoomed tab chosen: its zoomed pane alone");
    let (hub, mut asked) = a_tab_with_a_float_held_by_another(None, Some("minimized"));
    assert!(hub.take_tab_in_front("dev-box", "s1"));
    assert_eq!(claimed(&mut asked), ["b-1", "b-2"], "brought forward: not the float put away");
    let (hub, mut asked) = a_tab_with_a_float_held_by_another(None, Some("normal"));
    hub.select("dev-box", "s1", "w1", None);
    assert_eq!(claimed(&mut asked), ["b-1", "b-2", "b-3"], "a float shown is shown");
    let (hub, mut asked) = a_tab_with_a_float_held_by_another(None, Some("minimized"));
    hub.select("dev-box", "s1", "", Some("b-3"));
    assert_eq!(claimed(&mut asked), ["b-1", "b-2", "b-3"], "a float brought back by the choice is taken with them");
}

/// A tab taken as its window is dragged is asked for once, however
/// many steps the drag has before the host answers (Astra R1 #7,
/// Neon R1 #2: each step queued its own claim, a round trip each,
/// ahead of what was typed next); asked again once answered and
/// still another's.
#[test]
fn a_tab_is_claimed_once_however_often_asked() {
    let (hub, mut asked) = a_tab_held_by_another(None);
    for _ in 0..20 {
        hub.take_tab_in_front("dev-box", "s1");
    }
    match asked.try_recv() {
        Ok(HostInputOp::Own { block_ids, .. }) => assert_eq!(block_ids, ["b-1", "b-2"]),
        _ => panic!("one claim of both panes"),
    }
    assert!(asked.try_recv().is_err(), "and no other");
    // (Answered, the pane still another's: asked anew.)
    for block in hub.state.lock().unwrap_or_else(|e| e.into_inner()).blocks.values() {
        block.lock().unwrap_or_else(|e| e.into_inner()).owning = false;
    }
    assert!(hub.take_tab_in_front("dev-box", "s1"));
    assert!(matches!(asked.try_recv(), Ok(HostInputOp::Own { .. })));
}

/// A tab with a pane zoomed shows that pane alone: only it is taken
/// as the window comes forward (Astra R1 #6).
#[test]
fn a_zoomed_tab_claims_the_pane_it_shows() {
    let (hub, mut asked) = a_tab_held_by_another(Some("b-2"));
    assert!(hub.take_tab_in_front("dev-box", "s1"));
    match asked.try_recv() {
        Ok(HostInputOp::Own { block_ids, .. }) => assert_eq!(block_ids, ["b-2"]),
        _ => panic!("a claim of the zoomed pane"),
    }
}

/// Whose a pane's size is, from an older word than the last had, is
/// not taken (Astra R1 #15): a view fetched before an owner change
/// can't undo it; a newer view mends one missed.
#[test]
fn an_older_word_of_whose_a_pane_is_is_not_taken() {
    let mut b = BlockRuntime::new(80, 24, &TerminalTheme::default());
    b.owner_said(10, Some("other"), Some("me"));
    assert!(b.other_size_owner);
    b.owner_said(8, None, Some("me"));
    assert!(b.other_size_owner, "an older view's word isn't taken");
    b.owner_said(12, Some("me"), Some("me"));
    assert!(!b.other_size_owner, "a newer one's is");
    b.owner_said(0, Some("other"), Some("me"));
    assert!(b.other_size_owner, "a word of no number (a pane's first) is taken");
}

/// A size asked while the pane became another client's says nothing
/// of the host's size: the answer (`{}`, the size kept as a wish)
/// isn't taken as given, and the asker stops (Neon R1 #3).
#[test]
fn a_size_answered_once_the_pane_is_anothers_is_not_taken_as_had() {
    let mut b = BlockRuntime::new(80, 24, &TerminalTheme::default());
    let wide = (160, 40, 8, 16);
    b.size.want(wide);
    let asked = b.size.next().unwrap();
    b.size.asker = true;
    b.owner_said(5, Some("other"), Some("me"));
    assert_eq!(b.size_answered(asked, SizeAnswer::Given), SizeStep::Done);
    assert_eq!(b.size.host, None, "not had: kept as a wish there");
    assert!(!b.size.asker && b.size.asking.is_none());
    // (Its own again, the size is asked anew.)
    b.owner_said(6, None, Some("me"));
    assert!(b.size.needs_ask(wide));
}

/// An asker that failed its last try stops at once (Neon R1 #5: it
/// slept up to 37.5 s first, to find nothing to do).
#[test]
fn an_asker_out_of_tries_stops_at_once() {
    let mut b = BlockRuntime::new(80, 24, &TerminalTheme::default());
    b.size.want((120, 30, 8, 16));
    b.size.asker = true;
    let mut asked = b.size.next().unwrap();
    for n in 1..SIZE_TRIES {
        assert_eq!(b.size_answered(asked, SizeAnswer::Unsure), SizeStep::Wait(n));
        asked = b.size.next().unwrap();
    }
    assert_eq!(b.size_answered(asked, SizeAnswer::Unsure), SizeStep::Done);
    assert!(!b.size.asker);
    b.size.want((121, 30, 8, 16));
    b.size.asker = true;
    let asked = b.size.next().unwrap();
    assert_eq!(b.size_answered(asked, SizeAnswer::Refused), SizeStep::Done, "a refusal: no wait either");
}

/// Only the last status request's answer applies (Astra R1 #11): two
/// streams had in a row asked twice; the first answer, come after the
/// second, replayed what the second kept, and the second, its buffer
/// spent, undid a newer change. And nothing is kept when nothing is
/// asked.
#[test]
fn only_the_last_status_request_applies_its_answer() {
    let mut b = BlockRuntime::new(40, 12, &TerminalTheme::default());
    let change = |v| StatusUpdate::parse("program_status_changed", &v).unwrap();
    b.status_event(39, change(json!({"id":"","record":{"state":"working"},"reason":"report"})));
    assert!(b.pending_status.is_none(), "nothing asked: nothing kept");
    let first = b.begin_status();
    let second = b.begin_status();
    b.status_event(42, change(json!({"id":"","record":{"state":"blocked"},"reason":"report"})));
    b.status_answered(second, Some(olo_rex_client::RpcResult { seq: 41, payload: vec![ProgramStatusRecord { state: "working".into(), ..Default::default() }] }));
    assert_eq!(b.recompute_activity(), AgentActivity::Blocked, "42 replayed over 41");
    b.status_answered(first, Some(olo_rex_client::RpcResult { seq: 40, payload: vec![ProgramStatusRecord { state: "working".into(), ..Default::default() }] }));
    assert_eq!(b.recompute_activity(), AgentActivity::Blocked, "the earlier request's answer, come late, changes nothing");
    assert!(b.pending_status.is_none());
}

/// What a stream left is offered back to its own host instance and
/// client only, and not after its time (Astra R1 #2): never sent to
/// another server under the host's name. A takeover's resumed stream
/// renews it; only its own token's end forgets it.
#[test]
fn what_a_stream_left_is_its_owners_alone() {
    let hub = RexHub::test_offline(|_| {});
    let inner = &hub.inner;
    let bk = BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: "b-1".into() };
    let owner = StreamOwner { host_instance: 7, client: Some("client:a".into()), direct_host: None };
    let left = |token: u8, owner: &StreamOwner| StreamLeft { token: [token; 16], bytes: 100, at: Instant::now(), owner: owner.clone(), task: 1 };
    inner.streams_left.lock().unwrap().insert(bk.clone(), left(1, &owner));
    assert!(inner.stream_left_for(&bk, &StreamOwner { host_instance: 8, ..owner.clone() }).is_none(), "another host instance: none");
    assert!(inner.stream_left_for(&bk, &owner).is_some(), "and its own still has it (Astra R2 #4: it was forgotten)");
    assert!(inner.stream_left_for(&bk, &StreamOwner { client: Some("client:b".into()), ..owner.clone() }).is_none(), "another client: none");
    inner.streams_left.lock().unwrap().insert(bk.clone(), StreamLeft { at: Instant::now() - STREAM_LEFT_KEPT, ..left(1, &owner) });
    assert!(inner.stream_left_for(&bk, &owner).is_none(), "past its time, looked up");
    inner.streams_left.lock().unwrap().insert(bk.clone(), left(1, &owner));
    inner.renew_stream_left(&bk, &[1; 16], [2; 16], 120);
    let renewed = inner.stream_left_for(&bk, &owner).unwrap();
    assert_eq!((renewed.token, renewed.bytes), ([2; 16], 120), "the resumed stream's own token");
    inner.forget_stream_left(&bk, &[1; 16]);
    assert!(inner.stream_left_for(&bk, &owner).is_some(), "an old token's end doesn't forget the new");
    inner.forget_stream_left(&bk, &[2; 16]);
    assert!(inner.stream_left_for(&bk, &owner).is_none());
    inner.streams_left.lock().unwrap().insert(bk.clone(), left(3, &owner));
    inner.forget_streams_of("dev-box");
    assert!(inner.streams_left.lock().unwrap().is_empty(), "a host gone or replaced: all of its");
}

/// A task of a pane's that ends after a later one began (the pane had
/// anew after a reconnect, the old task's end signalled, not waited
/// for) neither leaves its token over what the later one left nor
/// forgets it (Astra R2 #4): the later stream, lost, then had nothing
/// to take it over with, and its pane stayed blank until the server
/// ended it.
#[test]
fn a_task_that_ends_late_leaves_the_later_ones_alone() {
    let hub = RexHub::test_offline(|_| {});
    let inner = &hub.inner;
    let bk = BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: "b-1".into() };
    let owner = StreamOwner { host_instance: 7, client: Some("client:a".into()), direct_host: None };
    let left = |token: u8, task: u64| StreamLeft { token: [token; 16], bytes: 100, at: Instant::now(), owner: owner.clone(), task };
    // (The later task, 2, lost its stream; then the old one, 1, ends.)
    inner.keep_stream_left(&bk, left(2, 2));
    inner.keep_stream_left(&bk, left(1, 1));
    assert_eq!(inner.stream_left_for(&bk, &owner).map(|l| l.token), Some([2; 16]), "the later one's stays");
    // (The old task had a stream anew, as it ended: the later one's isn't its to forget.)
    inner.forget_stream_left_before(&bk, 1);
    assert!(inner.stream_left_for(&bk, &owner).is_some());
    // (The later task's own new stream: its own is forgotten.)
    inner.forget_stream_left_before(&bk, 2);
    assert!(inner.stream_left_for(&bk, &owner).is_none());
    // (A task's own later loss: kept over its earlier one.)
    inner.keep_stream_left(&bk, left(3, 3));
    inner.keep_stream_left(&bk, left(4, 3));
    assert_eq!(inner.stream_left_for(&bk, &owner).map(|l| l.token), Some([4; 16]));
}

/// The sessions the windows show outlast their host's connection
/// (Astra R1 #14, Neon R1 #7: they were read from the front panes,
/// which a disconnect clears, and a connection made again attached
/// in the server's order); and only terminals count for the streams
/// opened beforehand.
#[test]
fn the_sessions_shown_outlast_a_disconnect() {
    let hub = RexHub::test_offline(|_| {});
    let win = crate::ui::WinId(1);
    hub.window_shows(win, "dev-box", Some("s2"));
    hub.set_window_front_pane(win, None);
    assert_eq!(hub.inner.sessions_shown("dev-box"), HashSet::from(["s2".to_owned()]));
    assert!(hub.inner.sessions_shown("other").is_empty());
    hub.window_shows(win, "dev-box", None);
    assert!(hub.inner.sessions_shown("dev-box").is_empty(), "a window closed shows nothing");
    let mut blocks = HashMap::new();
    for (id, creator) in [("t-1", "com.superlogical.terminal"), ("t-2", "com.superlogical.terminal"), ("w-1", "com.superlogical.web")] {
        let mut b = BlockRuntime::new(80, 24, &TerminalTheme::default());
        // (As its session's view had it: `ingest_session`.)
        b.creator_name = creator.into();
        b.is_terminal =
            attaches_a_stream(&BlockInfo { block_id: id.into(), label: String::new(), creator_name: creator.into(), flavor: String::new(), host_id: String::new(), owner: None, ..Default::default() });
        blocks.insert(BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: id.into() }, Arc::new(Mutex::new(b)));
    }
    assert_eq!(terminals_of(&blocks, "dev-box"), 2);
}

/// A size its host didn't take isn't taken as given: it is asked
/// again (it was taken as given the moment it was asked, and a view
/// already that size asked nothing more).
#[test]
fn a_size_not_taken_is_asked_again() {
    let mut s = SizeAsked::default();
    let big = (269, 70, 6, 15);
    s.want(big);
    assert_eq!(s.next(), Some(big));
    assert_eq!(s.next(), None, "one on its way at a time");
    assert!(s.answered(big, SizeAnswer::Unsure), "a failure of the size wanted now");
    assert_eq!(s.next(), Some(big), "not known to be given: asked again");
    assert!(!s.answered(big, SizeAnswer::Given));
    assert_eq!(s.next(), None, "given: nothing more to ask");
    // (Never more than so many times in a row, until the view's size changes.)
    let mut s = SizeAsked::default();
    s.want(big);
    for _ in 0..SIZE_TRIES {
        let asked = s.next().expect("asked while tries are left");
        s.answered(asked, SizeAnswer::Unsure);
    }
    assert_eq!(s.next(), None, "left after {SIZE_TRIES} failures in a row");
    s.want((270, 70, 6, 15));
    assert_eq!(s.next(), Some((270, 70, 6, 15)), "a new size is asked anew");
}

/// Sizes wanted while one is on its way: the last is asked when its
/// answer comes, and none between (as a window is dragged larger).
#[test]
fn the_last_size_wanted_is_asked_last() {
    let mut s = SizeAsked::default();
    s.want((100, 30, 8, 16));
    let first = s.next().unwrap();
    for cols in 101..120 {
        s.want((cols, 30, 8, 16));
        assert_eq!(s.next(), None);
    }
    s.answered(first, SizeAnswer::Given);
    assert_eq!(s.next(), Some((119, 30, 8, 16)));
    s.answered((119, 30, 8, 16), SizeAnswer::Given);
    assert_eq!(s.next(), None);
}

/// The host's own word of its size (its stream's resize, another
/// client's view having it) is what it has: the view's size is asked
/// again where they differ.
#[test]
fn the_hosts_word_of_its_size_is_what_it_has() {
    let mut b = BlockRuntime::new(60, 12, &TerminalTheme::default());
    b.size.want((163, 43, 6, 15));
    let asked = b.size.next().unwrap();
    b.size.answered(asked, SizeAnswer::Given);
    assert!(b.inline(InlineApc::Resize { cols: 80, rows: 24, cell_width_px: 8, cell_height_px: 16, owner: None }, Some("here")).unwrap().is_none());
    assert_eq!(b.size.next(), Some((163, 43, 6, 15)), "the host went back to 80×24: this view's size is asked again");
}

/// An answer that didn't come leaves the host's size unknown (Astra
/// R1 #4): 100 had, 150 asked and given there, the view dragged back
/// to 100 meanwhile, the answer to 150 lost. It was taken as the host
/// still at 100, and nothing more was asked: the terminal stayed 150.
#[test]
fn a_lost_answer_leaves_the_hosts_size_unknown() {
    let mut s = SizeAsked::default();
    let (narrow, wide) = ((100, 30, 8, 16), (150, 30, 8, 16));
    s.want(narrow);
    let asked = s.next().unwrap();
    s.answered(asked, SizeAnswer::Given);
    s.want(wide);
    let asked = s.next().unwrap();
    s.want(narrow);
    assert!(!s.answered(asked, SizeAnswer::Unsure), "150 is wanted no longer: no failure of 100's");
    assert_eq!(s.next(), Some(narrow), "the host's size unknown: 100 asked again");
}

/// A refusal of a size wanted no longer isn't the new size's (Astra
/// R1 #4: a 400 for a superseded size left the new one never asked).
#[test]
fn a_refusal_counts_against_the_size_refused() {
    let mut s = SizeAsked::default();
    s.want((100, 30, 8, 16));
    let asked = s.next().unwrap();
    s.want((120, 30, 8, 16));
    assert!(!s.answered(asked, SizeAnswer::Refused));
    assert_eq!(s.next(), Some((120, 30, 8, 16)));
    assert!(s.answered((120, 30, 8, 16), SizeAnswer::Refused), "refused itself");
    assert_eq!(s.next(), None, "a size refused as such isn't asked again");
}

/// The host's word of its size while an ask was on its way is what
/// it has, not the answer that comes after it (Neon R1 #3): 160 asked,
/// the host then at 80 (another client's view, its stream said so),
/// the answer to 160 come last. It was taken as 160, and the view,
/// 160 too, asked nothing.
#[test]
fn the_hosts_word_during_an_ask_outlasts_its_answer() {
    let mut b = BlockRuntime::new(60, 12, &TerminalTheme::default());
    let wide = (160, 40, 8, 16);
    b.size.want(wide);
    let asked = b.size.next().unwrap();
    b.inline(InlineApc::Resize { cols: 80, rows: 24, cell_width_px: 8, cell_height_px: 16, owner: None }, Some("here")).unwrap();
    b.size.answered(asked, SizeAnswer::Given);
    assert_eq!(b.size.next(), Some(wide), "80×24 is what the host has: 160×40 asked again");
}

/// A new stream's screen is the host's size now: what was known of
/// it is forgotten (Neon R1 #4: a pane had again after its PTY was
/// resized elsewhere kept the old size as had, and asked nothing).
#[test]
fn a_new_streams_screen_forgets_the_hosts_size() {
    let mut b = BlockRuntime::new(60, 12, &TerminalTheme::default());
    let size = (163, 43, 6, 15);
    b.size.want(size);
    let asked = b.size.next().unwrap();
    b.size.answered(asked, SizeAnswer::Given);
    assert!(!b.size.needs_ask(size));
    let restored = GhosttyTerminal::new(90, 20).unwrap();
    b.restore_terminal(restored).unwrap();
    assert!(b.size.needs_ask(size), "the view hands its size on again");
    assert_eq!(b.size.next(), Some(size));
}

/// A new stream's screen tries its size anew, and an answer on its
/// way to an ask of before it says nothing of the host's size now
/// (Astra R2 #14): with its tries spent by the last stream's host,
/// the pane kept its old size until its window's size next changed;
/// and a late "given" set back the size the new screen had forgotten.
#[test]
fn a_new_screen_tries_its_size_anew() {
    let mut b = BlockRuntime::new(60, 12, &TerminalTheme::default());
    let size = (150, 40, 6, 15);
    b.size.want(size);
    for _ in 0..SIZE_TRIES {
        let asked = b.size.next().unwrap();
        b.size.answered(asked, SizeAnswer::Unsure);
    }
    assert!(!b.size.needs_ask(size), "its tries spent");
    b.restore_terminal(GhosttyTerminal::new(80, 24).unwrap()).unwrap();
    assert!(b.size.needs_ask(size), "tried anew on the new screen");
    // (An ask on its way as the new screen comes: its answer isn't the host's size.)
    let asked = b.size.next().unwrap();
    b.restore_terminal(GhosttyTerminal::new(80, 24).unwrap()).unwrap();
    b.size.answered(asked, SizeAnswer::Given);
    assert!(b.size.needs_ask(size), "asked again after it: the host's size isn't known");
}

/// A size wanted while its ask is on its way doesn't wake the asker
/// (Neon R2 #6): the wake was kept, and the asker's next wait after
/// a failure was skipped, asking again at once. One waiting is woken.
#[test]
fn a_size_wanted_while_one_is_asked_keeps_no_wake() {
    let (hub, _asked) = a_tab_held_by_another(None);
    let key = BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: "b-1".into() };
    let br = hub.state.lock().unwrap_or_else(|e| e.into_inner()).blocks[&key].clone();
    let wake = {
        let mut g = br.lock().unwrap_or_else(|e| e.into_inner());
        g.other_size_owner = false;
        g.size.want((100, 30, 8, 16));
        g.size.asker = true;
        g.size.asking = g.size.next();
        g.size_wake.clone()
    };
    for cols in 101..=120 {
        hub.resize_block(&key, cols, 30, 8, 16);
    }
    // Register the waiter after the burst. A saved wake would make it ready immediately.
    let mut waiter = std::pin::pin!(wake.notified());
    assert!(!waiter.as_mut().enable(), "no wake kept while an ask is on its way");
    br.lock().unwrap_or_else(|e| e.into_inner()).size.asking = None;
    hub.resize_block(&key, 121, 30, 8, 16);
    assert!(waiter.as_mut().enable(), "a new size wakes the waiting sender");
}

/// A pane's stream's word of whose its size is, unnumbered, doesn't
/// undo the host's numbered word (Astra R2 #11): a resize sent before
/// another desktop took the pane, read after the owner change, gave
/// it back to this client, which then sent a size the host kept as a
/// wish, and skipped a claim it needed.
#[test]
fn a_streams_word_of_the_owner_is_not_taken_over_the_hosts() {
    let mut b = BlockRuntime::new(80, 24, &TerminalTheme::default());
    b.inline(InlineApc::Resize { cols: 90, rows: 20, cell_width_px: 8, cell_height_px: 16, owner: Some("other".into()) }, Some("me")).unwrap();
    assert!(b.other_size_owner, "before any numbered word: the stream's");
    b.owner_said(12, Some("other"), Some("me"));
    b.inline(InlineApc::Resize { cols: 100, rows: 30, cell_width_px: 8, cell_height_px: 16, owner: Some("me".into()) }, Some("me")).unwrap();
    assert!(b.other_size_owner, "the host's numbered word stands");
    assert_eq!(b.terminal.size(), (100, 30), "its size taken all the same");
    // (A claim answered at 10, after the owner change at 12: not taken.)
    b.owner_said(10, Some("me"), Some("me"));
    assert!(b.other_size_owner);
    b.owner_said(14, Some("me"), Some("me"));
    assert!(!b.other_size_owner, "a later claim's answer is");
}

/// The streams opened beforehand are counted by the terminals there,
/// as each was had: by the word that has a stream had for it (Astra
/// R2 #17), not by a creator's name.
#[test]
fn terminals_are_counted_as_their_streams_are_had() {
    let block = |creator: &str, flavor: &str| BlockInfo {
        block_id: "b".into(),
        label: String::new(),
        creator_name: creator.into(),
        flavor: flavor.into(),
        host_id: String::new(),
        owner: None,
        ..Default::default()
    };
    assert!(attaches_a_stream(&block("", "com.superlogical.terminal.shell")), "a terminal's flavor, no creator");
    assert!(attaches_a_stream(&block("com.superlogical.terminal", "")));
    assert!(!attaches_a_stream(&block("com.superlogical.terminal-notes", "notes")), "a creator whose name only begins so");
    let mut blocks = HashMap::new();
    for (id, terminal) in [("a", true), ("b", true), ("c", false)] {
        let mut b = BlockRuntime::new(80, 24, &TerminalTheme::default());
        (b.creator_name, b.is_terminal) = (String::new(), terminal);
        blocks.insert(BlockKey { host_key: "dev-box".into(), session_id: "s1".into(), block_id: id.into() }, Arc::new(Mutex::new(b)));
    }
    assert_eq!(terminals_of(&blocks, "dev-box"), 2);
}

/// The view hands its size on where the host isn't known to have
/// it, though the grid here is that size already (Astra R1 #5: the
/// canvas compared only with its own grid and left a queued size).
#[test]
fn the_view_hands_on_a_size_its_grid_has() {
    let mut s = SizeAsked::default();
    let size = (100, 30, 8, 16);
    assert!(s.needs_ask(size), "never wanted");
    s.want(size);
    let asked = s.next().unwrap();
    s.asker = true;
    assert!(!s.needs_ask(size), "being asked");
    s.answered(asked, SizeAnswer::Unsure);
    s.asker = false;
    assert!(s.needs_ask(size), "the host may not have it, and nobody asks");
    let asked = s.next().unwrap();
    s.answered(asked, SizeAnswer::Given);
    assert!(!s.needs_ask(size), "had");
}

#[test]
fn rejected_resizes_leave_the_pane_at_its_last_valid_size() {
    let mut b = BlockRuntime::new(40, 10, &TerminalTheme::default());
    b.terminal.vt_write(b"retained");
    let invalid = InlineApc::Resize { cols: u16::MAX, rows: u16::MAX, cell_width_px: 0, cell_height_px: 0, owner: Some("other".into()) };
    assert!(b.inline(invalid, None).is_err());
    assert_eq!(b.terminal.size(), (40, 10));
    assert_eq!(b.terminal.viewport_row_text(0), "retained");
    assert!(!b.other_size_owner);
    assert!(b.size.host.is_none());
    b.inline(InlineApc::Resize { cols: 50, rows: 10, cell_width_px: 0, cell_height_px: 0, owner: None }, None).unwrap();
    assert_eq!(b.terminal.size(), (50, 10));
    b.input_ready = true;
    b.inline(InlineApc::ChildExited { exit_code: 17 }, None).unwrap();
    assert!(!b.input_ready);
    assert!(b.has_ended());
}

#[test]
fn ordered_paint_the_newest_theme_reaches_both_replicas_and_the_host_after_a_delayed_reply() {
    use olo_rex_vt::Rgb;
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut requests) = hub.test_requests().await;
        let key = files::install_test_pane(&hub, ctrl.clone());
        let (one, two, colours) = {
            let mut state = hub.state.lock().unwrap();
            let other = BlockKey { block_id: "second".into(), ..key.clone() };
            let two = Arc::new(Mutex::new(BlockRuntime::new(64, 24, &state.active_theme())));
            state.blocks.insert(other, two.clone());
            (state.blocks[&key].clone(), two, state.active_theme.subscribe())
        };
        let set = |r, g, b| hub.recolour(|_| TerminalTheme { background: Rgb::new(r, g, b), ..TerminalTheme::default() });
        let painted = |pane: &Mutex<BlockRuntime>| {
            let mut b = pane.lock().unwrap();
            b.paint_frame(Instant::now(), true);
            b.frame.header.as_ref().unwrap().0.background.to_hex()
        };
        let check = |request: &Value, colour: &str, scheme: &str| {
            assert_eq!(request["method"], "com.superlogical.terminal.set_theme");
            assert_eq!(request["payload"]["block_id"], key.block_id);
            assert_eq!(request["payload"]["args"]["background"], colour);
            assert_eq!(request["payload"]["args"]["scheme"], scheme);
        };
        set(0xfa, 0xfb, 0xfc);
        two.lock().unwrap().live_output(b"\x1b]11;#721f53\x07");
        let work = async {
            let delayed = async {
                let (old, answer) = requests.recv().await.unwrap();
                check(&old, "#fafbfc", "light");
                set(0x22, 0x22, 0x22);
                set(0x10, 0x20, 0x30);
                assert_eq!(painted(&one), "#102030");
                assert_eq!(painted(&two), "#721f53");
                two.lock().unwrap().live_output(b"\x1b]111\x07");
                assert_eq!(painted(&two), "#102030");
                answer.send(json!({})).unwrap();
                let (latest, answer) = requests.recv().await.unwrap();
                check(&latest, "#102030", "dark");
                answer.send(json!({})).unwrap();
            };
            tokio::select! {
                () = RexHubInner::tell_colours(&ctrl, &key, &one, colours.clone()) => panic!("the live theme sender stopped"),
                () = delayed => {}
            }
            // A replacement stream sends the latest theme before it attaches.
            tokio::select! {
                () = RexHubInner::tell_colours(&ctrl, &key, &one, colours) => panic!("the next sender stopped"),
                request = requests.recv() => {
                    let (again, answer) = request.unwrap();
                    check(&again, "#102030", "dark");
                    answer.send(json!({})).unwrap();
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(3), work).await.unwrap();
    });
}

#[test]
fn an_inline_resize_and_theme_apply_to_the_stream_in_order() {
    let mut b = BlockRuntime::new(60, 12, &TerminalTheme::default());
    assert!(b.inline(InlineApc::Resize { cols: 90, rows: 20, cell_width_px: 8, cell_height_px: 16, owner: Some("other".into()) }, Some("here")).unwrap().is_none());
    assert_eq!(b.terminal.size(), (90, 20));
    assert!(b.other_size_owner);
    b.inline(InlineApc::Theme { foreground: None, background: Some("#abcdef".into()), cursor: None, palette: vec![], scheme: None }, None).unwrap();
    assert_eq!(b.current_theme.background.to_hex(), "#abcdef");
    b.inline(InlineApc::Theme { foreground: Some("#123456".into()), background: None, cursor: None, palette: vec![], scheme: None }, None).unwrap();
    assert_eq!(b.current_theme.background, TerminalTheme::default().background);
    assert_eq!(b.current_theme.foreground.to_hex(), "#123456");
}
fn resizing_shell() -> BlockRuntime {
    let mut block = BlockRuntime::new(80, 24, &TerminalTheme::default());
    block.data_connected = true;
    block.terminal.vt_write(b"prompt");
    block.frame.capture(&mut block.render_state, &block.terminal).unwrap();
    block
}

#[test]
fn ordered_paint_holds_a_snapshot_placement_until_its_deletion_is_complete() {
    let key = BlockKey { host_key: "local".into(), session_id: "studio".into(), block_id: "snapshot".into() };
    let (tx, rx) = std::sync::mpsc::channel();
    let hub = RexHub::test_offline(move |notice| {
        if let HubNotice::BlockOutput(key) = notice {
            tx.send(key).unwrap();
        }
    });
    let mut source = GhosttyTerminal::new(80, 24).unwrap();
    source.resize(80, 24, 8, 16).unwrap();
    source.vt_write(b"\x1b_Ga=T,f=24,s=1,v=1,i=7;ESIz\x1b\\");
    let mut bytes = source.encode_snapshot().unwrap();
    let last = bytes.pop().unwrap();
    let mut attach = crate::attach::Attachment::snapshot();
    assert!(attach.push(&bytes).unwrap().is_none());
    let tail = [last, b'!'];
    let screen = attach.push(&tail).unwrap().unwrap();
    let mut b = resizing_shell();
    b.restore_terminal(screen.terminal.unwrap()).unwrap();
    b.live_output(&screen.live);
    let now = Instant::now();
    b.resize_for_view((80, 24, 8, 16), false, now);
    let image = b.terminal.kitty_image_rgba(7).unwrap();
    assert_eq!(image.rgba, [17, 34, 51, 255]);
    let pending = b.paint_frame(now, false).1;
    assert_eq!(pending, [(7, image.generation)]);

    // A synchronized redraw deletes the pixels before the worker starts.
    b.live_output(b"\x1b[?2026h\x1b_Ga=d,d=A\x1b\\");
    assert!(b.terminal.kitty_image_rgba(7).is_none());
    let owner = b.frame.owner;
    let block = Arc::new(Mutex::new(b));
    hub.prepare_images(block.clone(), key.clone(), owner, pending);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), key);
    let mut b = block.lock().unwrap();
    for _ in 0..3 {
        let (held, missing) = b.paint_frame(now, true);
        assert!(held.is_some());
        assert!(missing.is_empty(), "the same failed lookup must not schedule another worker");
        assert!(b.frame.textures.contains_key(&(7, image.generation)));
    }
    b.live_output(b"\x1b[?2026l");
    assert_eq!(b.paint_frame(now, true), (None, Vec::new()));
    assert!(b.frame.textures.is_empty());
    assert!(b.missed_images.is_empty());
}

#[test]
fn ordered_size_a_late_answer_cannot_confirm_a_previous_owners_wish() {
    let wide = (160, 40, 8, 16);
    for answer in [SizeAnswer::Given, SizeAnswer::Refused, SizeAnswer::Unsure] {
        let mut b = resizing_shell();
        b.size.want(wide);
        b.size.asker = true;
        let asked = b.size.next().unwrap();
        b.owner_said(10, Some("other"), Some("me"));
        assert!(!b.can_resize_for_view());
        b.owner_said(11, Some("me"), Some("me"));
        assert!(b.can_resize_for_view());
        assert_eq!(b.size.next(), None, "let the old request finish first");
        assert_eq!(b.size_answered(asked, answer), SizeStep::Ask(wide), "{answer:?}");
        assert_eq!(b.size.failures, 0);
        b.owner_said(9, Some("other"), Some("me"));
        b.owner_said(12, Some("me"), Some("me"));
        assert_eq!(b.size_answered(wide, SizeAnswer::Given), SizeStep::Done);
        assert!(!b.size.needs_ask(wide));
    }
}

#[test]
fn ordered_size_a_late_refusal_does_not_block_the_replacement_stream() {
    let target = (150, 40, 6, 15);
    for answer in [SizeAnswer::Refused, SizeAnswer::Unsure, SizeAnswer::Given] {
        let mut b = resizing_shell();
        b.size.want(target);
        b.size.asker = true;
        let asked = b.size.next().unwrap();
        b.restore_terminal(GhosttyTerminal::new(70, 18).unwrap()).unwrap();
        b.inline(InlineApc::Resize { cols: 70, rows: 18, cell_width_px: 7, cell_height_px: 14, owner: None }, None).unwrap();
        assert_eq!(b.size_answered(asked, answer), SizeStep::Ask(target), "{answer:?}");
        assert_eq!(b.size.host, Some((70, 18, 7, 14)));
        assert_eq!(b.size.failures, 0);
        assert_eq!(b.size_answered(target, SizeAnswer::Refused), SizeStep::Done);
        assert!(!b.size.needs_ask(target), "a refusal for the new stream still counts");
    }
}

#[test]
fn ordered_size_a_stream_handoff_preserves_the_latest_report_and_only_the_last_request() {
    let mut b = resizing_shell();
    let initial = (100, 30, 8, 16);
    let latest = (112, 30, 9, 16);
    let owner = |who: &str| InlineApc::Resize { cols: 80, rows: 24, cell_width_px: 8, cell_height_px: 16, owner: Some(who.into()) };
    b.size.want(initial);
    b.size.asker = true;
    let asked = b.size.next().unwrap();
    b.inline(owner("other"), Some("me")).unwrap();
    assert!(!b.can_resize_for_view());
    b.inline(owner("me"), Some("me")).unwrap();
    assert!(b.can_resize_for_view());
    b.size.want((109, 30, 9, 16));
    b.size.want(latest);
    assert_eq!(b.size_answered(asked, SizeAnswer::Unsure), SizeStep::Ask(latest));
    assert_eq!(b.size.host, Some((80, 24, 8, 16)));
    assert_eq!(b.size_answered(latest, SizeAnswer::Given), SizeStep::Done);
    assert_eq!(b.size.host, Some(latest));
}

#[test]
fn ordered_paint_retries_a_kitty_image_when_the_primary_screen_returns() {
    let key = BlockKey { host_key: "local".into(), session_id: "studio".into(), block_id: "desk".into() };
    let (tx, rx) = std::sync::mpsc::channel();
    let hub = RexHub::test_offline(move |notice| {
        if let HubNotice::BlockOutput(key) = notice {
            tx.send(key).unwrap();
        }
    });
    for reuse_id in [false, true] {
        let block = Arc::new(Mutex::new(resizing_shell()));
        let now = Instant::now();
        let (owner, image) = {
            let mut b = block.lock().unwrap();
            b.resize(80, 24, 8, 16).unwrap();
            b.live_output(b"\x1b_Ga=T,f=24,s=1,v=1,i=7;ESIz\x1b\\");
            let pending = b.paint_frame(now, false).1;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].0, 7);
            assert!(b.paint_frame(now, false).1.is_empty(), "already in flight");
            // The VT can change screens before the worker acquires the block.
            b.live_output(b"\x1b[?1049h");
            if reuse_id {
                b.live_output(b"\x1b_Ga=T,f=24,s=1,v=1,i=7;////\x1b\\");
                assert_ne!(b.terminal.kitty_image_rgba(7).unwrap().generation, pending[0].1);
            } else {
                assert!(b.terminal.kitty_image_rgba(7).is_none());
            }
            (b.frame.owner, pending[0])
        };
        let decode = |keys| {
            hub.prepare_images(block.clone(), key.clone(), owner, keys);
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), key);
        };
        decode(vec![image]);
        let retry = {
            let mut b = block.lock().unwrap();
            assert!(b.frame.textures[&image].is_none());
            b.live_output(b"\x1b[?1049l");
            assert_eq!(b.terminal.kitty_image_rgba(7).unwrap().generation, image.1);
            assert!(b.resize_for_view((63, 24, 8, 16), false, now));
            let retry = b.paint_frame(now, false).1;
            assert!(b.frame.textures.contains_key(&image), "the exact placement survived reflow");
            assert_eq!(retry, [image], "worker missed the primary image, alternate reused its ID = {reuse_id}");
            assert!(b.paint_frame(now, false).1.is_empty(), "one retry per image");
            retry
        };
        decode(retry);
        let mut b = block.lock().unwrap();
        let texture = b.frame.textures[&image].as_ref().unwrap().clone();
        assert_eq!(texture.as_bytes(0).unwrap(), [51, 34, 17, 255]);
        assert!(b.resize_for_view((80, 24, 8, 16), false, now));
        assert!(b.paint_frame(now, false).1.is_empty());
        assert!(Arc::ptr_eq(b.frame.textures[&image].as_ref().unwrap(), &texture));
    }
}

#[test]
fn ordered_legacy_resize_keeps_kitty_placements_visible_for_an_observer() {
    let mut b = resizing_shell();
    let peer = |cols, cell_width_px, cell_height_px| InlineApc::Resize { cols, rows: 24, cell_width_px, cell_height_px, owner: Some("other".into()) };
    b.inline(peer(80, 8, 16), Some("me")).unwrap();
    b.live_output(b"\x1b[2;2H\x1b_Ga=T,q=2,f=24,s=1,v=1,i=11,c=6,r=2,C=1;ESIz\x1b\\");
    let now = Instant::now();
    b.paint_frame(now, false);
    assert_eq!(b.frame.placements.len(), 1);

    // Only the owner can restore the pixel dimensions with a view resize.
    b.inline(peer(38, 0, 0), Some("me")).unwrap();
    assert!(!b.can_resize_for_view());
    assert_eq!(b.terminal.size(), (38, 24));
    b.live_output(b"\x1b[6;2H\x1b_Ga=T,q=2,f=24,s=1,v=1,i=12,c=5,r=3,C=1;ESIz\x1b\\");
    let sizes = |b: &mut BlockRuntime| {
        b.paint_frame(now, false);
        let mut images = b.frame.placements.iter().map(|p| (p.image_id, p.pixel_width, p.pixel_height)).collect::<Vec<_>>();
        images.sort_unstable();
        images
    };
    assert_eq!(sizes(&mut b), [(11, 48, 32), (12, 40, 48)]);
    b.inline(peer(110, 9, 18), Some("me")).unwrap();
    assert_eq!(sizes(&mut b), [(11, 54, 36), (12, 45, 54)]);
}

#[test]
fn ordered_legacy_resize_does_not_restart_a_confirmed_request() {
    let mut b = resizing_shell();
    let first = (38, 24, 8, 16);
    let latest = (38, 24, 9, 18);
    let report = |cols, cell_width_px, cell_height_px| InlineApc::Resize { cols, rows: 24, cell_width_px, cell_height_px, owner: None };
    b.size.want(first);
    assert_eq!(b.size.next(), Some(first));
    b.inline(report(38, 0, 0), None).unwrap();
    assert_eq!(b.size_answered(first, SizeAnswer::Given), SizeStep::Done);
    assert_eq!(b.size.host, Some(first));
    b.inline(report(38, 0, 0), None).unwrap();
    assert!(!b.size.needs_ask(first));

    // An older reply cannot confirm a new cell size on the same grid.
    b.size.want(latest);
    assert_eq!(b.size.next(), Some(latest));
    b.inline(report(38, 8, 16), None).unwrap();
    b.inline(report(38, 0, 0), None).unwrap();
    assert_eq!(b.size_answered(latest, SizeAnswer::Given), SizeStep::Ask(latest));
    b.inline(report(38, 0, 0), None).unwrap();
    assert_eq!(b.size_answered(latest, SizeAnswer::Given), SizeStep::Done);
    assert_eq!(b.size.host, Some(latest));
    b.inline(report(80, 0, 0), None).unwrap();
    assert!(b.size.needs_ask(latest));
}

#[test]
fn ordered_paint_accepts_a_legacy_resize_without_cell_pixels() {
    let mut b = resizing_shell();
    let now = Instant::now();
    let target = (64, 12, 10, 22);
    assert!(b.resize_for_view(target, true, now));
    let record = |height| InlineApc::Resize { cols: 64, rows: 12, cell_width_px: if height == 0 { 0 } else { 10 }, cell_height_px: height, owner: None };
    b.inline(record(16), None).unwrap();
    b.live_output(b"old pixels");
    assert_eq!(b.held(now, true), Some(RESIZE_GRACE));
    b.inline(record(0), None).unwrap();
    assert_eq!(b.held(now, true), Some(RESIZE_GRACE));
    b.live_output(b"first ordered bytes");
    assert_eq!(b.held(now, true), None);
}

#[test]
fn ordered_paint_waits_for_the_target_cell_size_when_the_grid_matches() {
    let mut b = resizing_shell();
    let now = Instant::now();
    let resize = |width| InlineApc::Resize { cols: 60, rows: 20, cell_width_px: width, cell_height_px: 16, owner: Some("ours".into()) };
    let first = (60, 20, 7, 16);
    let latest = (60, 20, 9, 16);
    assert!(b.resize_for_view(first, true, now));
    assert_eq!(b.size.next(), Some(first));
    assert!(b.resize_for_view(latest, true, now + Duration::from_millis(20)));
    assert_eq!(b.size_answered(first, SizeAnswer::Given), SizeStep::Ask(latest));
    b.inline(resize(7), Some("ours")).unwrap();
    b.live_output(b"old size");
    assert_eq!(b.held(now + Duration::from_millis(40), true), Some(RESIZE_GRACE - Duration::from_millis(40)));
    b.inline(resize(9), Some("ours")).unwrap();
    b.live_output(b"\r\x1b[Knew size");
    assert_eq!(b.held(now + Duration::from_millis(50), true), None);
    assert_eq!(b.size_answered(latest, SizeAnswer::Given), SizeStep::Done);
    assert_eq!(b.size.host, Some(latest));
    assert_eq!(b.geometry, Some(latest));
    assert!(!b.size.needs_ask(latest));
}

fn first_painted_line(b: &BlockRuntime) -> String {
    let row = &b.frame.rows[&b.frame.order[0]].row;
    row.cells.iter().map(|c| char::from_u32(c.codepoint).unwrap_or(' ')).collect::<String>().trim_end_matches([' ', '\0']).to_owned()
}

#[test]
fn ordered_paint_stages_the_complete_prefix_at_every_split_of_the_csi() {
    let start = b"\x1b[?25;02026h";
    for cut in 0..=start.len() {
        let mut b = resizing_shell();
        let now = Instant::now();
        b.live_output(b"\r\x1b[Kready\x1b]11;#721f53\x07");
        b.live_output(&start[..cut]);
        b.live_output(&start[cut..]);
        b.live_output(b"\r\x1b[Kpartial\x1b]11;#197c72\x07");
        assert_eq!(b.paint_frame(now, true).0, Some(Duration::from_secs(1)), "cut {cut}");
        assert_eq!(first_painted_line(&b), "ready", "cut {cut}");
        assert_eq!(b.frame.header.as_ref().unwrap().0.background.to_hex(), "#721f53");
        assert_ne!(b.frame.terminal_revision, Some(b.terminal.revision()));
        let revision = b.frame.revision;
        b.live_output(b" output\x1b[?2026h");
        assert_eq!(b.paint_frame(now + Duration::from_millis(999), true).0, Some(Duration::from_millis(1)));
        assert_eq!(b.frame.revision, revision, "repeated DECSET at {cut}");
        b.live_output(b"\x1b[?2026l");
        assert_eq!(b.paint_frame(now + Duration::from_secs(1), true).0, None);
        assert_eq!(first_painted_line(&b), "partial output");
        assert_eq!(b.frame.header.as_ref().unwrap().0.background.to_hex(), "#197c72");
        assert_eq!(b.frame.terminal_revision, Some(b.terminal.revision()));
    }
}

#[test]
fn ordered_paint_a_split_decset_before_a_repeat_still_begins_a_new_frame() {
    let begin = b"\x1b[?25;02026h";
    for cut in 0..=begin.len() {
        let mut b = resizing_shell();
        let now = Instant::now();
        b.live_output(b"\x1b[?2026h\r\x1b[Kready");
        assert_eq!(b.paint_frame(now, true).0, Some(Duration::from_secs(1)));
        assert_eq!(first_painted_line(&b), "prompt");
        b.live_output(&[b"\x1b[?2026l".as_slice(), &begin[..cut]].concat());
        b.live_output(&[&begin[cut..], b"\r\x1b[Kpartial\x1b[?2026h"].concat());
        let later = now + Duration::from_millis(900);
        assert_eq!(b.paint_frame(later, true).0, Some(Duration::from_secs(1)), "cut {cut}");
        assert_eq!(first_painted_line(&b), "ready", "cut {cut}");
        b.live_output(b" done\x1b[?2026l");
        assert_eq!(b.paint_frame(later, true).0, None);
        assert_eq!(first_painted_line(&b), "partial done");
    }
    // A bare h can also be ordinary output before a complete DECSET.
    let mut b = resizing_shell();
    b.live_output(b"here\x1b[?2026h\r\x1b[Kpartial");
    assert!(b.paint_frame(Instant::now(), true).0.is_some());
    assert_eq!(first_painted_line(&b), "prompthere");
}

#[test]
fn ordered_paint_keeps_the_last_complete_screen_across_reads_and_timeouts() {
    let mut b = resizing_shell();
    let now = Instant::now();
    b.live_output(b"\x1b[?2026h\r\x1b[Kfirst\x1b[?2026l\x1b[?2026h\r\x1b[Ksecond\x1b[?20");
    b.live_output(b"26l\x1b[?2026h\r\x1b[Kthird ?2026h\x1b]2;example ?2026l\x07");
    assert!(b.paint_frame(now, true).0.is_some());
    assert_eq!(first_painted_line(&b), "second");
    b.live_output(b"\x1b[?2026l\x1b[?2026h\r\x1b[Kfourth\x1b[?2026h");
    let last = now + Duration::from_millis(800);
    assert_eq!(b.paint_frame(last, true).0, Some(Duration::from_secs(1)));
    assert_eq!(first_painted_line(&b), "third ?2026h");
    b.live_output(b" item");
    b.paint_frame(last + Duration::from_millis(999), true);
    assert_eq!(first_painted_line(&b), "third ?2026h");
    assert_eq!(b.paint_frame(last + Duration::from_secs(1), true).0, None);
    assert_eq!(first_painted_line(&b), "fourth item");
    b.live_output(b" ends\x1b[?2026l");
    assert_eq!(b.paint_frame(last + Duration::from_secs(2), true).0, None);
    assert_eq!(first_painted_line(&b), "fourth item ends");
}

#[test]
fn ordered_paint_keeps_rows_from_an_update_finished_before_the_paint() {
    let mut b = resizing_shell();
    b.live_output(b"\r\x1b[Ktop\x1b[?2026h\x1b[2;1Hop");
    b.live_output(b"en\x1b[?2026l\x1b[?2026h\x1b[3;1H\xce");
    b.live_output(b"\xb1\x1b[?2026l");
    assert_eq!(b.paint_frame(Instant::now(), true).0, None);
    assert_eq!(first_painted_line(&b), "top");
    let cells = |i: usize| &b.frame.rows[&b.frame.order[i]].row.cells;
    assert_eq!(cells(1)[3].codepoint, u32::from('n'));
    assert_eq!(cells(2)[0].codepoint, u32::from('α'));
}

#[test]
fn ordered_paint_an_incomplete_redraw_cannot_publish_the_previous_grids_output() {
    let begin = b"\x1b[?25;02026h";
    for cut in 0..=begin.len() {
        let mut b = resizing_shell();
        let now = Instant::now();
        let old = (b.frame.revision, b.frame.header.as_ref().unwrap().0.background);
        let resized = |cols| InlineApc::Resize { cols, rows: 20, cell_width_px: 8, cell_height_px: 16, owner: None };
        b.resize_for_view((60, 20, 8, 16), true, now);
        b.inline(resized(64), None).unwrap();
        b.live_output(b"\x1b[H\x1b[Kstale\x1b]11;#ab1155\x07");
        b.inline(resized(60), None).unwrap();
        b.live_output(&begin[..cut]);
        b.paint_frame(now, true);
        assert_eq!(first_painted_line(&b), "prompt", "cut {cut} before the suffix");
        b.live_output(&[&begin[cut..], b"\x1b[H\x1b[Kpartial\x1b]11;#197c72\x07"].concat());
        let later = now + Duration::from_millis(200);
        assert!(b.paint_frame(later, true).0.is_some());
        assert_eq!(first_painted_line(&b), "prompt", "cut {cut} inside the redraw");
        assert_eq!(b.frame.order.len(), 24);
        assert_eq!((b.frame.revision, b.frame.header.as_ref().unwrap().0.background), old);
        b.live_output(b" done\x1b[?2026l");
        assert_eq!(b.paint_frame(later, true).0, None);
        assert_eq!(first_painted_line(&b), "partial done");
        assert_eq!(b.frame.order.len(), 20);
        assert_eq!(b.frame.header.as_ref().unwrap().0.background.to_hex(), "#197c72");
    }
}

#[test]
fn ordered_paint_a_completed_redraw_at_the_requested_grid_can_precede_another_one() {
    for first in [b"\x1b[H\x1b[Kready".as_slice(), b"\x1b[?2026h\x1b[H\x1b[Kready\x1b[?2026l"] {
        let mut b = resizing_shell();
        let now = Instant::now();
        b.resize_for_view((60, 20, 8, 16), true, now);
        b.inline(InlineApc::Resize { cols: 60, rows: 20, cell_width_px: 8, cell_height_px: 16, owner: None }, None).unwrap();
        b.live_output(&[first, b"\x1b[?2026h\x1b[H\x1b[Kpartial"].concat());
        assert!(b.paint_frame(now, true).0.is_some());
        assert_eq!(first_painted_line(&b), "ready");
        assert_eq!(b.frame.order.len(), 20);
    }
}

#[test]
fn ordered_paint_resizing_ends_the_hold_once_and_the_next_update_has_its_own_deadline() {
    let now = Instant::now();
    let mut b = resizing_shell();
    let resized = |px| InlineApc::Resize { cols: 80, rows: 24, cell_width_px: px, cell_height_px: 16, owner: None };
    b.inline(resized(8), None).unwrap();
    b.live_output(b"\x1b[?2026h\r\x1b[Kready\x1b]11;#721f53\x07");
    assert_eq!(b.paint_frame(now, true).0, Some(Duration::from_secs(1)));
    assert_eq!(first_painted_line(&b), "prompt");
    b.inline(resized(8), None).unwrap();
    assert!(b.terminal.dec_mode(2026), "a repeated report should not resize the replica");
    b.inline(resized(9), None).unwrap();
    assert!(!b.terminal.dec_mode(2026), "Ghostty ends a hold even for a change in cell pixels alone");
    b.live_output(b"\x1b[?2026h\r\x1b[Knext\x1b]11;#197c72\x07");
    let later = now + Duration::from_millis(900);
    assert_eq!(b.paint_frame(later, true).0, Some(Duration::from_secs(1)));
    assert_eq!(first_painted_line(&b), "ready");
    assert_eq!(b.frame.header.as_ref().unwrap().0.background.to_hex(), "#721f53");
    b.live_output(b"\x1b[?2026l");
    assert_eq!(b.paint_frame(later, true).0, None);
    assert_eq!(first_painted_line(&b), "next");
    assert_eq!(b.frame.header.as_ref().unwrap().0.background.to_hex(), "#197c72");
}

#[test]
fn ordered_paint_applies_host_metadata_and_trailing_text_in_byte_order() {
    let record = |body: &str| format!("\x1b_rex1;99;{body}\x1b\\");
    let size = |owner| record(&format!(r#"{{"type":"resize","cols":58,"rows":12,"cell_width_px":9,"cell_height_px":17,"owner":"{owner}"}}"#));
    let theme = record(r##"{"type":"theme","foreground":"#123456","background":"#f5f4e6","cursor":"#c63d35","palette":["3=#765432","245=#455566"],"scheme":"light"}"##);
    let exit = record(r#"{"type":"child_exited","exit_code":17}"#);
    let stream = format!("α{}β{}{}γ{exit}δ{exit}", size("other"), size("self"), theme);
    for width in [1, 7, stream.len()] {
        let mut b = BlockRuntime::new(58, 12, &TerminalTheme::default());
        b.input_ready = true;
        let mut apc = InlineApcDemuxer::new(99);
        let mut notices = Vec::new();
        let mut owners = Vec::new();
        let mut controls = 0;
        for chunk in stream.as_bytes().chunks(width) {
            for item in apc.try_push(chunk).unwrap() {
                match item {
                    DemuxItem::Vt(bytes) => b.live_output(&bytes),
                    DemuxItem::Apc(a) => {
                        if let InlineApc::Theme { scheme, .. } = &a {
                            assert_eq!(scheme.as_deref(), Some("light"));
                        }
                        notices.extend(b.inline(a, Some("self")).unwrap());
                        match controls {
                            0 | 1 => owners.push(b.other_size_owner),
                            2 => assert_eq!(themes::to_rex_theme_args(&b.current_theme).4, "light"),
                            3 => {
                                assert!(b.ended && !b.input_ready);
                                assert_eq!(b.terminal.viewport_row_text(0), "αβγ");
                            }
                            _ => {}
                        }
                        controls += 1;
                    }
                }
            }
        }
        assert!(apc.finish().unwrap().is_empty());
        assert_eq!(controls, 5);
        assert_eq!(owners, [true, false]);
        assert_eq!(notices, [InlineApc::ChildExited { exit_code: 17 }]);
        assert_eq!(b.size.host, Some((58, 12, 9, 17)));
        assert_eq!(b.paint_frame(Instant::now(), true).0, None);
        assert_eq!(first_painted_line(&b), "αβγδ");
        let colors = &b.frame.header.as_ref().unwrap().0;
        assert_eq!(colors.foreground.to_hex(), "#123456");
        assert_eq!(colors.background.to_hex(), "#f5f4e6");
        assert_eq!(colors.cursor.unwrap().to_hex(), "#c63d35");
        assert_eq!(colors.palette[3].to_hex(), "#765432");
        assert_eq!(colors.palette[245].to_hex(), "#455566");
    }
}

#[test]
fn ordered_paint_keeps_a_scroll_between_synchronized_updates() {
    let mut b = resizing_shell();
    let now = Instant::now();
    b.live_output(b"\x1b[?2026h\x1b[2J\x1b[Hone\r\ntwo\x1b[24;1Htail");
    b.live_output(b"\x1b[?2026l\r\nfoot\x1b[?2026h\x1b[2J\x1b[Hthree\r\nfour");
    assert!(b.paint_frame(now, true).0.is_some());
    assert_eq!(first_painted_line(&b), "two");
    let last = &b.frame.rows[b.frame.order.last().unwrap()].row;
    assert_eq!(last.cells[0].codepoint, u32::from('f'));
    b.live_output(b"\x1b[?2026l\x1b[24;1H\r\n");
    assert_eq!(b.paint_frame(now, true).0, None);
    assert_eq!(first_painted_line(&b), "four");
}

#[test]
fn ordered_paint_leaves_empty_reads_and_printed_mode_names_alone() {
    let mut b = resizing_shell();
    let now = Instant::now();
    let revision = b.terminal.revision();
    b.live_output(b"");
    assert_eq!(b.terminal.revision(), revision);
    b.live_output(b"\r\x1b[K?2026h \x1b]2;heading ?2026h\x07");
    b.live_output(b"h");
    assert_eq!(b.staged, StagedFrame::None);
    assert_eq!(b.paint_frame(now, true).0, None);
    assert_eq!(first_painted_line(&b), "?2026h h");
}

#[test]
fn ordered_paint_starts_a_fresh_budget_for_the_next_sync_update() {
    let mut b = resizing_shell();
    let now = Instant::now();
    b.live_output(b"\x1b[?2026h\x1b[2J\x1b[Hready\x1b[?20");
    assert_eq!(b.held(now, true), Some(Duration::from_secs(1)));
    b.live_output(b"26l\x1b[?2026h\x1b[2J\x1b[Hpartial");
    let next = now + Duration::from_millis(900);
    assert_eq!(b.held(next, true), Some(Duration::from_secs(1)));
    b.live_output(b"\x1b[?2026h");
    assert_eq!(b.held(next + Duration::from_millis(999), true), Some(Duration::from_millis(1)));
    assert_eq!(b.held(next + Duration::from_secs(1), true), None);
    b.live_output(b" two\x1b[?2026l");
    assert_eq!(b.held(next + Duration::from_secs(2), true), None);
}

#[test]
fn ordered_paint_does_not_carry_a_deadline_into_a_replacement_snapshot() {
    let mut b = resizing_shell();
    let now = Instant::now();
    b.live_output(b"\x1b[?2026hprevious");
    assert_eq!(b.held(now, true), Some(Duration::from_secs(1)));
    let owner = b.frame.owner;
    let mut fresh = GhosttyTerminal::new(64, 15).unwrap();
    fresh.vt_write(b"\x1b[?2026hfresh");
    b.restore_terminal(fresh).unwrap();
    assert_ne!(owner, b.frame.owner);
    assert!(b.frame.header.is_none());
    assert_eq!(b.held(now + Duration::from_secs(2), true), Some(Duration::from_secs(1)));
    b.live_output(b"\x1b[?2026l");
    assert_eq!(b.held(now + Duration::from_secs(2), true), None);
}

#[test]
fn an_unsent_split_width_cannot_clip_output_at_the_live_pty_width() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (control, mut requests) = hub.test_requests_at(Some(75)).await;
        let key = files::install_test_pane(&hub, control);
        let block = hub.state.lock().unwrap().blocks[&key].clone();
        block.lock().unwrap().data_connected = true;
        let timeout = Duration::from_secs(5);
        let resize = |cols| InlineApc::Resize { cols, rows: 24, cell_width_px: 8, cell_height_px: 16, owner: None };
        hub.resize_block(&key, 80, 24, 8, 16);
        let (first, release) = tokio::time::timeout(timeout, requests.recv()).await.unwrap().unwrap();
        assert_eq!(first["method"], "com.superlogical.terminal.resize");
        assert_eq!(first["payload"]["args"]["columns"], 80);
        {
            let mut pane = block.lock().unwrap();
            pane.inline(resize(80), None).unwrap();
            pane.live_output(b"\x1b[?1049h\x1b[Heditor");
            pane.paint_frame(Instant::now(), false);
            assert_eq!(first_painted_line(&pane), "editor");
        }

        // The stream is already at 80 columns, but the control reply is
        // delayed. A drag to 60 and back leaves the program at 80 throughout.
        hub.resize_block(&key, 60, 24, 8, 16);
        block.lock().unwrap().live_output(b"\x1b[?2026h\x1b[1;76Hright\x1b[?2026l");
        hub.resize_block(&key, 80, 24, 8, 16);
        {
            let mut pane = block.lock().unwrap();
            assert_eq!(pane.size.asking, Some((80, 24, 8, 16)));
            assert_eq!(pane.size.wanted, pane.size.asking);
            pane.paint_frame(Instant::now() + RESIZE_GRACE, false);
            assert_eq!(first_painted_line(&pane).replace('\0', " "), format!("editor{}right", " ".repeat(69)));
        }
        // The next lasting width must still make it through the same queue.
        hub.resize_block(&key, 68, 24, 8, 16);
        release.send(json!({})).unwrap();
        let (last, reply) = tokio::time::timeout(timeout, requests.recv()).await.unwrap().unwrap();
        assert_eq!(last["payload"]["args"]["columns"], 68);
        let mut pane = block.lock().unwrap();
        pane.inline(resize(68), None).unwrap();
        pane.live_output(b"\x1b[H\x1b[2Keditor\x1b[1;64Hright");
        pane.paint_frame(Instant::now(), false);
        assert_eq!(first_painted_line(&pane).replace('\0', " "), format!("editor{}right", " ".repeat(57)));
        drop(pane);
        reply.send(json!({})).unwrap();
    });
}

#[test]
fn an_accepted_queued_grid_repaints_once_even_if_the_shell_stays_quiet() {
    let (tell, mut notices) = tokio::sync::mpsc::unbounded_channel();
    let hub = RexHub::test_offline(move |notice| {
        if let HubNotice::BlockOutput(key) = notice {
            let _ = tell.send(key);
        }
    });
    hub.rt.block_on(async {
        let (ctrl, mut requests) = hub.test_requests_at(Some(75)).await;
        let key = files::install_test_pane(&hub, ctrl);
        let block = hub.state.lock().unwrap().blocks[&key].clone();
        block.lock().unwrap().data_connected = true;
        let wait = Duration::from_secs(5);
        let target = (66, 20, 8, 16);
        hub.resize_block(&key, 80, 24, 8, 16);
        let (_, first) = tokio::time::timeout(wait, requests.recv()).await.unwrap().unwrap();
        assert!(!hub.resize_block(&key, 66, 20, 8, 16));
        assert!(!block.lock().unwrap().needs_view_resize(target));
        first.send(json!({})).unwrap();
        let (last, accept) = tokio::time::timeout(wait, requests.recv()).await.unwrap().unwrap();
        assert_eq!(last["payload"]["args"]["columns"], 66);
        assert_eq!(last["payload"]["args"]["rows"], 20);
        accept.send(json!({})).unwrap();
        assert_eq!(tokio::time::timeout(wait, notices.recv()).await.unwrap().unwrap(), key);
        assert!(block.lock().unwrap().needs_view_resize(target));
        assert!(hub.resize_block(&key, 66, 20, 8, 16));
        let pane = block.lock().unwrap();
        assert!(!pane.needs_view_resize(target));
        assert!(!pane.size.asker);
        assert_eq!(pane.terminal.size(), (66, 20));
        assert!(notices.try_recv().is_err() && requests.try_recv().is_err());
    });
}

#[test]
fn another_clients_claim_retires_an_unsent_width_without_reflow() {
    let mut b = resizing_shell();
    let now = Instant::now();
    let initial = (80, 24, 8, 16);
    let small = (60, 24, 8, 16);
    b.resize_for_view(initial, true, now);
    b.size.asker = true;
    assert_eq!(b.size.next(), Some(initial));
    b.live_output(b"\x1b[?1049h\x1b[1;76Hright");
    assert!(!b.resize_for_view(small, true, now));
    assert!(!b.needs_view_resize(small));
    b.owner_said(5, Some("other"), Some("me"));
    assert_eq!(b.size_answered(initial, SizeAnswer::Given), SizeStep::Done);
    assert!(!b.needs_view_resize(small));
    b.paint_frame(now + RESIZE_GRACE, true);
    assert_eq!(b.terminal.size(), (80, 24));
    assert!(first_painted_line(&b).ends_with("right"));
    b.owner_said(6, Some("me"), Some("me"));
    assert!(b.needs_view_resize(small));
    assert!(b.resize_for_view(small, true, now + RESIZE_GRACE));
    assert_eq!(b.size.next(), Some(small));
}

#[test]
fn returning_to_the_same_grid_does_not_request_another_resize() {
    let mut block = resizing_shell();
    let now = Instant::now();
    let want = (80, 24, 8, 16);
    block.resize_for_view(want, true, now);
    assert_eq!(block.size.next(), Some(want));
    assert_eq!(block.size_answered(want, SizeAnswer::Given), SizeStep::Done);
    for _ in 0..3 {
        assert!(!block.size.needs_ask(want));
        assert!(!block.resize_for_view(want, true, now));
        assert_eq!(block.size.next(), None);
        assert_eq!(block.held(now, true), None);
    }
    assert!(block.size.needs_ask((80, 24, 16, 32)));
}

#[test]
fn smooth_resize_waits_for_output_at_the_requested_grid_in_stream_order() {
    let mut block = resizing_shell();
    let now = Instant::now();
    let want = (60, 20, 8, 16);
    let resized = |cols| InlineApc::Resize { cols, rows: 20, cell_width_px: 8, cell_height_px: 16, owner: None };
    assert!(block.resize_for_view(want, true, now));
    assert_eq!(block.size.next(), Some(want));
    block.size_answered(want, SizeAnswer::Given);
    block.live_output(b"old grid");
    assert_eq!(block.held(now, true), Some(RESIZE_GRACE));
    block.inline(resized(64), None).unwrap();
    block.live_output(b"intermediate grid");
    assert_eq!(block.held(now, true), Some(RESIZE_GRACE));
    block.inline(resized(60), None).unwrap();
    block.live_output(b"");
    assert_eq!(block.held(now, true), Some(RESIZE_GRACE));
    block.live_output(b"\x1b[?2026hpart");
    assert_eq!(block.held(now, true), Some(Duration::from_secs(1)));
    block.live_output(b"done\x1b[?2026l");
    assert_eq!(block.held(now, true), None);
}

#[test]
fn smooth_resize_bounds_silent_shells_and_cancels_on_disable_or_takeover() {
    let mut block = resizing_shell();
    let now = Instant::now();
    assert!(block.resize_for_view((65, 20, 8, 16), false, now));
    assert_eq!(block.held(now, true), None);
    assert!(block.resize_for_view((64, 20, 8, 16), true, now));
    assert!(block.resize_for_view((63, 20, 8, 16), true, now + RESIZE_GRACE / 2));
    assert_eq!(block.held(now + RESIZE_GRACE, true), None);
    assert!(block.resize_for_view((62, 20, 8, 16), true, now));
    assert_eq!(block.held(now, false), None);
    assert_eq!(block.held(now, true), None);
    assert!(block.resize_for_view((61, 20, 8, 16), true, now));
    block.other_size_owner = true;
    assert_eq!(block.held(now, true), None);
}

#[test]
fn a_shorter_find_grid_keeps_a_real_hit_through_the_first_viewport_refresh() {
    let mut b = BlockRuntime::new(114, 40, &TerminalTheme::default());
    b.resize(114, 40, 7, 15).unwrap();
    b.terminal.vt_write(b"jadeoslo\r\n");
    b.terminal.vt_write(&b"sample\r\n".repeat(320));
    b.terminal.vt_write(b"jadepune\r\n  box-box peach\r\na_a_a_a_a\r\nf(o)z\r\n\r\nzulu\r\nlima\r\nready");
    b.set_find_query(Some("jade")).unwrap();
    while !b.find_step(b.find_generation).unwrap() {}
    let hit = |b: &BlockRuntime, index: usize| {
        let visible = b.search.viewport_matches(&b.terminal);
        assert_eq!(b.search.total_matches(), 2);
        assert_eq!(b.search.selected_index(), Some(index));
        let row = visible.iter().find(|m| m.selected).expect("the current hit must be highlighted").start_row;
        assert_eq!(b.terminal.viewport_row_text(row).trim_end(), ["jadepune", "jadeoslo"][index]);
    };
    hit(&b, 0);
    assert!(b.resize(114, 38, 7, 15).unwrap());
    hit(&b, 0);
    b.live_output(b"\r\x1b[Kready");
    hit(&b, 0);
    assert!(b.search.select_next().unwrap());
    hit(&b, 1);
    assert!(!b.resize(114, 38, 7, 15).unwrap());
    hit(&b, 1);
    assert!(b.resize(114, 38, 14, 30).unwrap());
    hit(&b, 1);
    b.set_find_query(None).unwrap();
    assert!(b.resize(114, 40, 7, 15).unwrap());
    assert_eq!(b.search.selected_index(), None);
}

#[test]
fn changed_queries_cancel_pending_search_and_rejected_resizes_keep_geometry() {
    let mut block = BlockRuntime::new(80, 24, &TerminalTheme::default());
    block.terminal.vt_write(b"apple berry");
    block.set_find_query(Some("apple")).unwrap();
    let stale = block.find_generation;
    block.set_find_query(Some("berry")).unwrap();
    assert!(block.find_step(stale).unwrap());
    assert!(block.finding);
    while !block.find_step(block.find_generation).unwrap() {}
    assert_eq!(block.search.total_matches(), 1);
    assert!(block.resize(60, 22, 8, 16).unwrap());
    assert!(!block.resize(60, 22, 8, 16).unwrap());
    assert!(block.resize(60, 22, 12, 24).unwrap());
    assert!(block.resize(0, 22, 12, 24).is_err());
    assert_eq!(block.geometry, Some((60, 22, 12, 24)));
}
#[test]
fn find_stays_bound_to_the_restored_terminal() {
    let mut block = BlockRuntime::new(60, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    block.terminal.vt_write(b"needle on the old screen");
    block.set_find_query(Some("needle")).unwrap();
    block.search.run().unwrap();
    assert_eq!(block.search.total_matches(), 1);
    let mut terminal = GhosttyTerminal::new(60, 12).unwrap();
    terminal.vt_write(b"needle needle on the replacement screen");
    let snapshot = terminal.encode_snapshot().unwrap();
    let restored = try_decode_snapshot_prefix(&snapshot, true, None).unwrap().unwrap();
    block.restore_terminal(restored.terminal).unwrap();
    while !block.find_step(block.find_generation).unwrap() {}
    assert_eq!(block.search.total_matches(), 2);
    block.set_find_query(Some("replacement")).unwrap();
    block.search.run().unwrap();
    assert_eq!(block.search.total_matches(), 1);
}

#[test]
fn what_was_let_go_of_is_kept_over_an_upgrade_and_what_was_kept_before_still_reads() {
    // (What Rex kept before there was a Disconnect has no such list.)
    let before: crate::ui::SavedAppState = serde_json::from_str(r#"{"workspaces":[]}"#).unwrap();
    assert!(before.let_go.is_empty() && before.forwards.is_empty() && before.listeners.is_empty());
    let forward = SavedForward {
        host_key: "host-1".into(),
        session_id: "s".into(),
        block_id: "b".into(),
        remote_host: "localhost".into(),
        remote_port: 5173,
        local_port: 5173,
        made: crate::forwards::Made::Agent,
        kept: true,
    };
    let kept = serde_json::to_string(&crate::ui::SavedAppState {
        workspaces: Vec::new(),
        let_go: vec!["host-1".into()],
        help: Vec::new(),
        forwards: vec![forward.clone()],
        listeners: Vec::new(),
        cached_host_screens: Vec::new(),
    })
    .unwrap();
    let read = serde_json::from_str::<crate::ui::SavedAppState>(&kept).unwrap();
    assert_eq!(read.let_go, ["host-1"]);
    assert_eq!(read.forwards, [forward]);
}

#[test]
fn a_network_that_came_back_connects_only_what_was_being_connected() {
    assert!(wanted_back(&HostConnState::Reconnecting { attempt: 3, last_error: "closed".into() }));
    assert!(wanted_back(&HostConnState::Error("no route".into())));
    // (Let go of by the person, or never connected: left so.)
    assert!(!wanted_back(&HostConnState::Disconnected));
    assert!(!wanted_back(&HostConnState::Connected) && !wanted_back(&HostConnState::Connecting));
}

#[test]
fn a_host_given_no_name_goes_by_the_host_in_its_address() {
    assert_eq!(host_name_from("ssh://you@build.example"), "build");
    assert_eq!(host_name_from("ssh://deploy@staging.example:2222/"), "staging");
    assert_eq!(host_name_from("nas.ts.net"), "nas");
    assert_eq!(host_name_from("localhost"), "localhost");
    assert_eq!(host_name_from("you@10.0.0.7:22"), "10.0.0.7");
    assert_eq!(host_name_from("ssh://[fd7a::1]:22"), "fd7a::1");
    // Nothing to take a host from: the address as typed.
    assert_eq!(host_name_from("  "), "");
    assert_eq!(host_name_from("ssh://"), "ssh://");
}

#[test]
fn an_unnamed_tab_goes_by_its_folder_or_at_home_by_its_program() {
    // A title its program gave.
    assert_eq!(tab_title("vim README.md", "shell", Some("vim"), "/home/you/src", Some("/home/you")), "vim README.md");
    // None: nothing, where the folder's name will do (`tab_names`
    // takes that)…
    assert_eq!(tab_title("shell", "shell", Some("bash"), "/home/you/src/olo", Some("/home/you")), "");
    assert_eq!(tab_names(&[(None, "", "/home/you/src/olo")]), ["olo"]);
    // …and the program where the folder is home, or isn't known.
    assert_eq!(tab_title("shell", "shell", Some("bash"), "/home/you/", Some("/home/you")), "bash");
    assert_eq!(tab_title("", "", Some("zsh"), "", None), "zsh");
    // No program known either: the pane's own label.
    assert_eq!(tab_title("shell", "shell", None, "", None), "shell");
    // Three shells at home are told apart by their place.
    assert_eq!(tab_names(&[(None, "bash", "/home/you"), (None, "bash", "/home/you"), (None, "bash", "/home/you")]), ["bash", "bash 2", "bash 3"]);
}

#[test]
fn a_pane_is_called_by_its_programs_title_or_its_program_and_folder() {
    // A title the program gave: that.
    assert_eq!(pane_title("vim README.md", "shell", Some("vim"), "~/src/olo"), "vim README.md");
    // None (the title is the pane's own label still, or empty): the
    // program running now, and where.
    assert_eq!(pane_title("shell", "shell", Some("bash"), "~/src/olo"), "bash — ~/src/olo");
    assert_eq!(pane_title("", "", Some("cargo"), "/srv/www"), "cargo — /srv/www");
    // No folder known: the program; no program: the label, or Shell.
    assert_eq!(pane_title("shell", "shell", Some("zsh"), ""), "zsh");
    assert_eq!(pane_title("shell", "shell", None, "~"), "shell — ~");
    assert_eq!(pane_title("", "", None, ""), "Shell");
    // Under home, from the tilde; another's home that begins as ours
    // does is not ours; a far host's folders as they are.
    assert_eq!(folder_said("/home/you", Some("/home/you")), "~");
    assert_eq!(folder_said("/home/you/src/olo", Some("/home/you/")), "~/src/olo");
    assert_eq!(folder_said("/home/young/src", Some("/home/you")), "/home/young/src");
    assert_eq!(folder_said("/srv/www", None), "/srv/www");
    assert_eq!(folder_said("", Some("/home/you")), "");
}

#[test]
fn a_shells_prompt_is_not_a_question_for_a_password() {
    // sudo, ssh, read -s: nothing shown, the terminal collecting a line.
    assert!(asks_for_secret(false, true));
    // A shell's line editor (bash, zsh, fish) at its prompt: nothing
    // echoed by the terminal, but read key by key.
    assert!(!asks_for_secret(false, false));
    // A program reading a line the ordinary way, and a full-screen one.
    assert!(!asks_for_secret(true, true));
    assert!(!asks_for_secret(true, false));
}

#[test]
fn a_moved_tab_is_put_before_the_one_that_follows_it_there() {
    let ids: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
    // The first to the third place: before the fourth.
    assert_eq!(moved_before(&ids, 0, 2), Some(Some("d".into())));
    // The last to the first place: before the first.
    assert_eq!(moved_before(&ids, 3, 0), Some(Some("a".into())));
    // One to the right: before what was two on; to the end: before none.
    assert_eq!(moved_before(&ids, 1, 2), Some(Some("d".into())));
    assert_eq!(moved_before(&ids, 1, 3), Some(None));
    // One to the left.
    assert_eq!(moved_before(&ids, 2, 1), Some(Some("b".into())));
    // Nowhere, or nothing there: nothing asked.
    assert_eq!(moved_before(&ids, 2, 2), None);
    assert_eq!(moved_before(&ids, 4, 0), None);
    assert_eq!(moved_before(&ids, 0, 4), None);
}

#[test]
fn a_codex_clock_quoted_in_a_draft_cannot_start_a_turn() {
    use olo_agent_screen::{Agent, approvable_for, field_empty_drawn};

    let mut pane = BlockRuntime::new(80, 12, &TerminalTheme::default());
    pane.process = Some(demo_process("codex"));
    let rule = "─".repeat(76);
    let clock = "• Working (12s • esc to interrupt)";
    for (above, expected) in [(clock, AgentActivity::Working), ("• Worked for 12s", AgentActivity::Idle)] {
        let screen = format!("\x1b[2J\x1b[6;1H{above}\r\n{rule}\r\n› Explain this line from the terminal\r\n  {clock}\r\n{rule}\r\n  GPT-5.5 default · /work\r\n  ← for agents · ? for shortcuts");
        pane.terminal.vt_write(screen.as_bytes());
        let text = pane.screen_bottom(12);
        assert!(!field_empty_drawn(Agent::Codex, &text, &text));
        assert!(approvable_for(Agent::Codex, &text).is_none());
        assert_eq!(pane.recompute_activity(), expected);
    }
}

/// The server's word that a pane works is believed until the agent's
/// own screen says its turn is over: Claude Code goes on reporting
/// work while a shell it started still runs (its screen as it drew
/// it, 2026-11-26: "1 shell" in its footer, no "esc to interrupt").
#[test]
fn a_turn_that_is_over_is_not_work_whatever_the_server_says() {
    let working = || vec![ProgramStatusRecord { state: "working".into(), ..Default::default() }];
    let rule = "─".repeat(96);
    let mut b = BlockRuntime::new(100, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    b.program_statuses = working();
    // In a turn: its footer says so.
    b.terminal.vt_write(format!("Claude Code\r\n✢ Fermenting… (37s)\r\n{rule}\r\n❯ \r\n{rule}\r\n  ⏵⏵ auto mode on · 1 shell · esc to interrupt").as_bytes());
    assert_eq!(b.recompute_activity(), AgentActivity::Working);
    // Its turn over, the shell still running: at its prompt, nothing saying a turn is on.
    let mut b = BlockRuntime::new(100, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    b.program_statuses = working();
    b.terminal.vt_write(format!("Claude Code\r\n● QUESTION: is this seen?\r\n✻ Cooked for 9s · 1 shell still running\r\n{rule}\r\n❯ \r\n{rule}\r\n  ⏵⏵ auto mode on · 1 shell · ← 1 agent").as_bytes());
    assert_eq!(b.recompute_activity(), AgentActivity::Idle);
    // A program whose screen isn't read (no agent of ours): the server's word stands.
    let mut b = BlockRuntime::new(100, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    b.program_statuses = working();
    b.terminal.vt_write(b"make: building\r\n$ ");
    assert_eq!(b.recompute_activity(), AgentActivity::Working);
    // What the server says that isn't work is the server's to say.
    let mut b = BlockRuntime::new(100, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    b.program_statuses = vec![ProgramStatusRecord { state: "done".into(), ..Default::default() }];
    assert_eq!(b.recompute_activity(), AgentActivity::Done);

    // Codex shows a prompt while it streams its answer. Its working
    // report still applies when the clock has scrolled out of view.
    let mut b = BlockRuntime::new(100, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    b.program_statuses = working();
    b.terminal.vt_write("OpenAI Codex\r\n› Ask Codex to do anything\r\n\r\n  GPT-6.2-Astra max · /work · Context 52% left".as_bytes());
    assert_eq!(b.recompute_activity(), AgentActivity::Working);
}

#[test]
fn a_codex_clock_above_a_long_queue_keeps_the_pane_working() {
    let mut pane = BlockRuntime::new(90, 60, &TerminalTheme::default());
    pane.process = Some(demo_process("codex"));
    let queue = "    with another line\r\n".repeat(33);
    let rule = "─".repeat(68);
    for (clock, expected) in
        [("• Working (12s • esc to interrupt)", AgentActivity::Working), ("• Working (12s • esc to inter\r\n  rupt)", AgentActivity::Working), ("• The result", AgentActivity::Idle)]
    {
        let screen = format!(
            "\x1b[2J\x1b[19;1H{clock}\r\n• Messages to be submitted after next tool call\r\n  ↳ Check this\r\n{queue}{rule}\r\n› Ask Codex to do anything\r\n{rule}\r\n  model high · Amber\r\n  ← for agents · ? for shortcuts"
        );
        pane.terminal.vt_write(screen.as_bytes());
        assert_eq!(pane.recompute_activity(), expected);
    }
}

const CODEX_EDIT: &str = "  Would you like to make the following edits?\r\n\r\n  Destination: /work/gallery/lanterns/evening-in-the-orchard/notes.txt\r\n  Destination: /work/second/check.txt\r\n\r\n› 1. Yes, proceed (y)\r\n  2. No (esc)\r\n\r\n  Press enter to confirm or esc to cancel\r\n";

#[test]
fn resizing_a_codex_edit_preserves_the_timer_when_only_its_destination_wraps() {
    let mut pane = BlockRuntime::new(96, 24, &TerminalTheme::default());
    pane.process = Some(demo_process("codex"));
    let help = Help { auto_approve: true, ..Help::default() };
    let start = Instant::now();
    let after = Duration::from_secs(30);
    let page = "  Would you like to make the following edits?\r\n\r\n  Description: Apply proposed file edits\r\n  Destination: /work/gallery/lanterns/evening-in-the-orchard/notes.txt\r\n\r\n› 1. Yes, proceed (y)\r\n  2. No (esc)\r\n\r\n  Press enter to confirm or esc to cancel\r\n";
    let remaining = |pane: &mut BlockRuntime, elapsed| {
        let now = start + Duration::from_secs(elapsed);
        let (agent, screen) = pane.agent_screen();
        pane.watch.looked(agent, &screen, &help, after, now);
        pane.watch.counting(now).map(|(_, left)| left.as_secs())
    };
    pane.terminal.vt_write(page.as_bytes());
    assert_eq!(remaining(&mut pane, 0), Some(30));
    pane.resize(80, 24, 8, 16).unwrap();
    assert_eq!(remaining(&mut pane, 5), Some(25), "all lines still fit");
    // The program wrote nothing. Only the destination is wider than the new grid.
    pane.resize(56, 24, 8, 16).unwrap();
    assert_eq!(remaining(&mut pane, 15), Some(15), "the same destination reflowed");
    for (elapsed, change) in [(20, "orc\r\nhard"), (25, "orc hard"), (30, "gardens")] {
        pane.terminal.vt_write(format!("\x1b[2J\x1b[H{}", page.replace("orchard", change)).as_bytes());
        assert_eq!(remaining(&mut pane, elapsed), Some(30), "a different path containing {change:?}");
    }
}

#[test]
fn a_reflowed_codex_edit_still_needs_the_same_files_at_the_final_check() {
    let hub = RexHub::test_offline(|_| {});
    let page = CODEX_EDIT;
    for (case, revision, reply, expected) in [
        ("same", 37, page.to_owned(), true),
        ("folder", 37, page.replace("orchard", "gardens"), false),
        ("literal", 37, page.replace("orchard", "orc\r\nhard"), false),
        ("space", 37, page.replace("orchard", "orc hard"), false),
        ("second", 37, page.replace("second", "third"), false),
        ("old-same", 31, page.to_owned(), true),
        ("old-folder", 31, page.replace("orchard", "gardens"), false),
        ("old-space", 31, page.replace("orchard", "orc hard"), false),
        ("old-list", 31, page.replace("2. No", "2. No, cancel"), false),
        ("old-mark", 31, page.replace("› 1.", "  1.").replace("  2.", "› 2."), false),
        ("late-file", 31, page.to_owned(), false),
        ("late-mark", 31, page.to_owned(), false),
        ("late-input", 31, page.to_owned(), false),
        ("old-second", 31, page.replace("second", "third"), false),
        ("old-line", 31, page.replace("orchard", "o\r\nrchard"), false),
    ] {
        hub.rt.block_on(async {
            let (ctrl, mut wire) = hub.test_requests_at(Some(revision)).await;
            let key = approval_pane(&hub, case, ctrl.clone());
            let block = hub.state.lock().unwrap().blocks[&key].clone();
            {
                let mut pane = block.lock().unwrap();
                pane.process = Some(demo_process("codex"));
                pane.resize(96, 24, 8, 16).unwrap();
                pane.terminal.vt_write(format!("\x1b[2J\x1b[H{page}").as_bytes());
            }
            hub.inner.agent_look(&key);
            let deadline = {
                let mut pane = block.lock().unwrap();
                let due = pane.watch.pending.as_ref().unwrap().due;
                pane.resize(56, 24, 8, 16).unwrap();
                due
            };
            hub.inner.agent_look(&key);
            let (owner, pid, epoch) = {
                let mut pane = block.lock().unwrap();
                let pending = pane.watch.pending.as_mut().unwrap();
                assert_eq!(pending.due, deadline, "{case}");
                pending.due = Instant::now();
                (pane.frame.owner, pane.agent_pid(), pane.input_epoch)
            };
            let mut remote = BlockRuntime::new(56, 24, &TerminalTheme::default());
            remote.terminal.vt_write(reply.as_bytes());
            if case == "literal" {
                assert_eq!(block.lock().unwrap().screen_bottom(24), remote.screen_bottom(24), "the same physical rows");
            }
            let mut wrote = false;
            let server = async {
                let (request, answer) = wire.recv().await.unwrap();
                assert_eq!(request["method"], "com.superlogical.terminal.format");
                let args = &request["payload"]["args"];
                let join = args["unwrap"] == true && args["area"]["from"]["tag"] == "active";
                let content = remote.terminal.format(olo_rex_vt::FormatKind::Plain, join, true).unwrap();
                match case {
                    "late-file" => block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{}", page.replace("second", "third")).as_bytes()),
                    "late-mark" => block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{}", page.replace("› 1.", "  1.").replace("  2.", "› 2.")).as_bytes()),
                    "late-input" => hub.typed(&key),
                    _ => {}
                }
                answer.send(json!({"content":content})).unwrap();
                if let Some((send, answer)) = wire.recv().await {
                    assert_eq!(send["method"], "com.superlogical.terminal.write");
                    assert_eq!(send["payload"]["args"]["data"], "\r");
                    wrote = true;
                    answer.send(json!({})).unwrap();
                }
                std::future::pending::<()>().await;
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::select! { _ = hub.inner.agent_send(&key, &block, &ctrl, owner, pid, epoch) => (), _ = server => unreachable!() }
            })
            .await
            .expect("the final screen check stalled");
            assert_eq!(wrote, expected, "{case}");
            if case == "old-list" {
                hub.inner.agent_look(&key);
                assert!(block.lock().unwrap().watch.counting(Instant::now()).is_none());
                block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{}", page.replace("second", "third")).as_bytes());
                hub.inner.agent_look(&key);
                assert!(block.lock().unwrap().watch.counting(Instant::now()).is_some(), "a new request kept the old menu's Stop");
            }
            HELP.lock().unwrap().remove(&key);
        });
    }
}

fn approval_pane(hub: &RexHub, host: &str, ctrl: ControlClient) -> BlockKey {
    let key = BlockKey { host_key: host.into(), session_id: "s".into(), block_id: "b".into() };
    let mut live = HostRuntime::test_connected(host, HashMap::new());
    live.control = Some(ctrl);
    let mut pane = BlockRuntime::new(90, 10, &TerminalTheme::default());
    pane.data_connected = true;
    pane.input_ready = true;
    pane.terminal.vt_write("Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n".as_bytes());
    let mut state = hub.state.lock().unwrap();
    state.hosts.insert(host.into(), live);
    state.blocks.insert(key.clone(), Arc::new(Mutex::new(pane)));
    HELP.lock().unwrap().insert(key.clone(), Help { auto_approve: true, ..Help::default() });
    key
}

// Drive the same countdown the pane draws, without a live Rex server.
mod stop_lifecycle {
    use super::*;

    const QUESTION: &str = "Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n";
    pub(super) const TRUST: &str =
        "Claude Code\r\n Accessing workspace:\r\n /var/tmp/new\r\n Quick safety check: Is this a project you created or one you trust?\r\n ❯ 1. Yes, I trust this folder\r\n   2. No, exit\r\n";
    pub(super) const OTHER: &str = "Claude Code\r\n● Bash(pwd)\r\n Do you want to proceed with pwd?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n";
    const PARTIAL: &str = "Claude Code\r\n● Bash(ls)\r\n Do you want to proceed?\r\n";
    pub(super) const REST: &str = "Claude Code\r\n● Done.\r\n──────────────────────────────\r\n❯ \r\n──────────────────────────────\r\n  ? for shortcuts\r\n";

    struct Pane {
        hub: Arc<RexHub>,
        key: BlockKey,
    }

    impl Drop for Pane {
        fn drop(&mut self) {
            HELP.lock().unwrap().remove(&self.key);
        }
    }

    impl Pane {
        fn new(host: &str) -> Self {
            let hub = RexHub::test_offline(|_| {});
            let (ctrl, _wire) = hub.rt.block_on(hub.test_requests());
            let key = approval_pane(&hub, host, ctrl);
            Self { hub, key }
        }

        fn block(&self) -> Arc<Mutex<BlockRuntime>> {
            self.hub.state.lock().unwrap().blocks[&self.key].clone()
        }

        fn redraw(&self, screen: &str) -> bool {
            let pane = self.block();
            pane.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{screen}").as_bytes());
            self.hub.inner.agent_look(&self.key);
            let block = pane.lock().unwrap();
            block.watch.counting(Instant::now()).is_some()
        }

        fn stop(&self) {
            assert!(self.redraw(QUESTION), "the initial question should count down");
            self.hub.stop_auto_approve(&self.key);
            assert!(!self.redraw(QUESTION), "the stopped question started again");
        }

        fn attach(&self, cols: u16) {
            let (ctrl, _wire) = self.hub.rt.block_on(self.hub.test_requests());
            let mut state = self.hub.state.lock().unwrap();
            state.hosts.get_mut(&self.key.host_key).unwrap().control = Some(ctrl);
            let mut pane = BlockRuntime::new(cols, 10, &TerminalTheme::default());
            pane.input_ready = true;
            pane.data_connected = true;
            state.blocks.insert(self.key.clone(), Arc::new(Mutex::new(pane)));
        }
    }

    #[test]
    fn changed_choices_stop_only_the_request_that_showed_them() {
        let pair = QUESTION.trim_end_matches(" Esc to cancel\r\n");
        let third = format!("{pair}   3. No, cancel\r\n");
        let unfinished = format!("{pair}   3.");
        for (why, changed, redraw) in [
            ("third-row", third.clone(), None),
            ("third-row-in-pieces", third, Some(unfinished.as_str())),
            ("renamed", pair.replace("2. No", "2. No, and block this command"), Some(PARTIAL)),
            ("repeated-label", format!("{pair}   3. No\r\n"), Some("")),
        ] {
            let pane = Pane::new(why);
            assert!(pane.redraw(pair), "a complete Yes and No need no footer");
            assert!(pane.redraw(QUESTION));
            if let Some(part) = redraw {
                pane.redraw(part);
            }
            assert!(!pane.redraw(&changed), "{why} started a second countdown");
            assert!(!pane.redraw(""));
            assert!(!pane.redraw(pair), "repainting the first list must not undo the pause");
            assert!(!pane.redraw(PARTIAL));
            let next = pair.replace("Bash(ls)", "Bash(pwd)");
            assert!(pane.redraw(&next), "a new command deserves its own full countdown");
            assert!(pane.redraw(&next), "an old saved Stop returned on the next frame");
        }
    }

    #[test]
    fn an_extra_answer_between_yes_and_no_pauses_folder_trust() {
        let pane = Pane::new("trust-middle-answer");
        assert!(pane.redraw(TRUST), "the pair needs no footer");
        assert!(pane.redraw(TRUST), "the same answers are still visible");
        let three = TRUST.replace("2. No, exit", "2. Ask me later\r\n   3. No, exit");
        assert!(!pane.redraw(&three), "the old Yes stayed selected but the answers changed");
        assert!(!pane.redraw(TRUST), "redrawing the pair reopened this question");
        assert!(pane.redraw(OTHER), "a different request needs its own countdown");
    }

    #[test]
    fn a_manual_stop_outlasts_a_changed_answer_list() {
        let pane = Pane::new("explicit-before-change");
        pane.stop();
        assert!(!pane.redraw(&QUESTION.replace("2. No", "2. No, cancel")));
        assert!(!pane.redraw(OTHER), "a change to the list weakened an explicit Stop");
        assert!(!pane.redraw(REST));
        assert!(pane.redraw(OTHER));
    }

    #[test]
    fn a_confirmed_return_to_the_input_field_ends_the_previous_stop() {
        let pane = Pane::new("stop-ended");
        pane.stop();
        assert!(!pane.redraw(REST));
        let (_, screen) = pane.block().lock().unwrap().agent_screen();
        assert!(olo_agent_screen::at_prompt(olo_agent_screen::Agent::Claude, &screen));
        assert!(pane.redraw(QUESTION), "a new identical question inherited an ended Stop");
    }

    #[test]
    fn a_partial_repaint_cannot_end_a_stop() {
        let pane = Pane::new("stop-repaint");
        pane.stop();
        for blank in ["", "Claude Code\r\n", PARTIAL] {
            assert!(!pane.redraw(blank));
            assert!(!pane.redraw(QUESTION), "a partial screen ended the Stop");
        }
        assert!(!pane.redraw(&format!("\x1b[?2026h{REST}")));
        assert!(!pane.redraw(&format!("{QUESTION}\x1b[?2026l")), "an unfinished update exposed the old field");
    }

    #[test]
    fn a_disconnected_snapshot_cannot_end_a_stop() {
        let pane = Pane::new("stop-disconnected");
        pane.stop();
        {
            let block = pane.block();
            let mut g = block.lock().unwrap();
            g.input_ready = false;
            g.data_connected = false;
        }
        pane.hub.state.lock().unwrap().hosts.get_mut(&pane.key.host_key).unwrap().control = None;
        assert!(!pane.redraw(REST));
        pane.attach(61);
        assert!(!pane.redraw(QUESTION), "a stale input field cleared the Stop while disconnected");
    }

    #[test]
    fn reloading_a_stop_cannot_rearm_a_different_box_on_the_same_pane() {
        let pane = Pane::new("stop-restored");
        pane.stop();
        let saved = serde_json::to_vec(&pane.hub.help(&pane.key)).unwrap();
        pane.attach(60);
        HELP.lock().unwrap().insert(pane.key.clone(), serde_json::from_slice(&saved).unwrap());
        assert!(!pane.redraw(OTHER), "a different box at restart is not an observed end");
    }

    #[test]
    fn passive_reads_and_another_session_leave_each_countdown_alone() {
        let pane = Pane::new("stop-separate-sessions");
        assert!(pane.redraw(QUESTION));
        pane.attach(90);
        assert!(pane.redraw(QUESTION), "connecting without input stopped the question");
        pane.stop();
        let other = Pane { hub: pane.hub.clone(), key: BlockKey { session_id: "other".into(), ..pane.key.clone() } };
        HELP.lock().unwrap().insert(other.key.clone(), Help { auto_approve: true, ..Help::default() });
        other.attach(90);
        assert!(other.redraw(QUESTION), "a different session inherited the Stop");
        assert!(!pane.redraw(QUESTION), "reading the new session cleared the original Stop");
    }

    #[test]
    fn a_closed_writer_cannot_claim_a_question() {
        let pane = Pane::new("stop-closed-writer");
        assert!(pane.redraw(QUESTION));
        drop(pane.hub.test_terminal_writes(&pane.key.host_key));
        pane.hub.write_input(&pane.key, b"x".to_vec(), None);
        assert!(pane.redraw(QUESTION), "the queue refused the key");
        let mut writes = pane.hub.test_terminal_writes(&pane.key.host_key);
        pane.hub.write_input(&pane.key, b"x".to_vec(), None);
        assert_eq!(writes(), [json!(["s", "b", "x"])]);
        assert!(!pane.redraw(QUESTION), "the queue accepted the key");
    }

    #[test]
    fn a_key_at_the_input_field_does_not_claim_a_later_question() {
        let pane = Pane::new("stop-idle");
        let mut writes = pane.hub.test_terminal_writes(&pane.key.host_key);
        assert!(!pane.redraw(REST));
        pane.hub.write_input(&pane.key, b"x".to_vec(), None);
        assert_eq!(writes(), [json!(["s", "b", "x"])]);
        assert!(pane.redraw(QUESTION));
    }

    #[test]
    fn a_kitty_release_from_the_input_field_does_not_claim_a_new_question() {
        let hub = RexHub::test_offline(|_| {});
        let (ctrl, _wire) = hub.rt.block_on(hub.test_requests());
        let key = approval_pane(&hub, "stop-key-up", ctrl);
        let pane = Pane { hub, key };
        let mut writes = pane.hub.test_terminal_writes(&pane.key.host_key);
        assert!(!pane.redraw(REST));
        pane.block().lock().unwrap().terminal.vt_write(b"\x1b[>11u");
        let press = || pane.hub.send_rex_key(&pane.key, crate::keymap::parse_send_key("ctrl+r").unwrap(), None).unwrap();
        let held = press();
        assert_eq!(writes()[0][2]["action"], "press");
        assert!(pane.redraw(QUESTION));
        held.finish(&pane.hub);
        let up = writes();
        assert_eq!(up.len(), 1);
        assert_eq!(up[0][2]["action"], "release");
        assert_eq!(up[0][2]["text"], "");
        assert!(pane.redraw(QUESTION), "a key pressed earlier claimed the new question");
        let fresh = press();
        assert!(!pane.redraw(QUESTION), "a new press should leave the question to the person");
        fresh.finish(&pane.hub);
        assert!(!pane.redraw(QUESTION));
    }

    #[test]
    fn typing_as_the_choices_appear_leaves_the_question_to_the_person() {
        let pane = Pane::new("stop-before-choices");
        let mut writes = pane.hub.test_terminal_writes(&pane.key.host_key);
        assert!(!pane.redraw(PARTIAL));
        pane.hub.write_input(&pane.key, b"x".to_vec(), None);
        assert_eq!(writes(), [json!(["s", "b", "x"])]);
        assert!(!pane.redraw(QUESTION), "the choices arrived after the person typed");
    }

    #[test]
    fn typing_while_the_question_is_blank_keeps_it_stopped() {
        let pane = Pane::new("typed-during-blank");
        let mut writes = pane.hub.test_terminal_writes(&pane.key.host_key);
        assert!(pane.redraw(QUESTION));
        assert!(!pane.redraw(""));
        pane.hub.write_input(&pane.key, b"x".to_vec(), None);
        assert_eq!(writes(), [json!(["s", "b", "x"])]);
        assert!(!pane.redraw(QUESTION), "the same question restarted after input");
        assert!(!pane.redraw(REST));
        pane.hub.write_input(&pane.key, b"y".to_vec(), None);
        assert_eq!(writes(), [json!(["s", "b", "y"])]);
        assert!(pane.redraw(QUESTION), "typing at the field must leave the next question alone");
    }

    #[test]
    fn a_selection_made_before_the_last_label_survives_a_reconnect() {
        let pane = Pane::new("stop-during-choice");
        let partial = QUESTION.replace(" Esc to cancel", "   3.");
        assert!(!pane.redraw(&partial));
        pane.attach(90);
        assert!(pane.redraw(QUESTION), "connecting did not move the mark");
        assert!(!pane.redraw(&partial));
        assert!(!pane.redraw(&partial.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.")));
        pane.attach(90);
        assert!(!pane.redraw(QUESTION), "reconnecting lost the selection");
        assert!(!pane.redraw(REST));
        assert!(pane.redraw(QUESTION), "the agent returned to its field");
    }

    #[test]
    fn a_different_box_after_a_redraw_is_not_proof_that_the_question_ended() {
        let pane = Pane::new("stop-replaced");
        pane.stop();
        assert!(!pane.redraw(PARTIAL));
        assert!(!pane.redraw(OTHER), "there was no return to the input field");
    }
}

#[test]
fn only_a_permitted_peer_can_pause_the_same_live_question() {
    use crate::subagents::DesktopPolicy;

    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        for case in [
            "disabled",
            "child",
            "wrong-account",
            "false-identity",
            "unattached",
            "lost",
            "wrong-pane",
            "old-question",
            "old-process",
            "replaced",
            "revoked",
            "expired",
            "connected",
            "stop",
            "wrapped-stop",
            "wrapped-connected",
        ] {
            let wrapped = case.starts_with("wrapped-");
            let (ctrl, mut wire) = hub.test_requests_at(Some(if wrapped { 37 } else { 31 })).await;
            let key = approval_pane(&hub, &format!("approval-{case}"), ctrl.clone());
            let block = {
                let mut st = hub.state.lock().unwrap();
                st.settings.host_policies.entry(key.host_key.clone()).or_default().allow_ui_remote_control = case != "disabled";
                let session = serde_json::from_value(json!({
                    "revision":1, "session_id":"s", "label":"Shared",
                    "windows":[{"window_id":"w", "label":"First", "layers":[{"kind":"tiled","layer_id":"l",
                    "blocks":[{"creator_name":"com.superlogical.terminal","block_id":"b"}]}]}]
                }))
                .unwrap();
                st.hosts.get_mut(&key.host_key).unwrap().sessions.insert("s".into(), session);
                st.blocks[&key].clone()
            };
            if wrapped {
                let mut pane = block.lock().unwrap();
                pane.process = Some(demo_process("codex"));
                pane.resize(56, 24, 8, 16).unwrap();
                pane.terminal.vt_write(format!("\x1b[2J\x1b[H{CODEX_EDIT}").as_bytes());
            } else {
                block.lock().unwrap().process = Some(demo_process("claude"));
            }
            hub.inner.agent_look(&key);
            let (pid, question) = {
                let g = block.lock().unwrap();
                (g.agent_pid().unwrap(), g.watch.pending.as_ref().unwrap().key)
            };
            // An earlier desktop sends the key of the physical rows.
            let wire_question = if wrapped {
                let rows = block.lock().unwrap().screen_bottom(24);
                let raw = olo_agent_screen::approvable_for(crate::agent::Agent::Codex, &rows).unwrap().key;
                assert_ne!(raw, question);
                raw
            } else {
                question
            };
            let client = |id: &str, uid: u32, pid: u32| {
                json!({
                    "client_id":id, "connection_state":"connected", "session_ids":["s"],
                    "info":{"kind":"app","name":"Olo Rex","label":"Same desktop"},
                    "principal":{"kind":"peer","transport":"unix","display":"Same user","uid":uid,"pid":pid}
                })
            };
            let ours = client("fixture", 12, 800);
            let mut theirs = client("second", if case == "wrong-account" { 13 } else { 12 }, 801);
            if matches!(case, "stop" | "wrapped-stop") {
                // A terminal with mouse reporting off gets no input on Stop.
                // The peer with the same countdown still needs the notice.
                hub.stop_auto_approve(&key);
                assert_eq!(hub.help(&key).theirs, Some(question));
                tokio::time::timeout(Duration::from_secs(3), async {
                    let (request, reply) = wire.recv().await.unwrap();
                    assert_eq!(request["method"], "client.list");
                    reply.send(json!({"clients":[ours, theirs]})).unwrap();
                    let (request, reply) = wire.recv().await.unwrap();
                    assert_eq!(request["method"], "client.inspect");
                    assert_eq!(request["payload"]["client_id"], "second");
                    reply.send(json!({"client":theirs,"actions":[{"name":"olo.approval.input"}]})).unwrap();
                    let (request, reply) = wire.recv().await.unwrap();
                    assert_eq!(request["method"], "client.perform");
                    let payload = &request["payload"];
                    assert_eq!(payload["client_id"], "second");
                    assert_eq!(payload["action"], "olo.approval.input");
                    assert_eq!(payload["session_id"], "s");
                    assert_eq!(payload["block_id"], "b");
                    assert_eq!(payload["args"], json!({"question":format!("{wire_question:016x}"), "pid":pid}));
                    reply.send(json!({})).unwrap();
                })
                .await
                .expect("Stop did not reach the other desktop");
                HELP.lock().unwrap().remove(&key);
                continue;
            }
            let mut request = json!({
                "call_id":case,"action":"olo.approval.input","session_id":"s","block_id":"b",
                "requester":theirs, "args":{"question":format!("{wire_question:016x}"),"pid":pid}
            });
            match case {
                "wrong-pane" => request["block_id"] = json!("another"),
                "old-question" => request["args"]["question"] = json!(format!("{:016x}", question ^ 1)),
                "old-process" => request["args"]["pid"] = json!(pid + 1),
                "unattached" => theirs["session_ids"] = json!(["other"]),
                "lost" => theirs["connection_state"] = json!("reconnecting"),
                "false-identity" => theirs["principal"]["pid"] = json!(802),
                "expired" => request["timeout_ms"] = json!(100),
                _ => {}
            }
            // Keep this fixture off the host's agents service.
            let policy = (key.host_key.clone(), "b".into(), 801);
            POLICIES_SAID.lock().unwrap().insert(policy.clone(), (Instant::now(), (case == "child").then_some(DesktopPolicy::None)));
            let event = ControlEvent::parse("client_perform_requested", request);
            hub.inner.handle_control_event(&key.host_key, &ctrl, &RexEndpoint::Unix(PathBuf::new()), 1, event).await;
            let serve = async {
                loop {
                    let (call, reply) = wire.recv().await.unwrap();
                    match call["method"].as_str() {
                        Some("client.list") => {
                            if case == "replaced" {
                                block
                                    .lock()
                                    .unwrap()
                                    .terminal
                                    .vt_write("\x1b[2J\x1b[HClaude Code\r\n● Bash(pwd)\r\n Do you want to proceed with pwd?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel\r\n".as_bytes());
                                hub.inner.agent_look(&key);
                            }
                            if case == "revoked" {
                                hub.state.lock().unwrap().settings.host_policies.get_mut(&key.host_key).unwrap().allow_ui_remote_control = false;
                            }
                            if case == "expired" {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                            }
                            reply.send(json!({"clients":[ours,theirs]})).unwrap();
                            if case == "expired" {
                                assert!(tokio::time::timeout(Duration::from_millis(100), wire.recv()).await.is_err());
                                break;
                            }
                        }
                        Some("client.reply") => {
                            assert_eq!(call["payload"]["call_id"], case);
                            reply.send(json!({})).unwrap();
                            break;
                        }
                        _ => panic!("unexpected terminal action in {case}: {call}"),
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(3), serve).await.expect("peer request stalled");
            let stopped = matches!(case, "connected" | "wrapped-connected");
            assert_eq!(hub.help(&key).theirs, stopped.then_some(question), "{case}");
            let g = block.lock().unwrap();
            assert_eq!(g.watch.counting(Instant::now()).is_none(), stopped, "{case}");
            assert_eq!(g.watch.approved, 0);
            drop(g);
            POLICIES_SAID.lock().unwrap().remove(&policy);
            HELP.lock().unwrap().remove(&key);
        }
    });
}

async fn answer_screen(wire: &mut tokio::sync::mpsc::UnboundedReceiver<Exchange>, screen: String) {
    let (request, answer) = wire.recv().await.unwrap();
    assert_eq!(request["method"], "com.superlogical.terminal.format", "the live mark must be checked before Return");
    assert_eq!(request["payload"]["session_id"], "s");
    assert_eq!(request["payload"]["block_id"], "b");
    answer.send(json!({"content":screen})).unwrap();
}

#[test]
fn a_remote_choice_that_has_not_repainted_here_stops_approval() {
    let hub = RexHub::test_offline(|_| {});
    for reason in ["remote-mark", "remote-list", "remote-trust-list", "typed-during-read", "old-choice-in-history", "incomplete-capture"] {
        hub.rt.block_on(async {
            let (ctrl, mut wire) = hub.test_requests().await;
            let key = approval_pane(&hub, reason, ctrl.clone());
            let block = hub.state.lock().unwrap().blocks[&key].clone();
            if reason == "remote-trust-list" {
                block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{}", stop_lifecycle::TRUST).as_bytes());
            }
            hub.inner.agent_look(&key);
            let (owner, screen, epoch) = {
                let mut pane = block.lock().unwrap();
                pane.watch.pending.as_mut().unwrap().due = Instant::now();
                (pane.frame.owner, pane.agent_screen().1, pane.input_epoch)
            };
            let task = async {
                let send = hub.inner.agent_send(&key, &block, &ctrl, owner, None, epoch);
                let server = async {
                    let (request, answer) = wire.recv().await.unwrap();
                    assert_eq!(request["method"], "com.superlogical.terminal.format", "{reason}");
                    let reply = match reason {
                        "remote-mark" => json!({"content":screen.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.")}),
                        "remote-list" => json!({"content":screen.replace("2. No", "2. No, cancel")}),
                        "remote-trust-list" => json!({"content":screen.replace("2. No, exit", "2. Ask me later\n   3. No, exit")}),
                        "typed-during-read" => {
                            hub.typed(&key);
                            json!({"content":screen})
                        }
                        "old-choice-in-history" => json!({"content":format!("{screen}{}", "\n".repeat(10))}),
                        "incomplete-capture" => json!({"content":screen, "total":screen.len() + 5, "eof":false}),
                        _ => unreachable!(),
                    };
                    answer.send(reply).unwrap();
                    if let Some((request, _)) = wire.recv().await {
                        panic!("unexpected request for {reason}: {request}");
                    }
                };
                tokio::select! { _ = send => (), _ = server => panic!("the private server closed") }
            };
            tokio::time::timeout(Duration::from_secs(3), task).await.expect("approval stalled");
            assert!(hub.help(&key).theirs.is_some(), "{reason}");
            assert_eq!(block.lock().unwrap().watch.approved, 0);
            if matches!(reason, "remote-list" | "remote-trust-list") {
                hub.inner.agent_look(&key);
                assert!(block.lock().unwrap().watch.counting(Instant::now()).is_none());
                block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{}", stop_lifecycle::OTHER).as_bytes());
                hub.inner.agent_look(&key);
                assert!(block.lock().unwrap().watch.counting(Instant::now()).is_some());
            }
            HELP.lock().unwrap().remove(&key);
        });
    }
}

#[test]
fn a_tall_question_at_the_foot_of_a_sixty_row_pane_gets_its_countdown_and_answer() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests().await;
        let key = approval_pane(&hub, "wrapped-approval", ctrl.clone());
        let block = hub.state.lock().unwrap().blocks[&key].clone();
        {
            let mut pane = block.lock().unwrap();
            pane.terminal.resize(90, 60, 8, 16).unwrap();
            pane.process = Some(demo_process("claude"));
            let question = format!(
                "\x1b[2J\x1b[23;1H Bash command\r\n   ls\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. Yes, and don't ask again for:\r\n{}   3. No, and tell Claude what to do differently\r\n{}\r\n Esc to cancel · Tab to amend",
                "     allow this line of the quoted script\r\n".repeat(16),
                "     more lines of the quoted script\r\n".repeat(14)
            );
            pane.terminal.vt_write(question.as_bytes());
        }
        hub.inner.agent_look(&key);
        let (owner, pid, epoch) = {
            let mut pane = block.lock().unwrap();
            let pending = pane.watch.pending.as_mut().expect("the question 35 rows above the footer");
            assert_eq!(pending.question, "Do you want to proceed?");
            pending.due = Instant::now();
            (pane.frame.owner, pane.agent_pid(), pane.input_epoch)
        };
        let screen = block.lock().unwrap().agent_screen().1;
        let server = async {
            answer_screen(&mut wire, screen).await;
            let (request, answer) = wire.recv().await.unwrap();
            assert_eq!(request["method"], "com.superlogical.terminal.write");
            assert_eq!(request["payload"], json!({"session_id":"s","block_id":"b","args":{"data":"\r"}}));
            answer.send(json!({})).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(hub.inner.agent_send(&key, &block, &ctrl, owner, pid, epoch), server)
        }).await.expect("the question at the end of the countdown was never answered");
        HELP.lock().unwrap().remove(&key);
    });
}

#[test]
fn keep_it_going_rechecks_the_same_agent_before_return() {
    use crate::agent::Agent;

    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests().await;
        let key = approval_pane(&hub, "delayed-continue", ctrl.clone());
        let help = Help { keep_going: true, ..Help::default() };
        HELP.lock().unwrap().insert(key.clone(), help.clone());
        let block = hub.state.lock().unwrap().blocks[&key].clone();
        let rule = "─".repeat(40);
        let field = |text: &str| format!("{rule}\r\n❯ {text}\r\n{rule}\r\n  ? for shortcuts");
        let says = going().says.trim().to_owned();
        let draft = format!("  1 to review · 2 to send · 0 to dismiss\r\n{}", field(&says));
        let chooser = "Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel".to_owned();
        let mut outcomes = Vec::new();
        for next in [draft, chooser, field("my new draft"), format!("Which project?\r\n{}", field("")), field(""), field(&says)] {
            let (owner, pid, epoch) = {
                let mut pane = block.lock().unwrap();
                pane.process = Some(demo_process("claude"));
                pane.terminal.resize(90, 40, 8, 16).unwrap();
                pane.terminal.vt_write(format!("\x1b[2J\x1b[H{}", field("")).as_bytes());
                let past = Instant::now() - going().quiet - Duration::from_secs(1);
                pane.watch = crate::agent::Watch::new(past);
                pane.watch.looked(Some(Agent::Claude), &field(""), &help, auto_approve_after(), past);
                (pane.frame.owner, pane.agent_pid(), pane.input_epoch)
            };
            let server = async {
                let (request, answer) = wire.recv().await.unwrap();
                assert_eq!(request["payload"]["args"]["data"], says);
                block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{next}").as_bytes());
                answer.send(json!({})).unwrap();
            };
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(hub.inner.agent_send(&key, &block, &ctrl, owner, pid, epoch), server) })
                .await
                .expect("the idle prompt never got its message");
            let sent = tokio::time::timeout(Duration::from_millis(400), wire.recv()).await;
            if let Ok(Some((request, answer))) = sent {
                assert_eq!(request["payload"]["args"]["data"], "\r");
                answer.send(json!({})).unwrap();
                outcomes.push(true);
            } else {
                outcomes.push(false);
            }
        }
        HELP.lock().unwrap().remove(&key);
        assert_eq!(outcomes, [false, false, false, false, true, true]);
    });
}

#[test]
fn a_key_on_a_new_question_stops_approval_before_the_first_timer() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, _wire) = hub.test_requests().await;
        let key = approval_pane(&hub, "first-draw", ctrl);
        let mut writes = hub.test_terminal_writes(&key.host_key);
        hub.send_rex_key(&key, crate::keymap::parse_send_key("escape").unwrap(), None);
        hub.inner.agent_look(&key);
        assert_eq!(writes().len(), 1);
        assert!(hub.help(&key).theirs.is_some());
        HELP.lock().unwrap().remove(&key);
    });
}

#[test]
fn a_terminal_over_http_keeps_key_repeats_and_releases_on_the_original_connection() {
    let hub = RexHub::test_offline(|_| {});
    let (first, _first_wire) = hub.rt.block_on(hub.test_requests());
    let (second, _second_wire) = hub.rt.block_on(hub.test_requests());
    let key = BlockKey { host_key: "http".into(), session_id: "s".into(), block_id: "b".into() };
    let mut host = HostRuntime::test_connected("http", HashMap::new());
    host.endpoint_raw = "http://127.0.0.1:8123".into();
    host.screens_conn_id = 0;
    host.publish_control(&first, false);
    let mut pane = BlockRuntime::new(80, 24, &TerminalTheme::default());
    pane.input_ready = true;
    pane.data_connected = true;
    pane.terminal.vt_write(b"\x1b[>11u");
    {
        let mut state = hub.state.lock().unwrap();
        state.hosts.insert(key.host_key.clone(), host);
        state.blocks.insert(key.clone(), Arc::new(Mutex::new(pane)));
    }
    let mut writes = hub.test_terminal_writes(&key.host_key);
    let press = || hub.send_rex_key(&key, crate::keymap::parse_send_key("ctrl+r").unwrap(), None);
    let mut repeat = crate::keymap::parse_send_key("ctrl+r").unwrap();
    repeat.action = "repeat".into();
    let held = press().expect("the terminal requested release events");
    held.repeat(&hub, repeat.clone());
    held.finish(&hub);
    let sent = writes();
    assert_eq!(sent.iter().map(|op| op[2]["action"].as_str().unwrap()).collect::<Vec<_>>(), ["press", "repeat", "release"]);

    // Keep the pane and queue. A new connection alone ends the press.
    let held = press().unwrap();
    hub.state.lock().unwrap().hosts.get_mut(&key.host_key).unwrap().publish_control(&second, false);
    held.repeat(&hub, repeat);
    held.finish(&hub);
    let sent = writes();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0][2]["action"], "press");
}

#[test]
fn a_paste_from_the_previous_connection_cannot_stop_the_current_countdown() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (old, _old_wire) = hub.test_requests().await;
        let (ctrl, _wire) = hub.test_requests().await;
        let key = approval_pane(&hub, "old-paste", ctrl.clone());
        let mut writes = hub.test_terminal_writes(&key.host_key);
        hub.inner.agent_look(&key);
        hub.write_input(&key, b"old".to_vec(), Some(&old));
        assert!(writes().is_empty());
        assert!(hub.help(&key).theirs.is_none());
        hub.write_input(&key, b"current".to_vec(), Some(&ctrl));
        assert_eq!(writes(), [json!(["s", "b", "current"])]);
        assert!(hub.help(&key).theirs.is_some());
        HELP.lock().unwrap().remove(&key);
    });
}

#[test]
fn a_click_can_cancel_an_approval_waiting_in_the_input_queue() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests().await;
        let key = approval_pane(&hub, "delayed-return", ctrl);
        let (tx, mut input) = tokio::sync::mpsc::unbounded_channel();
        let block = {
            let mut state = hub.state.lock().unwrap();
            state.hosts.get_mut(&key.host_key).unwrap().input_tx = Some(tx);
            state.blocks[&key].clone()
        };
        hub.inner.agent_look(&key);
        block.lock().unwrap().watch.pending.as_mut().expect("shown question").due = Instant::now();
        // Hold the writer while the timer fires. A click before the answer
        // goes out makes the choice the person's.
        let owner = block.lock().unwrap().frame.owner;
        hub.inner.agent_due(&key, &block, owner, None);
        hub.send_pointer_press(&key, b"click".to_vec(), true);
        let mut issued = Vec::new();
        while let Ok(op) = input.try_recv() {
            match op {
                HostInputOp::Write { text, .. } => issued.push(text),
                HostInputOp::Otalk(action) => tokio::select! {
                    _ = action => {},
                    _ = wire.recv() => panic!("approval sent after a click"),
                    _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("approval stayed queued"),
                },
                _ => panic!("unexpected input"),
            }
        }
        assert_eq!(issued, ["click"]);
        assert!(hub.help(&key).theirs.is_some());

        // Replacing the command in a standing box cannot end the Stop.
        let draw = |rows: &str| {
            block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{rows}").as_bytes());
            hub.inner.agent_look(&key);
        };
        draw(stop_lifecycle::OTHER);
        assert!(block.lock().unwrap().watch.counting(Instant::now()).is_none());

        // After the agent returns to its field, the same command is a
        // fresh question. Check the actual request and its destination.
        draw(stop_lifecycle::REST);
        draw(stop_lifecycle::OTHER);
        assert!(block.lock().unwrap().watch.counting(Instant::now()).is_some());
        block.lock().unwrap().watch.pending.as_mut().expect("new question").due = Instant::now();
        hub.inner.agent_due(&key, &block, owner, None);
        let HostInputOp::Otalk(action) = input.try_recv().unwrap() else { panic!("the approval skipped the queue") };
        let screen = block.lock().unwrap().agent_screen().1;
        let server = async {
            answer_screen(&mut wire, screen).await;
            let (request, answer) = wire.recv().await.unwrap();
            assert_eq!(request["method"], "com.superlogical.terminal.write");
            assert_eq!(request["payload"], json!({"session_id": "s", "block_id": "b", "args": {"data": "\r"}}));
            answer.send(json!({})).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(action, server) }).await.expect("the new question got no answer");
        HELP.lock().unwrap().remove(&key);
    });
}

/// What a look at a pane's activity costs (`cargo test --release -p
/// olo-rex activity_cost -- --ignored --nocapture`): made every
/// `GUESS_AFTER` (150 ms) while a pane has output, so at most seven
/// times a second a pane. With the server saying it works, its screen
/// is read too now, to hear the agent say its turn is over.
#[test]
#[ignore]
fn activity_cost() {
    let rule = "─".repeat(116);
    let screen = format!("Claude Code\r\n● Read 6 files\r\n\r\n✢ Fermenting… (37s · ↓ 3.0k tokens)\r\n{rule}\r\n❯ \r\n{rule}\r\n  ⏵⏵ auto mode on · 1 shell · esc to interrupt");
    let n = 20_000u32;
    for (what, records) in [("the server silent (as before)", Vec::new()), ("the server saying it works", vec![ProgramStatusRecord { state: "working".into(), ..Default::default() }])] {
        let mut b = BlockRuntime::new(120, 40, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
        b.terminal.vt_write(screen.as_bytes());
        b.program_statuses = records;
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(b.recompute_activity());
        }
        println!("a look with {what}: {:.1} µs", t.elapsed().as_secs_f64() * 1e6 / f64::from(n));
    }
}

#[test]
fn the_guess_at_an_agent_is_made_once_for_many_chunks() {
    let mut b = BlockRuntime::new(40, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    let (never, at_once) = (Duration::from_secs(3600), Duration::ZERO);
    // The first chunk has someone look; those that come while they
    // look don't ask again.
    assert!(b.guess_later());
    assert!(!b.guess_later());
    // Looked at while chunks still come (a shell's screen: nothing an
    // agent's, nothing changed): whoever looks goes on looking.
    assert_eq!(b.guess_now(never), (false, false));
    assert!(!b.guess_later());
    // Looked at with the pane quiet: done, and the next chunk asks anew.
    assert_eq!(b.guess_now(at_once), (false, true));
    assert!(b.guess_later());
    // Reading history must leave the live question and its status intact.
    b.terminal.vt_write(&b"old output\r\n".repeat(40));
    b.terminal.vt_write(b"Claude Code\r\nDo you want to proceed? [y/n]");
    let active = b.agent_screen();
    b.terminal.scroll_delta(-20).unwrap();
    assert_eq!(b.terminal.viewport_row_text(11), "old output");
    assert_eq!(b.agent_screen(), active);
    assert_eq!(b.guess_now(at_once), (true, true));
    assert_eq!(b.agent_activity, AgentActivity::Blocked);
    assert_eq!(b.guess_now(at_once), (false, true));
}

#[test]
fn status_reports_update_one_record_and_removals_reveal_the_next() {
    let mut b = BlockRuntime::new(40, 12, &themes::from_olo_terminal(&olo_theme::Palette::light().terminal));
    let change = |v| StatusUpdate::parse("program_status_changed", &v).unwrap();
    // (Its status asked for: events come while the answer is on its way.)
    let asked = b.begin_status();
    b.status_event(3, change(json!({"id":"","record":{"state":"working"},"reason":"report"})));
    b.status_event(4, change(json!({"id":"job","record":{"state":"blocked"},"reason":"report"})));
    b.status_answered(asked, Some(olo_rex_client::RpcResult { seq: 2, payload: vec![] }));
    assert_eq!(b.program_statuses.len(), 2);
    assert_eq!(b.recompute_activity(), AgentActivity::Blocked);
    b.status_event(5, change(json!({"id":"","record":{"state":"done"},"reason":"report"})));
    assert_eq!(b.recompute_activity(), AgentActivity::Blocked);
    b.status_event(6, StatusUpdate::parse("program_status_removed", &json!({"ids":["job","another-job"],"reason":"removed"})).unwrap());
    assert_eq!(b.recompute_activity(), AgentActivity::Done);
    assert_eq!(b.program_statuses.len(), 1);
}

#[test]
fn a_late_view_cannot_restore_closed_panes_or_an_ended_session() {
    let mut rows = vec![SessionSummary { session_id: "s".into(), label: String::new() }];
    let mut sessions = HashMap::new();
    let empty = SessionView { session_id: "s".into(), label: "empty".into(), revision: 2, ..Default::default() };
    assert!(install_view(&mut rows, &mut sessions, empty.clone()));
    assert_eq!(rows[0].label, "empty");
    let old = SessionView { revision: 1, ..empty.clone() };
    assert!(!install_view(&mut rows, &mut sessions, old));
    assert!(sessions["s"].windows.is_empty());
    rows.clear();
    sessions.clear();
    assert!(!install_view(&mut rows, &mut sessions, empty));
    assert!(sessions.is_empty());
}

/// End-to-end live integration test: spawns an isolated scratch `rex server run`,
/// connects via `olo-rex-client`, opens a `rex.data.terminal.v1` stream, decodes
/// the real `GHOSTSNP` binary snapshot via `olo-rex-vt::try_decode_snapshot_prefix`,
/// and verifies `RenderState` extracts rendered rows cleanly.
#[test]
fn live_ghostsnp_to_render_state_pipeline() {
    if !std::path::Path::new("/usr/bin/rex").exists() {
        return;
    }
    let scratch = crate::test_dir::with_limit("e2e-", 107 - "/rex.sock".len());
    let dir = scratch.path().to_owned();
    let sock = dir.join("rex.sock");
    let child = std::process::Command::new("/usr/bin/rex")
        .args(["-S", &format!("unix://{}", sock.display()), "server", "run", "--listen", &format!("unix://{}", sock.display()), "--restore=false", "--state-dir"])
        .arg(&dir)
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("REX_SERVER_SOCKET", &sock)
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("REX_SESSION")
        .env_remove("REX_BLOCK")
        .env("XDG_RUNTIME_DIR", &dir)
        .env("XDG_STATE_HOME", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn scratch rex server");

    struct Fixture(std::process::Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _fixture = Fixture(child);
    let deadline = Instant::now() + Duration::from_secs(6);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock.exists(), "scratch rex socket did not appear");

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let res: Result<(), String> = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), async {
            let ep = RexEndpoint::Unix(sock.clone());
            let (stream, host_hdr) = ep.connect_stream().await.map_err(|e| e.to_string())?;
            let (ctrl, _ev) = ControlClient::connect(stream, &host_hdr, olo_rex_client::ClientIdentity::olo_rex(Some("e2e-test".into())), None).await.map_err(|e| e.to_string())?;

            let created = ctrl.session_create(Some("e2e"), None).await.map_err(|e| e.to_string())?;
            let sid = created.payload.get("session_id").and_then(Value::as_str).ok_or("missing session_id")?;
            let att = ctrl.session_attach(sid).await.map_err(|e| e.to_string())?;
            let bid = att.payload.view.windows.first().and_then(|w| w.all_blocks().next()).map(|b| b.block_id.clone()).ok_or("no terminal block in session")?;

            let open = ctrl.data_connect(sid, &bid, "terminal", DATA_TERMINAL_SUBPROTOCOL).await.map_err(|e| e.to_string())?;
            let (ds, ds_hdr) = ep.connect_stream().await.map_err(|e| e.to_string())?;
            let mut tstream = TerminalDataStream::connect_hello(ds, &ds_hdr, &open.payload.ticket).await.map_err(|e| e.to_string())?;

            let mut attach = crate::attach::Attachment::default();
            let mut term = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let frame = tstream.next_frame().await.map_err(|e| e.to_string())?;
                    let TerminalStreamFrame::Bytes(bytes) = frame else {
                        return Err("closed before snapshot".to_owned());
                    };
                    if let Some(screen) = attach.push(&bytes).map_err(|e| e.to_string())? {
                        return screen.terminal.ok_or_else(|| "no snapshot".to_owned());
                    }
                }
            })
            .await
            .map_err(|e| e.to_string())??;
            let fixture = dir.join("preview.txt");
            std::fs::write(&fixture, b"Rex preview").map_err(|e| e.to_string())?;
            let begin = ctrl.terminal_download_begin(sid, &bid, &transfer_reference("download"), fixture.to_str().unwrap(), None).await.map_err(|e| e.to_string())?.payload;
            let (raw, header) = ep.connect_stream().await.map_err(|e| e.to_string())?;
            let mut transfer = olo_rex_client::BytesDataStream::connect_hello(raw, &header, &begin.ticket.unwrap()).await.map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            while !preview_complete(&mut bytes, begin.size, transfer.read_chunk().await).map_err(|e| e.to_string())? {}
            assert_eq!(&bytes, b"Rex preview");
            let begin = ctrl.terminal_upload_begin(sid, &bid, &transfer_reference("upload"), "sample.txt", 4, None).await.map_err(|e| e.to_string())?.payload;
            let (raw, header) = ep.connect_stream().await.map_err(|e| e.to_string())?;
            let mut upload = olo_rex_client::BytesDataStream::connect_hello(raw, &header, &begin.ticket).await.map_err(|e| e.to_string())?;
            upload.write_all(b"test").await.map_err(|e| e.to_string())?;
            upload.finish_write().await.map_err(|e| e.to_string())?;
            let mut rs = RenderState::new().map_err(|e| e.to_string())?;
            rs.begin_update(&mut term).map_err(|e| e.to_string())?;
            let _ = rs.end_update();
            let colors = rs.colors();
            let rows = rs.extract_rows(&colors.palette, false).map_err(|e| e.to_string())?;
            assert!(!rows.is_empty(), "RenderState extracted zero rows");
            let split = ctrl.session_new_split(sid, Some(&bid), "down", None).await.map_err(|e| e.to_string())?.payload;
            assert_eq!(split["anchor_id"], bid);
            let second = split["block_ids"][0].as_str().unwrap();
            ctrl.session_resize_pane(sid, split["split_ids"][0].as_str().unwrap(), 0.6).await.map_err(|e| e.to_string())?;
            ctrl.session_move_block(sid, second, &bid, "left").await.map_err(|e| e.to_string())?;
            for result in [ctrl.session_own_block(sid, &bid).await, ctrl.session_disown_block(sid, &bid).await] {
                let result = result.map_err(|e| e.to_string())?.payload;
                assert_eq!(result["blocks"].as_array().unwrap().len(), 1);
                assert_eq!(result["blocks"][0]["block_id"], bid);
            }
            tstream.close_clean().await;
            Ok(())
        })
        .await
        .expect("scratch Rex test timed out")
    });
    res.expect("live GHOSTSNP -> RenderState pipeline failed");
}

#[test]
fn parse_sync_ask_covers_directions_filters_and_subcommands() {
    use olo_protocol::RexSyncDirection as Dir;
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    assert_eq!(parse_sync_ask(&s(&["ls", "--json"])), Ok(SyncAsk::List { json: true }));
    assert_eq!(parse_sync_ask(&s(&["conflicts", "/home/dev/notes", "--json"])), Ok(SyncAsk::Conflicts { path: Some("/home/dev/notes".into()), json: true }));
    assert_eq!(parse_sync_ask(&s(&["wait", "/home/dev/notes"])), Ok(SyncAsk::Wait { path: "/home/dev/notes".into(), json: false }));
    assert_eq!(parse_sync_ask(&s(&["stop", "/home/dev/notes"])), Ok(SyncAsk::Stop { path: "/home/dev/notes".into() }));
    assert_eq!(
        parse_sync_ask(&s(&["/home/dev/notes", "--two-way", "--shallow", "--exclude", "target", "--exclude=*.tmp"])),
        Ok(SyncAsk::Keep { path: "/home/dev/notes".into(), direction: Dir::Both, mirror: false, shallow: true, exclude: vec!["target".into(), "*.tmp".into()], json: false })
    );
    assert_eq!(
        parse_sync_ask(&s(&["--to-host", "--mirror", "/home/dev/assets"])),
        Ok(SyncAsk::Keep { path: "/home/dev/assets".into(), direction: Dir::ToHost, mirror: true, shallow: false, exclude: vec![], json: false })
    );
    assert!(parse_sync_ask(&s(&["/home/dev/a", "--to-host", "--from-host"])).is_err());
    assert!(parse_sync_ask(&s(&["/home/dev/a", "--bogus"])).is_err());
}

#[test]
fn round3_f12_f13_f32_host_screens_merge_preserves_probe_fields_and_older_helpers() {
    use olo_rex_link::screen_wire::{HostScreen, HostScreenState, HostScreenStatus};
    use olo_screen_pane::rex_sock::RexScreen;

    let initial_row = crate::host_screens::ScreenRow { pid: None, name: "legacy-row".into(), title: Some("From Probe".into()), running: true, archived: false, size: (1280, 720), started: Some(100) };
    let base_probe = crate::host_screens::ScreensThere {
        helper: true,
        helper_follow: false,
        desktop_managed: false,
        installed: Some("2026.11.20".into()),
        committed: Some(100),
        on_host: false,
        chrome: Some("131.0".into()),
        missing: vec!["libwayland-client.so.0".into()],
        older: vec!["libc.so.6".into()],
        software: false,
        bytes: 12_345,
        running: vec!["legacy-row".into()],
        rows: vec![initial_row],
    };

    // Finding 12: when `has_follow_snapshot == false` (older helper lacking `follow`),
    // probe rows and fields MUST stay untouched!
    let no_snap = crate::screens_sock::LiveHostScreens { host_instance_id: 1, conn_id: 7, rev: 2, has_follow_snapshot: false, status: None, screens: vec![], ..Default::default() };
    let mut kept = base_probe.clone();
    assert!(!merge_live_screens_into_there(&mut kept, &no_snap, 7));
    assert_eq!(kept, base_probe);

    // Stale conn_id must also be ignored!
    let live_old_conn = crate::screens_sock::LiveHostScreens {
        host_instance_id: 1,
        conn_id: 6,
        rev: 3,
        has_follow_snapshot: true,
        status: Some(HostScreenStatus { installed: Some("2026.11.27".into()), committed: Some(200), desktop_managed: false, default_on_host: true, not_set_up_reason: None }),
        screens: vec![],
        ..Default::default()
    };
    assert!(!merge_live_screens_into_there(&mut kept, &live_old_conn, 7));
    assert_eq!(kept, base_probe);

    // Finding 13: matching conn_id with `has_follow_snapshot == true` updates rows/status
    // while preserving probe-owned `chrome`, `missing`, `older`, `software`, and `bytes`!
    let live_now = crate::screens_sock::LiveHostScreens {
        host_instance_id: 1,
        conn_id: 7,
        rev: 4,
        has_follow_snapshot: true,
        status: Some(HostScreenStatus { installed: Some("2026.11.27".into()), committed: Some(200), desktop_managed: false, default_on_host: true, not_set_up_reason: None }),
        screens: vec![RexScreen::from(HostScreen {
            name: "live-qa".into(),
            title: Some("QA".into()),
            state: HostScreenState::Running,
            width: 1440,
            height: 900,
            scale: 1.0,
            sound: true,
            pid: Some(42),
            started: Some(500),
            archive_directory: None,
            last_used: Some(900),
            actions: Some(3),
            controlled: false,
            owner: None,
            started_by: None,
        })],
        ..Default::default()
    };
    assert!(merge_live_screens_into_there(&mut kept, &live_now, 7));
    assert_eq!(kept.installed.as_deref(), Some("2026.11.27"));
    assert_eq!(kept.committed, Some(200));
    assert!(kept.on_host);
    assert_eq!(kept.running, vec!["live-qa".to_owned()]);
    assert_eq!(kept.rows.len(), 1);
    assert_eq!(kept.rows[0].name, "live-qa");
    // Probe-owned machine fields MUST survive verbatim:
    assert_eq!(kept.chrome.as_deref(), Some("131.0"));
    assert_eq!(kept.missing, vec!["libwayland-client.so.0".to_owned()]);
    assert_eq!(kept.older, vec!["libc.so.6".to_owned()]);
    assert!(!kept.software);
    assert_eq!(kept.bytes, 12_345);

    // Removing a separate bundle can expose the same release from
    // Olo Desktop without changing the default or any running screen.
    let mut desktop = live_now.clone();
    desktop.status.as_mut().unwrap().desktop_managed = true;
    assert!(!merge_live_screens_into_there(&mut kept, &desktop, 8));
    assert!(merge_live_screens_into_there(&mut kept, &desktop, 7));
    assert_eq!(serde_json::to_value(&kept).unwrap()["desktop_managed"], true);
    assert!(!merge_live_screens_into_there(&mut kept, &desktop, 7));
    assert!(merge_live_screens_into_there(&mut kept, &live_now, 7));
    assert!(serde_json::to_value(&kept).unwrap().get("desktop_managed").is_none());

    // Verify `HostRuntime::test_connected` constructs an SSH host runtime cleanly.
    let rt_host = HostRuntime::test_connected("dev-box", HashMap::new());
    assert_eq!(rt_host.key, "dev-box");
    assert!(crate::screens_sock::is_ssh_endpoint(&rt_host.endpoint_raw));
}

#[test]
fn a_stale_host_action_cannot_change_desktop_screen_tools() {
    let hub = RexHub::test_offline(|_| {});
    let mut host = HostRuntime::test_connected("box", HashMap::new());
    host.screens = crate::host_screens::read(Some(0), r#"{"installed":"2026.11.26","desktop_managed":true}"#);
    // No transport. The decision uses the last status before looking
    // for an SSH connection or starting any install or removal.
    hub.state.lock().unwrap().hosts.insert("box".into(), host);
    let refused = |op| {
        let (tx, rx) = std::sync::mpsc::channel();
        let job = hub.change_host_for("box", None, HostThing::Screens, op, move |result| tx.send(result).unwrap());
        assert!(job.is_none());
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap().unwrap_err()
    };
    let desktop = olo_kit::words::tr("This host uses the Agent Screens tools from Olo Desktop.");
    // An old action must not learn the replacement’s status or reach it.
    let (tx, rx) = std::sync::mpsc::channel();
    let stale = hub.change_host_for("box", Some(u64::MAX), HostThing::Screens, HostOp::Update, move |result| tx.send(result).unwrap());
    assert!(stale.is_none());
    assert_eq!(rx.try_recv().unwrap().unwrap_err(), olo_kit::words::tr("This host isn’t reached over SSH."));
    for op in [HostOp::Install, HostOp::Update, HostOp::Remove] {
        assert_eq!(refused(op), desktop);
    }

    // The follower can report the desktop before the host's library
    // and size checks finish. Only this connection's snapshot counts.
    {
        let mut state = hub.state.lock().unwrap();
        let host = state.hosts.get_mut("box").unwrap();
        host.screens = None;
        let live = crate::screens_sock::LiveHostScreens {
            host_instance_id: host.host_instance_id,
            conn_id: host.screens_conn_id,
            conn_state: olo_screen_pane::rex_sock::RexHostConn::Connected,
            has_follow_snapshot: true,
            status: Some(olo_rex_link::screen_wire::HostScreenStatus { desktop_managed: true, installed: Some("2026.11.26".into()), ..Default::default() }),
            ..Default::default()
        };
        state.host_screens.insert("box".into(), live);
    }
    assert_eq!(refused(HostOp::Update), desktop);
    hub.state.lock().unwrap().hosts.get_mut("box").unwrap().screens_conn_id += 1;
    assert_eq!(refused(HostOp::Update), olo_kit::words::tr("This host isn’t reached over SSH."));

    // A default chosen on the previous host cannot reach the new SSH
    // endpoint. A stale action must fail before scheduling a worker.
    let previous = hub.state.lock().unwrap().hosts["box"].host_instance_id;
    let fresh = host_over_ssh("box", "Replacement", previous + 1, 2);
    hub.state.lock().unwrap().hosts.insert("box".into(), fresh);
    let (tx, rx) = std::sync::mpsc::channel();
    hub.screens_default("box", previous, true, move |result| tx.send(result).unwrap());
    assert_eq!(rx.try_recv().unwrap().unwrap_err(), olo_kit::words::tr("This host isn’t reached over SSH."));
}

#[test]
fn replacing_a_host_cancels_its_pending_screen_install() {
    let hub = RexHub::test_offline(|_| {});
    let key = "installer.invalid";
    hub.state.lock().unwrap().hosts.insert(key.into(), host_over_ssh(key, "First", u64::MAX, 1));
    let (send, receive) = tokio::sync::oneshot::channel();
    let job = hub.change_host_for(key, Some(u64::MAX), HostThing::Screens, HostOp::Install, move |result| {
        let _ = send.send(result);
    });
    assert!(job.is_some());

    // Replace the host before the private runtime first polls the install.
    // No connection opens and no result should reach the new Host window.
    hub.add_host_as(key.into(), "Second".into(), "ssh://second.invalid".into(), false, false, false);
    hub.rt.block_on(async {
        let reply = tokio::time::timeout(Duration::from_secs(2), receive).await.expect("the old install remained active");
        assert!(reply.is_err(), "the retired installer still reported {reply:?}");
    });
}

#[test]
fn an_unrelated_host_change_leaves_the_new_screen_install_cancelable() {
    let hub = RexHub::test_offline(|_| {});
    let key = "cancel.invalid";
    hub.state.lock().unwrap().hosts.insert(key.into(), host_over_ssh(key, "First", u64::MAX, 1));
    // Bridge has no remote action. Replace the host before its status
    // check so the old operation finishes without a connection.
    let (send, receive) = tokio::sync::oneshot::channel();
    let _ = hub.change_host_for(key, Some(u64::MAX), HostThing::Bridge, HostOp::Update, move |_| {
        let _ = send.send(());
    });
    hub.add_host_as(key.into(), "Second".into(), "ssh://second.invalid".into(), false, false, false);
    let install = hub.rt.spawn(std::future::pending::<()>());
    let request = next_screen_operation();
    let (stop, _wait) = tokio::sync::watch::channel(None);
    let current = {
        let mut state = hub.state.lock().unwrap();
        let host = state.hosts.get_mut(key).unwrap();
        host.screens_install = Some(ScreenInstall { task: install.abort_handle(), request, stop });
        host.screens_doing = Some(("Installing".into(), 0.5));
        host.host_instance_id
    };
    // A duplicate request cannot displace the task that Cancel owns.
    let (tx, rx) = std::sync::mpsc::channel();
    let duplicate = hub.change_host_for(key, Some(current), HostThing::Screens, HostOp::Update, move |result| tx.send(result).unwrap());
    assert!(duplicate.is_none());
    assert_eq!(rx.try_recv().unwrap().unwrap_err(), olo_kit::words::tr("Wait for it to finish, then try again."));
    hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), receive).await.expect("the old action never finished").unwrap();
        assert!(!hub.cancel_screens(key, u64::MAX, request, || panic!("stale Cancel refreshed the replacement")));
        assert!(hub.state.lock().unwrap().host_stands(key).unwrap().screens_doing.is_some());
        assert!(hub.cancel_screens(key, current, request, || {}), "Cancel lost the new install");
        assert!(hub.state.lock().unwrap().host_stands(key).unwrap().screens_doing.is_none());
        assert!(!hub.cancel_screens(key, current, request, || panic!("a second Cancel started another check")));
        let ended = tokio::time::timeout(Duration::from_secs(2), install).await.expect("the install never stopped");
        assert!(ended.unwrap_err().is_cancelled());
    });
}

#[test]
fn a_desktop_report_interrupts_screen_install_and_an_old_cancel_leaves_the_next_one_alone() {
    use crate::screens_sock::LiveHostScreens;
    use olo_rex_link::screen_wire::HostScreenStatus;
    use tokio::sync::oneshot;

    let hub = RexHub::test_offline(|_| {});
    let key = "interrupted.invalid";
    let host = HostRuntime::test_connected(key, HashMap::new());
    let (instance, connection) = (host.host_instance_id, host.screens_conn_id);
    hub.state.lock().unwrap().hosts.insert(key.into(), host);
    let live = |conn_id, desktop_managed| LiveHostScreens {
        host_instance_id: instance,
        conn_id,
        has_follow_snapshot: true,
        status: Some(HostScreenStatus { desktop_managed, ..Default::default() }),
        ..Default::default()
    };
    // Hold a transfer independently of the host status stream. The host
    // has no transport, and the held future must be dropped on interruption.
    let start = || {
        let request = next_screen_operation();
        let (began, started) = oneshot::channel();
        let (finish, held) = oneshot::channel();
        let (answer, reply) = oneshot::channel();
        let mut state = hub.state.lock().unwrap();
        let host = state.hosts.get_mut(key).unwrap();
        let work = async move {
            let _ = began.send(());
            let _ = held.await;
            Ok(())
        };
        let _ = hub.install_screens(host, request, work, move |result| {
            let _ = answer.send(result);
        });
        (request, started, finish, reply)
    };
    hub.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut previous = 0;
            for phase in ["queued", "live", "probe", "disconnect"] {
                let (request, started, finish, reply) = start();
                if phase != "queued" {
                    started.await.unwrap();
                }
                assert!(!hub.cancel_screens(key, instance, previous, || panic!("a stale cancel refreshed the host")));
                {
                    let mut state = hub.state.lock().unwrap();
                    let host = state.hosts.get_mut(key).unwrap();
                    if phase != "queued" {
                        host.screens_doing = Some(("Installing".into(), 0.25));
                    }
                    host.update_screen_tools(None, Some(&live(connection + 1, true)));
                    assert_eq!(host.screen_operation(), request);
                    assert!(host.screens_doing.is_some());
                    match phase {
                        "probe" => {
                            let probe = crate::host_screens::read(Some(0), r#"{"installed":"2026.11.26","desktop_managed":true}"#);
                            host.update_screen_tools(probe, Some(&live(connection, false)));
                        }
                        "disconnect" => {}
                        _ => {
                            host.update_screen_tools(None, Some(&live(connection, true)));
                        }
                    }
                }
                let why = if phase == "disconnect" {
                    let _ = hub.detach_host(key);
                    ScreenStop::Disconnected
                } else {
                    ScreenStop::Desktop
                };
                {
                    let state = hub.state.lock().unwrap();
                    let host = &state.hosts[key];
                    assert!(host.screens_doing.is_none() && host.screen_operation() == 0, "{phase} still showed progress");
                }
                assert_eq!(reply.await.unwrap(), Err(why.message()), "{phase}");
                assert!(finish.send(()).is_err(), "{phase} still owns the transfer");
                let mut state = hub.state.lock().unwrap();
                let host = state.hosts.get_mut(key).unwrap();
                assert!(host.screens_install.is_none());
                host.screens = None;
                previous = request;
            }
        })
        .await
        .expect("an interrupted screen install never finished");
    });
}

#[test]
fn new_tab_before_window_places_right_of_active_and_respects_subagents() {
    let win = |id: &str| olo_rex_client::WindowView { window_id: id.into(), label: id.into(), focused_block_id: None, zoomed_block_id: None, layers: Vec::new(), ..Default::default() };
    let sub = |id: &str, wid: &str, parent: &str| crate::subagents::NativeSubagent {
        id: id.into(),
        name: None,
        host_key: "local".into(),
        session_id: "s1".into(),
        window_id: wid.into(),
        block_id: format!("b-{wid}"),
        parent_window_id: parent.into(),
        parent_block_id: None,
        cli: crate::subagents::AgentCli::Claude,
        model: String::new(),
        effort: String::new(),
        title: wid.into(),
        role: None,
        cwd: None,
        resume_id: None,
        cli_session_id: None,
        transcript_path: None,
        desktop_policy: crate::subagents::DesktopPolicy::None,
        stream_mode: false,
        started_at: 0,
        exited_at: None,
        exit_code: None,
        last_pid: None,
        created_rev: 0,
        seen_live: true,
        exited_by_sync: false,
        session_confidence: None,
        add_dirs: Vec::new(),
        command: Vec::new(),
        minds: None,
        minded_by: None,
        shared_minder: false,
        tab: false,
    };

    let mut reg = crate::subagents::SubagentRegistry::default();
    reg.register(sub("sa-1", "c1", "w1"));
    reg.register(sub("sa-1a", "c1a", "c1"));
    reg.register(sub("sa-2", "c2", "w2"));

    let mk_sess = |ids: &[&str], active: Option<&str>| SessionView {
        session_id: "s1".into(),
        label: "work".into(),
        revision: 1,
        active_window_id: active.map(str::to_owned),
        windows: ids.iter().map(|id| win(id)).collect(),
    };

    // Empty session & single tab: append at end (None).
    assert_eq!(new_tab_before_window(&reg, "local", &mk_sess(&[], None)), None);
    assert_eq!(new_tab_before_window(&reg, "local", &mk_sess(&["w0"], Some("w0"))), None);

    // Active tab in middle (with children grouped under w1): insert before w2.
    let sess_mid = mk_sess(&["w0", "w1", "c1", "c1a", "w2", "c2"], Some("w1"));
    assert_eq!(new_tab_before_window(&reg, "local", &sess_mid).as_deref(), Some("w2"));

    // Active tab at start: insert before w1.
    let sess_start = mk_sess(&["w0", "w1", "c1", "c1a", "w2", "c2"], Some("w0"));
    assert_eq!(new_tab_before_window(&reg, "local", &sess_start).as_deref(), Some("w1"));

    // Active tab at end (last top-level tab): append at end (None).
    let sess_end = mk_sess(&["w0", "w1", "c1", "c1a", "w2", "c2"], Some("w2"));
    assert_eq!(new_tab_before_window(&reg, "local", &sess_end), None);

    // Active tab is a direct child or grandchild subagent under middle top-level tab w1:
    // insert immediately right of w1 (and its children), i.e., before w2.
    let sess_child = mk_sess(&["w0", "w1", "c1", "c1a", "w2", "c2"], Some("c1"));
    assert_eq!(new_tab_before_window(&reg, "local", &sess_child).as_deref(), Some("w2"));
    let sess_grand = mk_sess(&["w0", "w1", "c1", "c1a", "w2", "c2"], Some("c1a"));
    assert_eq!(new_tab_before_window(&reg, "local", &sess_grand).as_deref(), Some("w2"));

    // Active tab is a child under the last top-level tab w2: append at end (None).
    let sess_last_child = mk_sess(&["w0", "w1", "c1", "c1a", "w2", "c2"], Some("c2"));
    assert_eq!(new_tab_before_window(&reg, "local", &sess_last_child), None);

    // Stale or empty `active_window_id` validates against `sess.windows` and
    // falls back to the first window (Neon #5).
    let sess_stale_active = mk_sess(&["w0", "w1", "w2"], Some("w_gone"));
    assert_eq!(active_top_level_window(&reg, "local", &sess_stale_active).as_deref(), Some("w0"));
    assert_eq!(new_tab_before_window(&reg, "local", &sess_stale_active).as_deref(), Some("w1"));
    let sess_empty_active = mk_sess(&["w0", "w1"], Some(""));
    assert_eq!(active_top_level_window(&reg, "local", &sess_empty_active).as_deref(), Some("w0"));

    // Neighbor recomputation after concurrent reorder or close (Astra #6, #8):
    // Start with [w0, w1, w2], source_root_id = w0. If another client moves
    // w1 to the front -> [w1, w0, w2, w_new], successor of w0 is w2 (NOT w1!).
    let moved_neighbor = mk_sess(&["w1", "w0", "w2", "w_new"], Some("w_new"));
    assert_eq!(successor_top_level_window(&reg, "local", &moved_neighbor, "w0", Some("w_new")).as_deref(), Some("w2"));
    // Post-move adjacency verification: if a concurrent move of w1 put w_new
    // to the LEFT of w0 (`[w_new, w1, w0, w2]`), `desired_move_for_new_tab`
    // detects non-adjacency and requests moving w_new before w2.
    let wrong_side = mk_sess(&["w_new", "w1", "w0", "w2"], Some("w_new"));
    assert_eq!(desired_move_for_new_tab(&reg, "local", &wrong_side, "w0", "w_new"), Some(Some("w2".into())));
    // If another client moved w0 to the end behind w_new (`[w_new, w1, w0]`),
    // `desired_move_for_new_tab` requests moving w_new to the END (`Some(None)`).
    let source_at_end = mk_sess(&["w_new", "w1", "w0"], Some("w_new"));
    assert_eq!(desired_move_for_new_tab(&reg, "local", &source_at_end, "w0", "w_new"), Some(None));
    // Already adjacent right of w0 (`[w1, w0, w_new, w2]` or `[w1, w0, w_new]`): None.
    let adjacent_mid = mk_sess(&["w1", "w0", "w_new", "w2"], Some("w_new"));
    assert_eq!(desired_move_for_new_tab(&reg, "local", &adjacent_mid, "w0", "w_new"), None);
    let adjacent_end = mk_sess(&["w1", "w0", "w_new"], Some("w_new"));
    assert_eq!(desired_move_for_new_tab(&reg, "local", &adjacent_end, "w0", "w_new"), None);
    // If w1 closed instead -> [w0, w2, w_new], successor of w0 is w2.
    let closed_neighbor = mk_sess(&["w0", "w2", "w_new"], Some("w_new"));
    assert_eq!(successor_top_level_window(&reg, "local", &closed_neighbor, "w0", Some("w_new")).as_deref(), Some("w2"));
    // If all neighbors right of w0 closed -> [w0, w_new], successor is None.
    let last_now = mk_sess(&["w0", "w_new"], Some("w_new"));
    assert_eq!(successor_top_level_window(&reg, "local", &last_now, "w0", Some("w_new")), None);

    // Rapid double/triple Cmd+T chaining resets cleanly on intervening Focus (Astra #2 / Neon #3).
    let mut chain = CreateChainTracker::default();
    assert_eq!(chain.resolve_source_root("s1", Some("w0".into())).as_deref(), Some("w0"));
    chain.record_created("s1", Some("w0"), "n1");
    assert_eq!(chain.resolve_source_root("s1", Some("w0".into())).as_deref(), Some("n1"));
    chain.record_created("s1", Some("w0"), "n2");
    assert_eq!(chain.resolve_source_root("s1", Some("w0".into())).as_deref(), Some("n2"));
    // Intervening explicit Focus clears the chain back to the clicked tab.
    chain.on_focus("s1");
    assert_eq!(chain.resolve_source_root("s1", Some("w0".into())).as_deref(), Some("w0"));
}

#[test]
fn pending_window_placement_only_moves_exact_id_and_retires_atomically() {
    let win = |id: &str| olo_rex_client::WindowView { window_id: id.into(), label: id.into(), focused_block_id: None, zoomed_block_id: None, layers: Vec::new(), ..Default::default() };
    let p_w3 = PendingWindowPlacement { token: 1, new_window_id: "w3".into(), before_window_id: "w2".into() };

    // Intermediate view where server appended w3 before session.move_window finishes.
    let mut view = SessionView { session_id: "s1".into(), label: "work".into(), revision: 2, active_window_id: Some("w3".into()), windows: vec![win("w0"), win("w1"), win("w2"), win("w3")] };
    assert!(apply_pending_placements(&mut view, &[p_w3]));
    let order: Vec<&str> = view.windows.iter().map(|w| w.window_id.as_str()).collect();
    assert_eq!(order, ["w0", "w1", "w3", "w2"]);
    assert_eq!(view.active_window_id.as_deref(), Some("w3"));

    // An unfamiliar window `x_other` created by another client is NEVER moved
    // by a placement targeting `w3` (Astra #7 / Neon #4).
    let p_w3 = PendingWindowPlacement { token: 1, new_window_id: "w3".into(), before_window_id: "w2".into() };
    let mut view_other =
        SessionView { session_id: "s1".into(), label: "work".into(), revision: 3, active_window_id: Some("w1".into()), windows: vec![win("w0"), win("w1"), win("w2"), win("x_other")] };
    assert!(!apply_pending_placements(&mut view_other, &[p_w3]));
    let order: Vec<&str> = view_other.windows.iter().map(|w| w.window_id.as_str()).collect();
    assert_eq!(order, ["w0", "w1", "w2", "x_other"]);

    // Two concurrent placements with exact IDs never collide or steal each other's window.
    let p1 = PendingWindowPlacement { token: 1, new_window_id: "w3".into(), before_window_id: "w2".into() };
    let p2 = PendingWindowPlacement { token: 2, new_window_id: "w4".into(), before_window_id: "w1".into() };
    let mut view_both =
        SessionView { session_id: "s1".into(), label: "work".into(), revision: 4, active_window_id: Some("w4".into()), windows: vec![win("w0"), win("w1"), win("w2"), win("w3"), win("w4")] };
    assert!(apply_pending_placements(&mut view_both, &[p1, p2]));
    let order: Vec<&str> = view_both.windows.iter().map(|w| w.window_id.as_str()).collect();
    assert_eq!(order, ["w0", "w4", "w1", "w3", "w2"]);

    // Atomic retirement inside ingest (Astra #7 / Neon #2): if another client
    // moved w3 to the end (rev 11: [w0, w1, w2, w3]) before final ingest,
    // retiring token 1 BEFORE `apply_pending_placements` preserves server order.
    let mut placements: HashMap<String, Vec<PendingWindowPlacement>> = HashMap::new();
    placements.insert("s1".into(), vec![PendingWindowPlacement { token: 1, new_window_id: "w3".into(), before_window_id: "w2".into() }]);
    let mut rows = vec![SessionSummary { session_id: "s1".into(), label: "work".into() }];
    let mut sessions = HashMap::new();
    let rev11 = SessionView { session_id: "s1".into(), label: "work".into(), revision: 11, active_window_id: Some("w3".into()), windows: vec![win("w0"), win("w1"), win("w2"), win("w3")] };
    assert!(install_view(&mut rows, &mut sessions, rev11));
    remove_placement_token(&mut placements, "s1", 1);
    if let Some(list) = placements.get("s1")
        && let Some(v) = sessions.get_mut("s1")
    {
        apply_pending_placements(v, list);
    }
    let final_order: Vec<&str> = sessions["s1"].windows.iter().map(|w| w.window_id.as_str()).collect();
    assert_eq!(final_order, ["w0", "w1", "w2", "w3"]);
    assert!(placements.is_empty());
}

#[test]
fn select_honors_source_tab_click_while_create_pending_and_guard_reorders_retroactively() {
    let win = |id: &str| olo_rex_client::WindowView { window_id: id.into(), label: id.into(), focused_block_id: None, zoomed_block_id: None, layers: Vec::new(), ..Default::default() };
    let notified = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let notified_cb = notified.clone();
    let hub = RexHub::test_offline(move |_| {
        notified_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });

    let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<HostInputOp>();
    let (win_tx, mut win_rx) = tokio::sync::mpsc::unbounded_channel::<HostWindowOp>();
    let sess = SessionView { session_id: "s1".into(), label: "work".into(), revision: 5, active_window_id: Some("w0".into()), windows: vec![win("w0"), win("w1")] };
    {
        let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut host = HostRuntime::test_connected("local", HashMap::from([("s1".into(), sess)]));
        host.input_tx = Some(in_tx);
        host.window_tx = Some(win_tx);
        st.hosts.insert("local".into(), host);
    }

    // Without a pending create, clicking already-active `w0` is a no-op.
    hub.select_window("local", "s1", "w0");
    assert!(win_rx.try_recv().is_err());

    // With a pending create on `s1` (Astra #2), clicking `w0` MUST queue
    // `HostWindowOp::Focus { switch: true }` on `window_tx` (NOT `input_tx`, Astra #3 / Neon #1).
    hub.create_window("local", "s1", None, None, None);
    hub.select_window("local", "s1", "w0");
    assert!(in_rx.try_recv().is_err(), "window lifecycle/focus must stay off typing channel");
    assert!(matches!(win_rx.try_recv(), Ok(HostWindowOp::CreateWindow { ref session_id, .. }) if session_id == "s1"));
    match win_rx.try_recv() {
        Ok(HostWindowOp::Focus { session_id, switch, target }) => {
            assert_eq!(session_id, "s1");
            assert!(switch, "source-tab click while create is pending must force focus RPC");
            assert_eq!(target.window, "w0");
        }
        _ => panic!("expected HostWindowOp::Focus for source tab w0"),
    }

    // Retroactive reorder (Neon #2 / Astra #9): if `WindowCreated` already
    // installed `[w0, w1, w2]`, calling `PlacementGuard::set("w2", "w1")`
    // reorders `host.sessions["s1"]` immediately and notifies UI.
    {
        let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let sess = st.hosts.get_mut("local").unwrap().sessions.get_mut("s1").unwrap();
        sess.windows.push(win("w2"));
        sess.active_window_id = Some("w2".into());
    }
    let before_notifies = notified.load(std::sync::atomic::Ordering::SeqCst);
    let mut guard = PlacementGuard { inner: hub.inner.clone(), hk: "local".into(), sid: "s1".into(), token: None };
    guard.set("w2".into(), "w1".into());
    {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let order: Vec<&str> = st.hosts["local"].sessions["s1"].windows.iter().map(|w| w.window_id.as_str()).collect();
        assert_eq!(order, ["w0", "w2", "w1"]);
    }
    assert!(notified.load(std::sync::atomic::Ordering::SeqCst) > before_notifies, "retroactive reorder must notify UI");
    drop(guard);
    assert!(hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts["local"].pending_placements.is_empty());
}

#[test]
fn cwd_resolution_prefers_live_keeps_shell_fallback_and_filters_deleted() {
    let proc_snap = TerminalProcessSnapshot {
        foreground: Some(olo_rex_client::ProcessInfo { pid: 222, name: "vim".into(), cwd: Some("/work/sub".into()), ..Default::default() }),
        child: Some(olo_rex_client::ProcessInfo { pid: 111, name: "zsh".into(), cwd: Some("/work".into()), ..Default::default() }),
        ..Default::default()
    };
    // Retains BOTH foreground and distinct shell fallback candidates (Astra #13).
    assert_eq!(cwds_from_process(Some(&proc_snap)), vec!["/work/sub", "/work"]);
    assert_eq!(block_cwd_candidates("/cached/dir", Some(&proc_snap)), vec!["/cached/dir", "/work/sub", "/work"]);
    assert_eq!(block_cwd_candidates("", Some(&proc_snap)), vec!["/work/sub", "/work"]);

    // Kernel ` (deleted)` foreground CWD is skipped in favor of live shell CWD (Neon #9).
    let deleted_fg = TerminalProcessSnapshot {
        foreground: Some(olo_rex_client::ProcessInfo { pid: 222, name: "vim".into(), cwd: Some("/var/tmp/tmp123 (deleted)".into()), ..Default::default() }),
        child: Some(olo_rex_client::ProcessInfo { pid: 111, name: "zsh".into(), cwd: Some("/work".into()), ..Default::default() }),
        ..Default::default()
    };
    assert_eq!(cwds_from_process(Some(&deleted_fg)), vec!["/work"]);
    assert_eq!(block_cwd_candidates("/gone (deleted)", Some(&deleted_fg)), vec!["/work"]);
    assert!(block_cwd_candidates("", None).is_empty());

    // shell_opts_with_cwd preserves existing options and attaches cwd cleanly.
    let base = Some(json!({ "env": { "SSH_AUTH_SOCK": "/tmp/a" } }));
    let with = shell_opts_with_cwd(base.clone(), Some("/srv/app")).unwrap();
    assert_eq!(with["cwd"], "/srv/app");
    assert_eq!(with["env"]["SSH_AUTH_SOCK"], "/tmp/a");
    assert_eq!(shell_opts_with_cwd(base.clone(), None), base);
    assert_eq!(shell_opts_with_cwd(base.clone(), Some("")), base);

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        // Live host lookup beats stale cached `g.pwd`, keeping distinct shell fallback.
        let got = resolve_new_window_cwd_candidates(None, vec!["/stale/home".into()], || async { Some(vec!["/live/fg".into(), "/live/shell".into()]) }).await;
        assert_eq!(got, vec!["/live/fg", "/live/shell"]);

        // Explicit `cwd` skips live lookup and cached `g.pwd` entirely.
        let mut called = false;
        let got = resolve_new_window_cwd_candidates(Some("/explicit/dir".into()), vec!["/stale/home".into()], || {
            called = true;
            async { Some(vec!["/live/cd/dir".into()]) }
        })
        .await;
        assert_eq!(got, vec!["/explicit/dir"]);
        assert!(!called);

        // A confirmed unlink cannot send a new tab to a replacement.
        let got = resolve_new_window_cwd_candidates(None, vec!["/stale/home".into()], || async { Some(Vec::new()) }).await;
        assert!(got.is_empty());

        // Empty live lookup falls back to cached candidates.
        let got = resolve_new_window_cwd_candidates(None, vec!["/cached/fallback".into()], || async { None }).await;
        assert_eq!(got, vec!["/cached/fallback"]);
    });
}

#[test]
fn create_window_retry_allowlists_directory_rejections_and_uses_shell_fallback() {
    use olo_rex_client::{ApiError, RexError};
    let api_bad_cwd = RexError::Api(ApiError { code: "invalid_argument".into(), message: "cwd does not exist".into(), status: 400 });
    let api_invalid_cwd = RexError::Api(ApiError { code: "invalid_cwd".into(), message: "missing".into(), status: 400 });
    let api_not_found = RexError::Api(ApiError { code: "not_found".into(), message: "session gone".into(), status: 404 });
    let api_session_not_found = RexError::Api(ApiError { code: "session_not_found".into(), message: "session gone".into(), status: 404 });
    let api_window_limit = RexError::Api(ApiError { code: "resource_exhausted".into(), message: "window limit reached".into(), status: 429 });
    let api_internal = RexError::Api(ApiError { code: "internal".into(), message: "spawn failed".into(), status: 500 });
    let api_bad_other = RexError::Api(ApiError { code: "invalid_argument".into(), message: "invalid window_label".into(), status: 400 });

    assert!(should_retry_new_window_without_cwd(&api_bad_cwd, true));
    assert!(should_retry_new_window_without_cwd(&api_invalid_cwd, true));
    assert!(!should_retry_new_window_without_cwd(&api_bad_cwd, false));
    assert!(!should_retry_new_window_without_cwd(&api_not_found, true));
    assert!(!should_retry_new_window_without_cwd(&api_session_not_found, true));
    assert!(!should_retry_new_window_without_cwd(&api_window_limit, true));
    assert!(!should_retry_new_window_without_cwd(&api_internal, true));
    assert!(!should_retry_new_window_without_cwd(&api_bad_other, true));
    assert!(!should_retry_new_window_without_cwd(&RexError::Timeout, true));
    assert!(!should_retry_new_window_without_cwd(&RexError::Closed("eof".into()), true));
    assert!(!should_retry_new_window_without_cwd(&RexError::Io(std::io::Error::other("reset")), true));

    // Accurate timeout error copy (Astra #8 / Neon #7).
    assert!(timeout_problem_detail(true).contains("refreshed"));
    assert!(!timeout_problem_detail(false).contains("refreshed"));

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let base = Some(json!({ "env": { "SSH_AUTH_SOCK": "/sock" } }));

        // When foreground cwd is rejected as invalid directory, tries shell cwd
        // NEXT before falling back to server default (Astra #13).
        let mut seen_opts = Vec::new();
        let candidates = vec!["/fg/deleted".to_owned(), "/work/shell".to_owned()];
        let res = create_window_rpc_candidates(&candidates, base.clone(), |opts| {
            seen_opts.push(opts.clone());
            let attempt = seen_opts.len();
            async move {
                if attempt == 1 {
                    Err(RexError::Api(ApiError { code: "invalid_argument".into(), message: "working directory not found".into(), status: 400 }))
                } else {
                    Ok(olo_rex_client::RpcResult { seq: 1, payload: json!({ "window_id": "w-shell" }) })
                }
            }
        })
        .await;
        assert!(res.is_ok());
        assert_eq!(seen_opts.len(), 2);
        assert_eq!(seen_opts[0].as_ref().unwrap()["cwd"], "/fg/deleted");
        assert_eq!(seen_opts[1].as_ref().unwrap()["cwd"], "/work/shell");
        assert_eq!(seen_opts[1].as_ref().unwrap()["env"]["SSH_AUTH_SOCK"], "/sock");

        // If both candidates are rejected as bad directories, falls back to None (preserving base_opts).
        let mut seen_opts = Vec::new();
        let res = create_window_rpc_candidates(&candidates, base.clone(), |opts| {
            seen_opts.push(opts.clone());
            let attempt = seen_opts.len();
            async move {
                if attempt <= 2 {
                    Err(RexError::Api(ApiError { code: "invalid_cwd".into(), message: "no such directory".into(), status: 400 }))
                } else {
                    Ok(olo_rex_client::RpcResult { seq: 2, payload: json!({ "window_id": "w-default" }) })
                }
            }
        })
        .await;
        assert!(res.is_ok());
        assert_eq!(seen_opts.len(), 3);
        assert!(seen_opts[2].as_ref().unwrap().get("cwd").is_none());
        assert_eq!(seen_opts[2].as_ref().unwrap()["env"]["SSH_AUTH_SOCK"], "/sock");

        // Window limit, session_not_found, internal error, and Timeout MUST NOT retry (call count == 1; Astra #5).
        for err_factory in [
            || RexError::Api(ApiError { code: "resource_exhausted".into(), message: "window limit reached".into(), status: 429 }),
            || RexError::Api(ApiError { code: "session_not_found".into(), message: "session missing".into(), status: 404 }),
            || RexError::Api(ApiError { code: "internal".into(), message: "internal error".into(), status: 500 }),
            || RexError::Timeout,
        ] {
            let mut calls = 0usize;
            let res = create_window_rpc_candidates(&["/srv/app".to_owned()], base.clone(), |_opts| {
                calls += 1;
                let e = err_factory();
                async move { Err(e) }
            })
            .await;
            assert!(res.is_err());
            assert_eq!(calls, 1, "non-cwd error must never retry");
        }
    });
}

/// Resolve the concrete absolute path to the `rex` binary in the parent
/// before clearing `PATH` for the isolated child test process (Astra #15 / Neon #6).
fn resolve_rex_binary_abs() -> Option<PathBuf> {
    let candidate = olo_rex_client::find_rex_binary();
    if candidate.is_absolute() && candidate.is_file() {
        return Some(candidate);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).map(|d| d.join(&candidate)).find(|p| p.is_absolute() && p.is_file())
}

/// End-to-end live check driving the real `RexHub::create_window` against
/// an isolated scratch Rex server in its own private directory:
/// - Pane runs `/bin/bash --norc` (no OSC 7) and runs `cd project-sub`
///   after attach while cached `BlockRuntime::pwd` still holds stale `dir`.
/// - Drives real `RexHub::create_window` and asserts:
///   1. Placement immediately right of `w0` (`[w0, w_mid, w1]`).
///   2. Focus on `w_mid` and exactly 1 additional window.
///   3. New Tab follows a live folder whose name ends in ` (deleted)`.
///   4. `on_created` callback fires only after creation succeeds.
/// - Exercises rapid double `Cmd+T` producing left-to-right chaining.
/// - Exercises explicit stale/deleted `cwd` producing 1 usable shell tab.
#[test]
fn live_new_tab_placement_cwd_and_stale_dir_recovery() {
    const CASE: &str = "OLO_REX_CMD_T_CASE";
    const SCRATCH_ENV: &str = "OLO_REX_CMD_T_SCRATCH";
    const BIN_ENV: &str = "OLO_REX_CMD_T_BIN";
    const CHILD_SENTINEL: &str = "isolated-child-v1";

    if std::env::var_os(CASE).is_none() {
        let Some(rex_abs) = resolve_rex_binary_abs() else {
            eprintln!("skipping live Rex Cmd+T test: rex binary unavailable");
            return;
        };
        let scratch = match std::env::var_os("OLO_REX_TEST_DIR") {
            Some(root) => crate::test_dir::create(std::path::Path::new(&root), "cmd-", 6),
            None => crate::test_dir::with_limit("cmd-", 107 - "/agents/0000000000000000/sock".len()),
        };
        let dir = scratch.path().to_owned();
        assert!(dir.join("agents/0000000000000000/sock").as_os_str().len() <= 107, "OLO_REX_TEST_DIR leaves no room for the agent socket");

        let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "hub::tests::live_new_tab_placement_cwd_and_stale_dir_recovery", "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .env("HOME", &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_STATE_HOME", dir.join("state-home"))
            .env("TMPDIR", &dir)
            .env("REX_SERVER_SOCKET", dir.join("rex.sock"))
            .env("OLO_REX_AGENTS_DIR", dir.join("agents"))
            .env("OLO_REX_TEST_DIR", dir.parent().unwrap())
            .env(CASE, CHILD_SENTINEL)
            .env(SCRATCH_ENV, &dir)
            .env(BIN_ENV, &rex_abs)
            .current_dir(&dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            cmd.env("LD_LIBRARY_PATH", path);
        }
        // Drain both pipes as the child runs. A full pipe can block it before exit.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let status = rt.block_on(async {
            use tokio::io::AsyncReadExt;
            let mut child = cmd.kill_on_drop(true).spawn().expect("spawn isolated live Cmd+T test child");
            let mut stdout = child.stdout.take().unwrap();
            let mut stderr = child.stderr.take().unwrap();
            let collect = async { tokio::try_join!(child.wait(), stdout.read_to_end(&mut out), stderr.read_to_end(&mut err)) };
            match tokio::time::timeout(Duration::from_secs(45), collect).await {
                Ok(result) => Some(result.expect("collect live Cmd+T child output").0),
                Err(_) => {
                    let _ = child.kill().await;
                    None
                }
            }
        });
        let (out, err) = (String::from_utf8_lossy(&out), String::from_utf8_lossy(&err));
        let last_phase = err.lines().rev().find(|l| l.contains("[phase]")).unwrap_or("(no phase reported)");
        match status {
            Some(st) => assert!(st.success() && out.contains("1 passed"), "child failed ({st}) at {last_phase}\nstdout:\n{out}\nstderr:\n{err}"),
            None => panic!("isolated live Cmd+T test timed out after 45s at {last_phase}\nstdout:\n{out}\nstderr:\n{err}"),
        }
        return;
    }

    // Strict child isolation validation (Astra #14 & #15): reject accidental
    // direct entry with inherited env vars before touching any path.
    assert_eq!(std::env::var(CASE).as_deref(), Ok(CHILD_SENTINEL), "unexpected {CASE} value; refuse unisolated run");
    let root = PathBuf::from(std::env::var_os("OLO_REX_TEST_DIR").expect("missing scratch parent"));
    let dir = PathBuf::from(std::env::var_os(SCRATCH_ENV).expect("missing parent-issued scratch dir"));
    let home = PathBuf::from(std::env::var_os("HOME").expect("missing HOME"));
    let sock = PathBuf::from(std::env::var_os("REX_SERVER_SOCKET").expect("missing REX_SERVER_SOCKET"));
    let rex_bin = PathBuf::from(std::env::var_os(BIN_ENV).expect("missing parent-resolved rex binary"));
    assert!(dir.is_absolute() && dir.starts_with(&root) && dir.is_dir(), "scratch dir {} must be an existing directory inside {}", dir.display(), root.display());
    assert_eq!(home, dir, "HOME must equal parent-issued scratch dir");
    assert_eq!(sock, dir.join("rex.sock"), "REX_SERVER_SOCKET must live inside scratch dir");
    assert!(rex_bin.is_absolute() && rex_bin.is_file(), "parent-resolved rex binary missing: {}", rex_bin.display());

    eprintln!("[phase] server_starting");
    // A live folder can have the same name procfs gives an unlinked one.
    let sub_dir = dir.join("project-sub (deleted)");
    std::fs::create_dir_all(&sub_dir).expect("create sub_dir");
    let addr = format!("unix://{}", sock.display());
    let child = std::process::Command::new(&rex_bin)
        .args(["-S", &addr, "server", "run", "--listen", &addr, "--restore=false", "--state-dir"])
        .arg(dir.join("rex-state"))
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(dir.join("server.log")).expect("server.log"))
        .spawn()
        .expect("spawn scratch rex server");

    struct Fixture(std::process::Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut fixture = Fixture(child);

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let (ctrl, sid, w0, b0, w1) = rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(15), async {
                // Wait until the scratch server is actually accepting connections.
                tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        if tokio::net::UnixStream::connect(&sock).await.is_ok() {
                            return Ok::<(), String>(());
                        }
                        if let Some(status) = fixture.0.try_wait().map_err(|e| e.to_string())? {
                            let log = std::fs::read_to_string(dir.join("server.log")).unwrap_or_default();
                            return Err(format!("scratch rex exited {status}: {log}"));
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .map_err(|_| "scratch rex did not start listening".to_owned())??;
                eprintln!("[phase] server_listening");

                let ep = RexEndpoint::Unix(sock.clone());
                let (stream, host_hdr) = ep.connect_stream().await.map_err(|e| e.to_string())?;
                let (ctrl, _ev) = ControlClient::connect(stream, &host_hdr, olo_rex_client::ClientIdentity::olo_rex(Some("cmd-t-setup".into())), None).await.map_err(|e| e.to_string())?;

                // Start w0 with `/bin/bash --norc` (no OSC 7) in `dir`, then add w1 and focus w0.
                let created = ctrl.session_create(Some("tabs"), Some(json!({ "command": ["/bin/bash", "--norc"], "cwd": dir }))).await.map_err(|e| e.to_string())?;
                let sid = created.payload.get("session_id").and_then(Value::as_str).ok_or("missing session_id")?.to_owned();
                let att = ctrl.session_attach(&sid).await.map_err(|e| e.to_string())?;
                let w0 = att.payload.view.windows[0].window_id.clone();
                let b0 = att.payload.view.windows[0].all_blocks().next().ok_or("missing b0")?.block_id.clone();
                let w1 = ctrl.session_new_window(&sid, Some("W1"), Some(json!({ "command": ["/bin/bash", "--norc"], "cwd": dir }))).await.map_err(|e| e.to_string())?.payload["window_id"]
                    .as_str()
                    .ok_or("missing w1")?
                    .to_owned();
                ctrl.session_focus_window(&sid, &w0).await.map_err(|e| e.to_string())?;
                Ok::<_, String>((ctrl, sid, w0, b0, w1))
            })
            .await
            .expect("scratch Rex setup timed out")
        })
        .expect("scratch Rex setup failed");

    // Boot a real RexHub outside `rt.block_on` so its internal runtime
    // drops cleanly in a non-async context after `rt.block_on` returns.
    let changed = Arc::new(tokio::sync::Notify::new());
    let wake = changed.clone();
    let hub = RexHub::start(Settings::default(), TerminalTheme::default(), None, None, move |notice| {
        if matches!(notice, HubNotice::StateChanged) {
            wake.notify_one();
        }
    });
    let res: Result<(), String> = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), async {
            let bk0 = BlockKey { host_key: "local".into(), session_id: sid.clone(), block_id: b0.clone() };
            loop {
                let ready = {
                    let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.hosts.get("local").is_some_and(|h| h.window_tx.is_some() && h.sessions.get(&sid).is_some_and(|s| s.windows.len() == 2 && s.active_window_id.as_deref() == Some(w0.as_str())))
                        && st.blocks.contains_key(&bk0)
                };
                if ready {
                    break;
                }
                changed.notified().await;
            }
            eprintln!("[phase] hub_ready");

            // Change directory inside w0's non-OSC-7 shell to `sub_dir` and
            // wait until the host's live `terminal_process` reflects it.
            ctrl.terminal_write(&sid, &b0, &format!("cd {}\n", shell_quote(sub_dir.to_str().unwrap()))).await.map_err(|e| e.to_string())?;
            loop {
                if let Ok(proc_res) = ctrl.terminal_process(&sid, &b0).await
                    && proc_res.payload.child.as_ref().and_then(|child| child.cwd.as_deref()) == sub_dir.to_str()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            eprintln!("[phase] cd_complete");

            // Force cached `BlockRuntime::pwd` to the stale initial `dir` to
            // prove `RexHub::create_window` resolves live host CWD first!
            {
                let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(br) = st.blocks.get(&bk0) {
                    br.lock().unwrap_or_else(|e| e.into_inner()).pwd = dir.to_string_lossy().into_owned();
                }
            }

            // Drive the real `RexHub::create_window` entry point.
            let (created_tx, created_rx) = tokio::sync::oneshot::channel::<()>();
            hub.create_window(
                "local",
                &sid,
                None,
                None,
                Some(Box::new(move |_| {
                    let _ = created_tx.send(());
                })),
            );
            created_rx.await.map_err(|_| "on_created callback did not fire".to_owned())?;
            eprintln!("[phase] create_window_called");

            let server_view = ctrl.session_view(&sid).await.map_err(|e| e.to_string())?.payload;
            assert_eq!(server_view.windows.len(), 3, "expected exactly 1 new window");
            let w_mid = server_view.windows[1].window_id.clone();
            let mid_block = server_view.windows[1].all_blocks().next().ok_or("missing mid block")?.block_id.clone();
            let order: Vec<&str> = server_view.windows.iter().map(|w| w.window_id.as_str()).collect();
            assert_eq!(order, [w0.as_str(), w_mid.as_str(), w1.as_str()]);
            assert_eq!(server_view.active_window_id.as_deref(), Some(w_mid.as_str()));

            // Hub state matches server order and focus.
            {
                let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let hub_view = st.hosts.get("local").and_then(|h| h.sessions.get(&sid)).ok_or("missing hub session")?;
                let hub_order: Vec<&str> = hub_view.windows.iter().map(|w| w.window_id.as_str()).collect();
                assert_eq!(hub_order, [w0.as_str(), w_mid.as_str(), w1.as_str()]);
                assert_eq!(hub_view.active_window_id.as_deref(), Some(w_mid.as_str()));
            }

            // Verify the new tab's shell is running in `sub_dir` (not stale `dir`).
            let mut observed_cwd = None;
            for _ in 0..40 {
                if let Ok(proc_res) = ctrl.terminal_process(&sid, &mid_block).await {
                    observed_cwd = proc_res.payload.child.and_then(|child| child.cwd);
                    if observed_cwd.as_deref() == sub_dir.to_str() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(observed_cwd.as_deref(), sub_dir.to_str());

            // Rapid double Cmd+T from `w_mid` produces left-to-right order `[w0, w_mid, r1, r2, w1]` (Astra #2 / Neon #3).
            let (r1_tx, r1_rx) = tokio::sync::oneshot::channel::<()>();
            let (r2_tx, r2_rx) = tokio::sync::oneshot::channel::<()>();
            hub.create_window(
                "local",
                &sid,
                Some(sub_dir.to_string_lossy().into_owned()),
                None,
                Some(Box::new(move |_| {
                    let _ = r1_tx.send(());
                })),
            );
            hub.create_window(
                "local",
                &sid,
                Some(sub_dir.to_string_lossy().into_owned()),
                None,
                Some(Box::new(move |_| {
                    let _ = r2_tx.send(());
                })),
            );
            r1_rx.await.map_err(|_| "rapid create #1 did not finish".to_owned())?;
            r2_rx.await.map_err(|_| "rapid create #2 did not finish".to_owned())?;
            let after_rapid = ctrl.session_view(&sid).await.map_err(|e| e.to_string())?.payload;
            assert_eq!(after_rapid.windows.len(), 5, "rapid double Cmd+T must add exactly 2 tabs");
            assert_eq!(after_rapid.windows[0].window_id, w0);
            assert_eq!(after_rapid.windows[1].window_id, w_mid);
            assert_eq!(after_rapid.windows[4].window_id, w1);
            // Active window should be the second rapid tab (at index 3, right of index 2).
            assert_eq!(after_rapid.active_window_id.as_deref(), Some(after_rapid.windows[3].window_id.as_str()));
            eprintln!("[phase] rapid_double_checked");

            // Verify explicit stale/deleted `cwd` still creates exactly 1 usable tab via RexHub::create_window.
            let stale = dir.join("deleted-dir-does-not-exist");
            let (stale_tx, stale_rx) = tokio::sync::oneshot::channel::<()>();
            hub.create_window(
                "local",
                &sid,
                Some(stale.to_string_lossy().into_owned()),
                None,
                Some(Box::new(move |_| {
                    let _ = stale_tx.send(());
                })),
            );
            stale_rx.await.map_err(|_| "stale cwd create_window did not complete".to_owned())?;
            let after_stale = ctrl.session_view(&sid).await.map_err(|e| e.to_string())?.payload;
            assert_eq!(after_stale.windows.len(), 6, "stale cwd create must add exactly 1 tab");
            let stale_win = after_stale.active_window().ok_or("missing active stale window")?;
            let stale_block = stale_win.all_blocks().next().ok_or("missing stale block")?.block_id.clone();
            let mut stale_has_shell = false;
            for _ in 0..40 {
                if let Ok(proc_res) = ctrl.terminal_process(&sid, &stale_block).await
                    && cwd_from_process(Some(&proc_res.payload)).is_some()
                {
                    stale_has_shell = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(stale_has_shell, "tab created after stale cwd should have a running shell");
            eprintln!("[phase] done");
            Ok(())
        })
        .await
        .expect("scratch Rex cmd-t test timed out")
    });
    res.expect("live new tab placement & cwd test failed");
}

fn test_inner_with_state(state: Arc<Mutex<HubState>>, rt: &tokio::runtime::Runtime) -> (Arc<RexHubInner>, Arc<Mutex<Vec<HubNotice>>>) {
    let notices: Arc<Mutex<Vec<HubNotice>>> = Arc::new(Mutex::new(Vec::new()));
    let notices_cb = notices.clone();
    let notify: Arc<dyn Fn(HubNotice) + Send + Sync> = Arc::new(move |n| {
        notices_cb.lock().unwrap().push(n);
    });
    let ui_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let opener = Arc::new(crate::screens_sock::HubScreenOpener::new(state.clone(), notify.clone(), ui_ready.clone()));
    let state_res = state.clone();
    let resolver = Arc::new(move |hk: &str, pane: &olo_rex_link::screen_wire::OwnerPane| crate::screens_sock::resolve_controlled_by_in_hub(&state_res, hk, pane));
    let screens_service = crate::screens_sock::ScreensService::new(PathBuf::new(), PathBuf::new(), 0, opener, resolver, None, None);
    let inner = Arc::new(RexHubInner {
        state,
        ssh_pool: Arc::new(SshSessionPool::default()),
        askpass: None,
        notify,
        spares: Mutex::new(HashMap::new()),
        stream_gen: std::sync::atomic::AtomicU64::new(0),
        stream_network: tokio::sync::watch::channel(()).0,
        streams_left: Mutex::new(HashMap::new()),
        listeners: Mutex::new(HashMap::new()),
        shown_sessions: Mutex::new(HashMap::new()),
        agent_socks: Mutex::new(HashMap::new()),
        agent_reconcile: Mutex::new(()),
        agent_watchers: Mutex::new(HashMap::new()),
        agent_watcher_gen: std::sync::atomic::AtomicU64::new(0),
        agent_net_gen: tokio::sync::watch::channel(0).0,
        bridge_calls: Default::default(),
        run_jobs: crate::bridge_run::RunJobs::new(),
        run_approvals: crate::bridge_run::RunApprovals::new(|| {}, || {}),
        keeping: Mutex::new(HashMap::new()),
        agents_following: Mutex::new(HashMap::new()),
        screens_service,
        rt_handle: rt.handle().clone(),
        ui_ready,
        demo_mode: true,
        desktop_screens_watch: Mutex::new(None),
    });
    (inner, notices)
}

fn attention_events(notices: &Arc<Mutex<Vec<HubNotice>>>) -> Vec<(Target, String, String)> {
    notices
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| match n {
            HubNotice::Attention { target, title, body, .. } => Some((target.clone(), title.clone(), body.clone())),
            _ => None,
        })
        .collect()
}

fn attention_titles(notices: &Arc<Mutex<Vec<HubNotice>>>) -> Vec<(Target, String)> {
    attention_events(notices).into_iter().map(|(t, title, _)| (t, title)).collect()
}

fn mk_test_subagent(id: &str, parent_win: &str, minded_by: Option<&str>, shared_minder: bool, minds: Option<&str>, role: Option<&str>, name: Option<&str>) -> crate::subagents::NativeSubagent {
    crate::subagents::NativeSubagent {
        id: id.to_owned(),
        name: name.map(str::to_owned),
        host_key: "local".into(),
        session_id: "s1".into(),
        window_id: format!("win-{id}"),
        block_id: format!("blk-{id}"),
        parent_window_id: parent_win.to_owned(),
        parent_block_id: None,
        cli: crate::subagents::AgentCli::Agy,
        model: "m".into(),
        effort: "high".into(),
        title: name.unwrap_or(id).to_owned(),
        role: role.map(str::to_owned),
        cwd: None,
        resume_id: None,
        cli_session_id: None,
        transcript_path: None,
        desktop_policy: crate::subagents::DesktopPolicy::None,
        stream_mode: false,
        started_at: 1,
        exited_at: None,
        exit_code: None,
        last_pid: None,
        created_rev: 0,
        seen_live: true,
        exited_by_sync: false,
        session_confidence: None,
        add_dirs: Vec::new(),
        command: Vec::new(),
        minds: minds.map(str::to_owned),
        minded_by: minded_by.map(str::to_owned),
        shared_minder,
        tab: false,
    }
}

/// The tab in front, looked at, has nothing unread left: not the
/// pane beside the one with the keyboard (a bell there kept the
/// tab's dot lit for good), nor its child tabs' panes, whose news
/// the dot is lit for too. Another tab's stays unread.
#[test]
fn seeing_a_split_tab_cancels_held_notices_only_for_its_panes() {
    use olo_rex_client::{BlockInfo, LayerView, WindowView};
    let mut state = HubState::test_empty();
    let key = |id: &str| BlockKey { host_key: "local".into(), session_id: "studio".into(), block_id: id.into() };
    let tab = |id: &str, ids: &[&str]| WindowView {
        window_id: id.into(),
        layers: vec![LayerView { blocks: ids.iter().map(|id| BlockInfo { block_id: (*id).into(), ..Default::default() }).collect(), ..Default::default() }],
        ..Default::default()
    };
    let session = SessionView { session_id: "studio".into(), active_window_id: Some("work".into()), windows: vec![tab("work", &["a", "b"]), tab("other", &["c"])], ..Default::default() };
    for id in ["a", "b", "c"] {
        let mut pane = BlockRuntime::new(40, 12, &TerminalTheme::default());
        pane.agent_activity = AgentActivity::Blocked;
        pane.marked_unread(Some(AgentActivity::Blocked));
        let notice = PendingPaneNotice { title: "Waiting".into(), body: String::new(), kind: olo_kit::notify::NoteKind::Important };
        let held = HeldPaneNotice { owner: None, notice, activity: Some(AgentActivity::Blocked), blocked_gen: Some(pane.blocked_gen), seq: 1, timer: None };
        state.held_pane_notices.insert(key(id), vec![held]);
        state.blocks.insert(key(id), Arc::new(Mutex::new(pane)));
    }
    assert_eq!(state.seen_in_tab("local", &session, false), [key("a"), key("b")]);
    assert!(state.seen_in_tab("local", &session, false).is_empty());
    for id in ["a", "b", "c"] {
        let pane = state.blocks[&key(id)].lock().unwrap();
        assert_eq!(pane.unread, id == "c");
        assert_eq!(state.held_pane_notices.contains_key(&key(id)), id == "c");
        assert_eq!(pane.delivered_blocked_gen == Some(pane.blocked_gen), id != "c");
    }
}

#[test]
fn the_tab_in_front_is_seen_whole() {
    let bk = |block_id: &str| BlockKey { host_key: "local".into(), session_id: "s1".into(), block_id: block_id.into() };
    let pane = |id: &str| olo_rex_client::BlockInfo { block_id: id.into(), ..Default::default() };
    let window = |id: &str, panes: &[&str]| olo_rex_client::WindowView {
        window_id: id.into(),
        label: id.into(),
        focused_block_id: panes.first().map(|p| (*p).to_owned()),
        zoomed_block_id: None,
        layers: vec![olo_rex_client::LayerView {
            layer_id: "l1".into(),
            kind: "tiled".into(),
            bounds: [0.0, 0.0, 1.0, 1.0],
            state: None,
            layout: None,
            blocks: panes.iter().map(|p| pane(p)).collect(),
        }],
        ..Default::default()
    };
    let mut st = HubState::test_empty();
    // A lead's tab of two panes with a child under it and a grandchild under that; and another tab.
    st.subagents.register(mk_test_subagent("child", "win-lead", None, false, None, None, Some("builder")));
    st.subagents.register(mk_test_subagent("grand", "win-child", None, false, None, None, Some("helper")));
    let sess = |active: &str| SessionView {
        session_id: "s1".into(),
        label: "work".into(),
        revision: 1,
        active_window_id: Some(active.into()),
        windows: vec![window("win-lead", &["lead", "board"]), window("win-child", &["blk-child"]), window("win-grand", &["blk-grand"]), window("win-other", &["other"])],
    };
    let all = ["lead", "board", "blk-child", "blk-grand", "other"];
    let mark = |st: &HubState| {
        for id in all {
            st.blocks.get(&bk(id)).unwrap().lock().unwrap().marked_unread(None);
        }
    };
    for id in all {
        st.blocks.insert(bk(id), Arc::new(Mutex::new(BlockRuntime::new(80, 24, &TerminalTheme::default()))));
    }
    let unread = |st: &HubState| all.into_iter().filter(|id| st.blocks.get(&bk(id)).unwrap().lock().unwrap().unread).collect::<Vec<_>>();

    mark(&st);
    assert!(st.tab_seen("local", &sess("win-lead")));
    assert_eq!(unread(&st), ["other"], "the pane beside it and its children's are seen with it");
    assert!(!st.tab_seen("local", &sess("win-lead")), "nothing left to see");
    // (With a child's tab in front, it is the same tab of the strip: its parent's.)
    mark(&st);
    assert!(st.tab_seen("local", &sess("win-grand")));
    assert_eq!(unread(&st), ["other"]);
    // The other tab in front: its own alone.
    mark(&st);
    assert!(st.tab_seen("local", &sess("win-other")));
    assert_eq!(unread(&st), ["lead", "board", "blk-child", "blk-grand"]);
}

#[test]
fn minded_subagent_notifications_suppressed_by_default_and_configurable() {
    let bk = |block_id: &str| BlockKey { host_key: "local".into(), session_id: "s1".into(), block_id: block_id.into() };
    let mut st = HubState::test_empty();
    st.agents_told.insert("local".into());

    // Service-managed shared minder under lead, with assigned worker and unassigned grandchild.
    st.subagents.register(mk_test_subagent("m-shared", "win-lead", None, true, None, Some("minder"), Some("shared")));
    st.subagents.register(mk_test_subagent("b-shared", "win-m-shared", Some("m-shared"), false, None, None, Some("builder-1")));
    st.subagents.register(mk_test_subagent("g-shared", "win-b-shared", None, false, None, None, Some("grandchild")));
    // Legacy launcher-managed tab minder: strict default name AND custom `--name supervisor --role tab-minder`.
    st.subagents.register(mk_test_subagent("m-agy", "win-lead", None, false, None, None, Some("minder")));
    st.subagents.register(mk_test_subagent("b-agy", "win-m-agy", None, false, None, None, Some("builder-2")));
    st.subagents.register(mk_test_subagent("m-agy-2", "win-lead", None, false, None, None, Some("minder-2")));
    st.subagents.register(mk_test_subagent("b-agy-2", "win-m-agy-2", None, false, None, None, Some("builder-2b")));
    st.subagents.register(mk_test_subagent("m-super", "win-lead", None, false, None, Some("tab-minder"), Some("supervisor")));
    st.subagents.register(mk_test_subagent("b-super", "win-m-super", None, false, None, None, Some("builder-super")));
    // Explicit non-minder role (`--role reviewer`) overrides a title of "Minder" (Astra #4).
    let mut reviewer = mk_test_subagent("b-reviewer", "win-lead", None, false, None, Some("reviewer"), Some("review"));
    reviewer.title = "Minder".into();
    st.subagents.register(reviewer);
    st.subagents.register(mk_test_subagent("b-under-reviewer", "win-b-reviewer", None, false, None, None, Some("helper-rev")));
    // Nested minder under a tab minder: the nested minder's own failure MUST still notify.
    st.subagents.register(mk_test_subagent("m-nested", "win-b-super", None, true, None, Some("minder"), Some("nested-shared")));
    // Legacy 1:1 minder (`minds: Some("b-legacy")`).
    st.subagents.register(mk_test_subagent("b-legacy", "win-lead", None, false, None, None, Some("legacy-worker")));
    st.subagents.register(mk_test_subagent("m-legacy", "win-b-legacy", None, false, Some("b-legacy"), Some("minder"), Some("m-legacy")));
    // Exited minder + dangling/pruned minder ID: neither may suppress.
    let mut dead_minder = mk_test_subagent("m-dead", "win-lead", None, true, None, Some("minder"), Some("minder-old"));
    dead_minder.exited_at = Some(10);
    st.subagents.register(dead_minder);
    st.subagents.register(mk_test_subagent("b-orphaned", "win-m-dead", Some("m-dead"), false, None, None, Some("orphaned")));
    st.subagents.register(mk_test_subagent("b-dangling", "win-lead", Some("m-pruned-gone"), false, None, None, Some("dangling")));
    // Descriptive worker names/titles starting with or containing "minder" must NOT be mistaken for minders.
    st.subagents.register(mk_test_subagent("b-fix", "win-lead", None, false, None, None, Some("fix-minder")));
    st.subagents.register(mk_test_subagent("b-under-fix", "win-b-fix", None, false, None, None, Some("helper-1")));
    st.subagents.register(mk_test_subagent("b-prefix", "win-lead", None, false, None, None, Some("minder-fix")));
    st.subagents.register(mk_test_subagent("b-under-prefix", "win-b-prefix", None, false, None, None, Some("helper-2")));
    let mut titled_worker = mk_test_subagent("b-titled", "win-lead", None, false, None, None, Some("notes"));
    titled_worker.title = "Minder notifications".into();
    st.subagents.register(titled_worker);
    st.subagents.register(mk_test_subagent("b-under-titled", "win-b-titled", None, false, None, None, Some("helper-3")));

    // Positive cases: genuinely watched by a live minder.
    for id in ["blk-b-shared", "blk-b-agy", "blk-b-agy-2", "blk-b-super", "blk-b-legacy"] {
        assert!(st.is_minded_subagent(&bk(id)), "{id} should be minded");
        assert!(!st.allows_pane_notice(&bk(id)), "{id} should be suppressed by default");
    }
    // Negative cases: lead, unassigned shared-minder grandchild, explicit non-minder role with "Minder" title,
    // minders (including nested), exited/dangling minders, descriptive "minder-*" builders.
    for id in [
        "blk-lead",
        "blk-g-shared",
        "blk-b-reviewer",
        "blk-b-under-reviewer",
        "blk-m-shared",
        "blk-m-agy",
        "blk-m-super",
        "blk-m-nested",
        "blk-m-legacy",
        "blk-b-orphaned",
        "blk-b-dangling",
        "blk-b-fix",
        "blk-b-under-fix",
        "blk-b-prefix",
        "blk-b-under-prefix",
        "blk-b-titled",
        "blk-b-under-titled",
    ] {
        assert!(!st.is_minded_subagent(&bk(id)), "{id} must NOT be suppressed");
        assert!(st.allows_pane_notice(&bk(id)), "{id} should notify by default");
    }

    // Strict label checks.
    assert!(is_minder_label("minder") && is_minder_label("Minder 2") && is_minder_label("minder-2") && is_minder_label("minder2"));
    assert!(!is_minder_label("minder-fix") && !is_minder_label("minder-notes") && !is_minder_label("Minder notifications"));

    // Same `block_id` in another session (`s2`) MUST NOT match `s1`'s minded worker (Astra #7 / Neon #3).
    let other_session_bk = BlockKey { host_key: "local".into(), session_id: "s2".into(), block_id: "blk-b-shared".into() };
    assert!(!st.has_subagent_record(&other_session_bk));
    assert!(!st.is_minded_subagent(&other_session_bk));
    assert!(st.allows_pane_notice(&other_session_bk));

    // Independent agent in a sibling split pane of a minded worker's tab MUST still notify.
    let mk_block = |id: &str| BlockInfo {
        block_id: id.to_owned(),
        label: id.to_owned(),
        creator_name: "com.superlogical.terminal".into(),
        flavor: "com.superlogical.terminal".into(),
        host_id: "local".into(),
        owner: None,
        ..Default::default()
    };
    let split_session = SessionView {
        revision: 1,
        session_id: "s1".into(),
        label: "work".into(),
        windows: vec![olo_rex_client::WindowView {
            window_id: "win-b-shared".into(),
            label: "builder-1".into(),
            focused_block_id: Some("blk-b-shared".into()),
            zoomed_block_id: None,
            layers: vec![olo_rex_client::LayerView {
                layer_id: "layer-1".into(),
                kind: "tiled".into(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: Some("normal".into()),
                layout: None,
                blocks: vec![mk_block("blk-b-shared"), mk_block("blk-b-shared-split")],
            }],
            ..Default::default()
        }],
        active_window_id: Some("win-b-shared".into()),
    };
    st.hosts.insert("local".into(), HostRuntime::test_connected("local", HashMap::from([("s1".into(), split_session)])));
    assert!(!st.is_minded_subagent(&bk("blk-b-shared-split")), "independent sibling split pane must not inherit minded suppression");

    // Disconnected agents follower (`!agents_told`): cached rows are unconfirmed and must NOT suppress.
    st.agents_told.remove("local");
    assert!(!st.is_minded_subagent(&bk("blk-b-shared")));
    assert!(st.allows_pane_notice(&bk("blk-b-shared")));
    st.agents_told.insert("local".into());

    // All-three-off consistency: `minded_subagents = true` with `blocked = done = failed = false` must NOT allow minded notices while UI checkbox is disabled.
    st.settings.notices = crate::settings::Notices { blocked: false, done: false, failed: false, minded_subagents: true };
    assert!(!st.allows_pane_notice(&bk("blk-b-shared")));
    // Enabling any trigger + `minded_subagents = true` allows minded notices.
    st.settings.notices.blocked = true;
    assert!(st.allows_pane_notice(&bk("blk-b-shared")));
}

#[test]
fn minded_subagent_dispatch_detach_race_apc_and_bridge_end_to_end() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let bk = |block_id: &str| BlockKey { host_key: "local".into(), session_id: "s1".into(), block_id: block_id.into() };
    let mk_block = |id: &str| BlockInfo {
        block_id: id.to_owned(),
        label: id.to_owned(),
        creator_name: "com.superlogical.terminal".into(),
        flavor: "com.superlogical.terminal".into(),
        host_id: "local".into(),
        owner: None,
        ..Default::default()
    };
    let session = SessionView {
        revision: 1,
        session_id: "s1".into(),
        label: "work".into(),
        windows: vec![olo_rex_client::WindowView {
            window_id: "win-1".into(),
            label: "work".into(),
            focused_block_id: Some("blk-lead".into()),
            zoomed_block_id: None,
            layers: vec![olo_rex_client::LayerView {
                layer_id: "layer-1".into(),
                kind: "tiled".into(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: Some("normal".into()),
                layout: None,
                blocks: vec![mk_block("blk-lead"), mk_block("blk-b1"), mk_block("blk-fresh-minded"), mk_block("blk-fresh-unminded"), mk_block("blk-fresh-lead")],
            }],
            ..Default::default()
        }],
        active_window_id: Some("win-1".into()),
    };
    let mut host = HostRuntime::test_connected("local", HashMap::from([("s1".into(), session)]));
    host.session_summaries.push(SessionSummary { session_id: "s1".into(), label: "work".into() });

    let mut st = HubState::test_empty();
    st.agents_told.insert("local".into());
    st.agents_follow_gen.insert("local".into(), 1);
    st.hosts.insert("local".into(), host);
    st.subagents.register(mk_test_subagent("m1", "win-lead", None, true, None, Some("minder"), Some("shared")));
    st.subagents.register(mk_test_subagent("b1", "win-m1", Some("m1"), false, None, None, Some("worker")));

    // Established blocks (older than NEW_PANE_OWNERSHIP_GRACE) vs brand-new blocks.
    let old_time = Instant::now() - Duration::from_secs(5);
    for id in ["blk-lead", "blk-b1"] {
        let mut br = BlockRuntime::new(80, 24, &TerminalTheme::default());
        br.created_at = old_time;
        st.blocks.insert(bk(id), Arc::new(Mutex::new(br)));
    }
    for id in ["blk-fresh-minded", "blk-fresh-unminded", "blk-fresh-lead"] {
        st.blocks.insert(bk(id), Arc::new(Mutex::new(BlockRuntime::new(80, 24, &TerminalTheme::default()))));
    }

    let state = Arc::new(Mutex::new(st));
    let (inner, notices) = test_inner_with_state(state.clone(), &rt);
    let status = |state: &str, msg: &str| StatusUpdate::parse("program_status_changed", &json!({ "id": "agy", "record": { "state": state, "msg": msg } })).unwrap();
    let agent_frame = |entry: crate::subagents::NativeSubagent| {
        serde_json::to_string(&olo_rex_link::agents::wire::Frame::Agent {
            agent: Box::new(olo_rex_link::agents::wire::AgentView { entry, state: olo_rex_link::agents::SubagentLiveState::Working, summary: None, codex_turn: false }),
        })
        .unwrap()
    };

    // 1. Minded worker blocks -> suppressed, unread/activity updated, `delivered_blocked_gen` left unset.
    let b1_br = state.lock().unwrap().blocks.get(&bk("blk-b1")).unwrap().clone();
    let cand = {
        let rules = state.lock().unwrap().settings.notices;
        let mut g = b1_br.lock().unwrap();
        let c = apply_program_status(&mut g, 1, status("blocked", "approve rm?"), rules);
        assert!(g.unread && g.agent_activity == AgentActivity::Blocked);
        c.unwrap()
    };
    inner.dispatch_pane_notice(&bk("blk-b1"), cand.2.to_owned(), cand.3, cand.4, Some(cand.0), Some(cand.1));
    assert!(attention_titles(&notices).is_empty(), "minded worker approval must be suppressed");

    // 2. Minder detaches while the approval is STILL open (`Frame::Agent` with `minded_by: None`) -> pending approval delivered ONCE!
    let frame = agent_frame(mk_test_subagent("b1", "win-lead", None, false, None, None, Some("worker")));
    inner.agents_frame_for_gen("local", 1, &frame);
    assert_eq!(attention_events(&notices), vec![(Target::Pane(bk("blk-b1")), "work · Agent blocked".to_owned(), "approve rm?".to_owned())]);
    notices.lock().unwrap().clear();
    // A second ownership frame must NOT re-deliver the same approval.
    inner.agents_frame_for_gen("local", 1, &frame);
    assert!(attention_titles(&notices).is_empty());

    // Re-attach minder to b1 for APC & bridge tests.
    inner.agents_frame_for_gen("local", 1, &agent_frame(mk_test_subagent("b1", "win-m1", Some("m1"), false, None, None, Some("worker"))));

    // 3. `handle_inline_apc` (ChildExited & Unknown) suppressed for minded worker, delivered for lead, and still suppressed when all-three-off + minded_subagents=true.
    inner.handle_inline_apc(&bk("blk-b1"), InlineApc::ChildExited { exit_code: 0 });
    inner.handle_inline_apc(&bk("blk-b1"), InlineApc::Unknown(json!({ "title": "Done", "body": "ok" })));
    assert!(attention_titles(&notices).is_empty(), "minded APC notices suppressed by default");
    state.lock().unwrap().settings.notices = crate::settings::Notices { blocked: false, done: false, failed: false, minded_subagents: true };
    inner.handle_inline_apc(&bk("blk-b1"), InlineApc::ChildExited { exit_code: 1 });
    assert!(attention_titles(&notices).is_empty(), "all-three-off with minded_subagents=true still suppresses minded APC notices");
    state.lock().unwrap().settings.notices = crate::settings::Notices { blocked: true, done: false, failed: false, minded_subagents: true };
    inner.handle_inline_apc(&bk("blk-b1"), InlineApc::ChildExited { exit_code: 0 });
    assert_eq!(attention_titles(&notices), vec![(Target::Pane(bk("blk-b1")), "work · Process exited".to_owned())]);
    notices.lock().unwrap().clear();
    state.lock().unwrap().settings.notices = crate::settings::Notices::default();

    // 4. `bridge_notice`: pane-targeted respects minded suppression; session-only and host-only keep existing scope.
    inner.bridge_notice("local", Some("s1"), Some("blk-b1"), &json!({ "title": "Ping", "body": "hi" }));
    assert!(attention_titles(&notices).is_empty(), "pane-targeted bridge_notice suppressed for minded subagent");
    inner.bridge_notice("local", Some("s1"), None, &json!({ "title": "Session", "body": "hi" }));
    inner.bridge_notice("local", None, None, &json!({ "title": "Host", "body": "hi" }));
    assert_eq!(
        attention_titles(&notices),
        vec![(Target::Session { host_key: "local".into(), session_id: "s1".into() }, "work · Session".to_owned()), (Target::Host("local".into()), "local · Host".to_owned())]
    );
    notices.lock().unwrap().clear();
    state.lock().unwrap().settings.notices.minded_subagents = true;
    inner.bridge_notice("local", Some("s1"), Some("blk-b1"), &json!({ "title": "Ping", "body": "hi" }));
    assert_eq!(attention_titles(&notices), vec![(Target::Pane(bk("blk-b1")), "work · Ping".to_owned())]);
    notices.lock().unwrap().clear();
    state.lock().unwrap().settings.notices.minded_subagents = false;

    // 5. Newly started pane race (status BEFORE Frame::Agent):
    //    (a) Minded worker + titled inline APC during hold: APC must NOT erase the held approval;
    //        when Frame::Agent confirms minded both are suppressed; if minder then detaches while
    //        still blocked, the approval is still delivered once (Astra #1)!
    let _guard = rt.enter();
    {
        let (br, rules) = {
            let st = state.lock().unwrap();
            (st.blocks.get(&bk("blk-fresh-minded")).unwrap().clone(), st.settings.notices)
        };
        let c = apply_program_status(&mut br.lock().unwrap(), 1, status("blocked", "early ask"), rules).unwrap();
        inner.dispatch_pane_notice(&bk("blk-fresh-minded"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
    }
    inner.handle_inline_apc(&bk("blk-fresh-minded"), InlineApc::Unknown(json!({ "title": "Progress", "body": "still thinking" })));
    assert!(attention_titles(&notices).is_empty(), "newly seen pane held awaiting ownership");
    inner.agents_frame_for_gen("local", 1, &agent_frame(mk_test_subagent("fresh-minded", "win-m1", Some("m1"), false, None, None, Some("fresh-minded"))));
    assert!(attention_titles(&notices).is_empty(), "held notices suppressed once Frame::Agent confirms minded");
    // Now minder detaches while `early ask` is still open -> approval MUST be delivered once!
    inner.agents_frame_for_gen("local", 1, &agent_frame(mk_test_subagent("fresh-minded", "win-lead", None, false, None, None, Some("fresh-minded"))));
    assert_eq!(attention_events(&notices), vec![(Target::Pane(bk("blk-fresh-minded")), "work · Agent blocked".to_owned(), "early ask".to_owned())]);
    notices.lock().unwrap().clear();

    //    (b) Unminded worker: held while unresolved + APC during hold -> BOTH delivered when Frame::Agent confirms unminded!
    {
        let (br, rules) = {
            let st = state.lock().unwrap();
            (st.blocks.get(&bk("blk-fresh-unminded")).unwrap().clone(), st.settings.notices)
        };
        let c = apply_program_status(&mut br.lock().unwrap(), 1, status("blocked", "unminded ask"), rules).unwrap();
        inner.dispatch_pane_notice(&bk("blk-fresh-unminded"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
    }
    inner.handle_inline_apc(&bk("blk-fresh-unminded"), InlineApc::Unknown(json!({ "title": "Note", "body": "extra" })));
    assert!(attention_titles(&notices).is_empty());
    inner.agents_frame_for_gen("local", 1, &agent_frame(mk_test_subagent("fresh-unminded", "win-lead", None, false, None, None, Some("fresh-unminded"))));
    assert_eq!(
        attention_events(&notices),
        vec![
            (Target::Pane(bk("blk-fresh-unminded")), "work · Agent blocked".to_owned(), "unminded ask".to_owned()),
            (Target::Pane(bk("blk-fresh-unminded")), "work · Note".to_owned(), "extra".to_owned()),
        ]
    );
    notices.lock().unwrap().clear();

    //    (c) Established lead pane (older than grace): emitted immediately without holding.
    inner.dispatch_pane_notice(&bk("blk-lead"), "Agent failed".into(), "boom".into(), olo_kit::notify::NoteKind::Error, Some(AgentActivity::Error), None);
    assert_eq!(attention_titles(&notices), vec![(Target::Pane(bk("blk-lead")), "work · Agent failed".to_owned())]);
}

#[test]
fn minded_subagent_stale_blocked_snapshot_visibility_follower_and_timer_regressions() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let bk = |sid: &str, bid: &str| BlockKey { host_key: "local".into(), session_id: sid.into(), block_id: bid.into() };
    let mk_block = |id: &str| BlockInfo {
        block_id: id.to_owned(),
        label: id.to_owned(),
        creator_name: "com.superlogical.terminal".into(),
        flavor: "com.superlogical.terminal".into(),
        host_id: "local".into(),
        owner: None,
        ..Default::default()
    };
    let mk_session = |sid: &str, label: &str, bids: &[&str]| SessionView {
        revision: 1,
        session_id: sid.into(),
        label: label.into(),
        windows: vec![olo_rex_client::WindowView {
            window_id: format!("win-{sid}"),
            label: label.into(),
            focused_block_id: bids.first().map(|s| (*s).to_owned()),
            zoomed_block_id: None,
            layers: vec![olo_rex_client::LayerView {
                layer_id: "layer-1".into(),
                kind: "tiled".into(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                state: Some("normal".into()),
                layout: None,
                blocks: bids.iter().map(|b| mk_block(b)).collect(),
            }],
            ..Default::default()
        }],
        active_window_id: Some(format!("win-{sid}")),
    };
    let s1 = mk_session("s1", "work", &["blk-w1", "blk-w2", "blk-w3", "blk-w4", "blk-tabw", "blk-vis", "blk-timer", "blk-same"]);
    let s2 = mk_session("s2", "other", &["blk-same"]);
    let mut host = HostRuntime::test_connected("local", HashMap::from([("s1".into(), s1), ("s2".into(), s2)]));
    host.session_summaries.push(SessionSummary { session_id: "s1".into(), label: "work".into() });
    host.session_summaries.push(SessionSummary { session_id: "s2".into(), label: "other".into() });

    let base = Instant::now();
    let old = base - Duration::from_secs(5);
    let mut st = HubState::test_empty();
    st.test_now = Some(base);
    st.agents_told.insert("local".into());
    st.agents_follow_gen.insert("local".into(), 2);
    st.hosts.insert("local".into(), host);
    st.subagents.register(mk_test_subagent("m1", "win-lead", None, true, None, Some("minder"), Some("shared")));
    st.subagents.register(mk_test_subagent("m-tab", "win-lead", None, false, None, Some("tab-minder"), Some("supervisor")));
    for id in ["w1", "w2", "w3", "w4"] {
        st.subagents.register(mk_test_subagent(id, "win-m1", Some("m1"), false, None, None, Some(id)));
    }
    st.subagents.register(mk_test_subagent("tabw", "win-m-tab", None, false, None, None, Some("tabw")));
    let mut same_in_s1 = mk_test_subagent("same", "win-m1", Some("m1"), false, None, None, Some("same"));
    same_in_s1.block_id = "blk-same".into();
    st.subagents.register(same_in_s1);

    for bid in ["blk-w1", "blk-w2", "blk-w3", "blk-w4", "blk-tabw", "blk-same"] {
        let mut br = BlockRuntime::new(80, 24, &TerminalTheme::default());
        br.created_at = old;
        st.blocks.insert(bk("s1", bid), Arc::new(Mutex::new(br)));
    }
    for (sid, bid) in [("s1", "blk-vis"), ("s1", "blk-timer"), ("s2", "blk-same")] {
        let mut br = BlockRuntime::new(80, 24, &TerminalTheme::default());
        // Remaining ownership grace = 40 ms so the real spawned tokio timer runs fast and deterministically.
        br.created_at = base - Duration::from_millis(710);
        st.blocks.insert(bk(sid, bid), Arc::new(Mutex::new(br)));
    }

    let state = Arc::new(Mutex::new(st));
    let (inner, notices) = test_inner_with_state(state.clone(), &rt);
    let status = |state: &str, msg: &str| StatusUpdate::parse("program_status_changed", &json!({ "id": "agy", "record": { "state": state, "msg": msg } })).unwrap();
    let clear_status = || StatusUpdate::parse("program_status_removed", &json!({ "ids": ["agy"] })).unwrap();
    let frame_with_state = |entry: crate::subagents::NativeSubagent, live: olo_rex_link::agents::SubagentLiveState| {
        serde_json::to_string(&olo_rex_link::agents::wire::Frame::Agent { agent: Box::new(olo_rex_link::agents::wire::AgentView { entry, state: live, summary: None, codex_turn: false }) }).unwrap()
    };
    let detach_frame = |id: &str| frame_with_state(mk_test_subagent(id, "win-lead", None, false, None, None, Some(id)), olo_rex_link::agents::SubagentLiveState::Working);

    // Astra #2a: Blocked("Approve A?") -> Working -> screen-guessed Blocked (no record) -> detach MUST NOT replay "Approve A?".
    {
        let (br, rules) = {
            let st = state.lock().unwrap();
            (st.blocks.get(&bk("s1", "blk-w1")).unwrap().clone(), st.settings.notices)
        };
        let c = apply_program_status(&mut br.lock().unwrap(), 1, status("blocked", "Approve A?"), rules).unwrap();
        inner.dispatch_pane_notice(&bk("s1", "blk-w1"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
        let mut g = br.lock().unwrap();
        apply_program_status(&mut g, 2, clear_status(), rules);
        assert_ne!(g.agent_activity, AgentActivity::Blocked);
        // Simulate a screen-guessed Blocked with no program_status record.
        g.agent_activity = AgentActivity::Blocked;
    }
    inner.agents_frame_for_gen("local", 2, &detach_frame("w1"));
    assert!(attention_events(&notices).is_empty(), "screen-guessed Blocked without record must not replay stale Approve A?");

    // Astra #2b / Neon #1: Blocked("Approve A?") -> Working -> Blocked("Allow deploy?" while notify_blocked=false)
    // -> re-enable notify_blocked + detach MUST NOT replay "Allow deploy?" or "Approve A?".
    {
        let br = state.lock().unwrap().blocks.get(&bk("s1", "blk-w2")).unwrap().clone();
        let rules_on = state.lock().unwrap().settings.notices;
        let c = apply_program_status(&mut br.lock().unwrap(), 1, status("blocked", "Approve A?"), rules_on).unwrap();
        inner.dispatch_pane_notice(&bk("s1", "blk-w2"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
        apply_program_status(&mut br.lock().unwrap(), 2, status("working", "running"), rules_on);
        state.lock().unwrap().settings.notices.blocked = false;
        let rules_off = state.lock().unwrap().settings.notices;
        assert!(apply_program_status(&mut br.lock().unwrap(), 3, status("blocked", "Allow deploy?"), rules_off).is_none());
        state.lock().unwrap().settings.notices.blocked = true;
    }
    inner.agents_frame_for_gen("local", 2, &detach_frame("w2"));
    assert!(attention_events(&notices).is_empty(), "approval that arrived while notify_blocked=false must never replay on detach");

    // Astra #2c: status_snapshot replacing "Approve A?" with "Approve B?" before detach delivers "Approve B?".
    {
        let (br, rules) = {
            let st = state.lock().unwrap();
            (st.blocks.get(&bk("s1", "blk-w3")).unwrap().clone(), st.settings.notices)
        };
        let c = apply_program_status(&mut br.lock().unwrap(), 1, status("blocked", "Approve A?"), rules).unwrap();
        inner.dispatch_pane_notice(&bk("s1", "blk-w3"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
        let rec_b: ProgramStatusRecord = serde_json::from_value(json!({ "id": "agy", "state": "blocked", "msg": "Approve B?" })).unwrap();
        br.lock().unwrap().status_snapshot(Some(olo_rex_client::RpcResult { seq: 5, payload: vec![rec_b] }));
    }
    inner.agents_frame_for_gen("local", 2, &detach_frame("w3"));
    assert_eq!(attention_events(&notices), vec![(Target::Pane(bk("s1", "blk-w3")), "work · Agent blocked".to_owned(), "Approve B?".to_owned())]);
    notices.lock().unwrap().clear();

    // Astra #2d: reload/attach status_snapshot restoring "Approve A?" on minded worker -> detach delivers "Approve A?".
    {
        let br = state.lock().unwrap().blocks.get(&bk("s1", "blk-w4")).unwrap().clone();
        let rec_a: ProgramStatusRecord = serde_json::from_value(json!({ "id": "agy", "state": "blocked", "msg": "Approve A?" })).unwrap();
        br.lock().unwrap().status_snapshot(Some(olo_rex_client::RpcResult { seq: 1, payload: vec![rec_a] }));
    }
    inner.agents_frame_for_gen("local", 2, &detach_frame("w4"));
    assert_eq!(attention_events(&notices), vec![(Target::Pane(bk("s1", "blk-w4")), "work · Agent blocked".to_owned(), "Approve A?".to_owned())]);
    notices.lock().unwrap().clear();

    // Astra #6: Tab minder transitioning to SubagentLiveState::Error releases standing approval AND stops suppressing new ones.
    {
        let (br, rules) = {
            let st = state.lock().unwrap();
            (st.blocks.get(&bk("s1", "blk-tabw")).unwrap().clone(), st.settings.notices)
        };
        let c = apply_program_status(&mut br.lock().unwrap(), 1, status("blocked", "tab approval 1"), rules).unwrap();
        inner.dispatch_pane_notice(&bk("s1", "blk-tabw"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
        assert!(attention_events(&notices).is_empty(), "live tab minder suppresses worker");
    }
    let err_minder = frame_with_state(mk_test_subagent("m-tab", "win-lead", None, false, None, Some("tab-minder"), Some("supervisor")), olo_rex_link::agents::SubagentLiveState::Error);
    inner.agents_frame_for_gen("local", 2, &err_minder);
    assert_eq!(attention_events(&notices), vec![(Target::Pane(bk("s1", "blk-tabw")), "work · Agent blocked".to_owned(), "tab approval 1".to_owned())]);
    notices.lock().unwrap().clear();
    {
        let (br, rules) = {
            let st = state.lock().unwrap();
            (st.blocks.get(&bk("s1", "blk-tabw")).unwrap().clone(), st.settings.notices)
        };
        let c = apply_program_status(&mut br.lock().unwrap(), 2, status("blocked", "tab approval 2"), rules).unwrap();
        inner.dispatch_pane_notice(&bk("s1", "blk-tabw"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
    }
    assert_eq!(attention_events(&notices), vec![(Target::Pane(bk("s1", "blk-tabw")), "work · Agent blocked".to_owned(), "tab approval 2".to_owned())]);
    notices.lock().unwrap().clear();

    // Astra #5 / Neon #2: Superseded follower (gen 1) cannot strip or mutate gen 2's `agents_told`.
    assert!(!inner.agents_follower_ended("local", 1), "stale follower gen must be ignored");
    assert!(state.lock().unwrap().agents_told.contains("local"));
    inner.agents_frame_for_gen("local", 1, &detach_frame("same"));
    assert!(state.lock().unwrap().is_minded_subagent(&bk("s1", "blk-same")), "stale follower frame must be ignored");

    // Astra #7 / Neon #3: Same block_id in session s2 is NOT satisfied by s1's subagent row, and holds then notifies.
    rt.block_on(async {
        // Astra #8: Pane visible at event time is discarded; pane viewed during hold discards held notice even after switching away.
        let win = crate::ui::WinId(1);
        inner.set_window_front_pane(win, Some(bk("s1", "blk-vis")));
        inner.dispatch_pane_notice(&bk("s1", "blk-vis"), "Agent finished".into(), "done".into(), olo_kit::notify::NoteKind::Information, Some(AgentActivity::Done), None);
        assert!(attention_events(&notices).is_empty(), "visible pane notice discarded immediately");
        inner.set_window_front_pane(win, None);
        // Now send while NOT visible (held for 40 ms), view pane mid-hold, then switch away before timer fires.
        inner.dispatch_pane_notice(&bk("s1", "blk-vis"), "Agent finished".into(), "done 2".into(), olo_kit::notify::NoteKind::Information, Some(AgentActivity::Done), None);
        assert!(state.lock().unwrap().held_pane_notices.contains_key(&bk("s1", "blk-vis")));
        inner.set_window_front_pane(win, Some(bk("s1", "blk-vis")));
        assert!(!state.lock().unwrap().held_pane_notices.contains_key(&bk("s1", "blk-vis")), "viewing pane clears held notices");
        inner.set_window_front_pane(win, None);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(attention_events(&notices).is_empty(), "cleared held notice must stay discarded after switching away");

        // Astra #9 + #7: Drive the REAL spawned fallback timer callback through its deadline without manual flush,
        // and verify a superseded timer seq cannot flush a newer held notice.
        {
            let (br, rules) = {
                let st = state.lock().unwrap();
                (st.blocks.get(&bk("s1", "blk-timer")).unwrap().clone(), st.settings.notices)
            };
            let c1 = apply_program_status(&mut br.lock().unwrap(), 1, status("blocked", "ask 1"), rules).unwrap();
            inner.dispatch_pane_notice(&bk("s1", "blk-timer"), c1.2.to_owned(), c1.3, c1.4, Some(c1.0), Some(c1.1));
        }
        let seq1 = state.lock().unwrap().held_pane_notices.get(&bk("s1", "blk-timer")).unwrap()[0].seq;
        {
            let (br, rules) = {
                let st = state.lock().unwrap();
                (st.blocks.get(&bk("s1", "blk-timer")).unwrap().clone(), st.settings.notices)
            };
            let c2 = apply_program_status(&mut br.lock().unwrap(), 2, status("blocked", "ask 2"), rules).unwrap();
            inner.dispatch_pane_notice(&bk("s1", "blk-timer"), c2.2.to_owned(), c2.3, c2.4, Some(c2.0), Some(c2.1));
        }
        // Stale seq1 callback must NOT flush seq2!
        inner.flush_held_pane_notice(&bk("s1", "blk-timer"), Some(seq1));
        assert!(attention_events(&notices).is_empty(), "stale timer seq must not flush newer held notice");
        // Also dispatch on s2/blk-same (fresh pane, NOT matched by s1/blk-same!).
        inner.dispatch_pane_notice(&bk("s2", "blk-same"), "Agent finished".into(), "s2 done".into(), olo_kit::notify::NoteKind::Information, Some(AgentActivity::Done), None);
        assert!(attention_events(&notices).is_empty(), "held notices must remain held immediately after dispatch");

        // Wait for the real spawned timers (~40 ms) to fire on the runtime.
        let deadline = Instant::now() + Duration::from_secs(2);
        while attention_events(&notices).len() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let got = attention_events(&notices);
        assert_eq!(got.len(), 2, "real spawned timers must flush both held notices at deadline");
        assert!(got.contains(&(Target::Pane(bk("s1", "blk-timer")), "work · Agent blocked".to_owned(), "ask 2".to_owned())));
        assert!(got.contains(&(Target::Pane(bk("s2", "blk-same")), "other · Agent finished".to_owned(), "s2 done".to_owned())));
        notices.lock().unwrap().clear();

        // Astra #5 / Neon #2: Fresh follower awaiting initial Frame::Snapshot holds minded worker's notice,
        // then suppresses it once Frame::Snapshot arrives (or releases immediately on follower end).
        let gen3 = inner.invalidate_agents_follower("local", true);
        assert!(state.lock().unwrap().agents_snapshot_pending.contains_key("local"));
        {
            let (br, rules) = {
                let st = state.lock().unwrap();
                (st.blocks.get(&bk("s1", "blk-same")).unwrap().clone(), st.settings.notices)
            };
            let c = apply_program_status(&mut br.lock().unwrap(), 10, status("blocked", "during reconnect"), rules).unwrap();
            inner.dispatch_pane_notice(&bk("s1", "blk-same"), c.2.to_owned(), c.3, c.4, Some(c.0), Some(c.1));
        }
        assert!(attention_events(&notices).is_empty(), "notice held while initial Frame::Snapshot pending");
        let mut same_entry = mk_test_subagent("same", "win-m1", Some("m1"), false, None, None, Some("same"));
        same_entry.block_id = "blk-same".into();
        let snap = serde_json::to_string(&olo_rex_link::agents::wire::Frame::Snapshot {
            proto: 1,
            cursor: 1,
            agents: vec![
                olo_rex_link::agents::wire::AgentView {
                    entry: mk_test_subagent("m1", "win-lead", None, true, None, Some("minder"), Some("shared")),
                    state: olo_rex_link::agents::SubagentLiveState::Working,
                    summary: None,
                    codex_turn: false,
                },
                olo_rex_link::agents::wire::AgentView { entry: same_entry, state: olo_rex_link::agents::SubagentLiveState::WaitingApproval, summary: None, codex_turn: false },
            ],
        })
        .unwrap();
        inner.agents_frame_for_gen("local", gen3, &snap);
        assert!(!state.lock().unwrap().agents_snapshot_pending.contains_key("local"));
        assert!(state.lock().unwrap().agents_told.contains("local"));
        assert!(attention_events(&notices).is_empty(), "Frame::Snapshot suppresses minded worker held during reconnect");

        // Follower ends (current gen3) -> releases open approval immediately!
        assert!(inner.agents_follower_ended("local", gen3));
        assert_eq!(attention_events(&notices), vec![(Target::Pane(bk("s1", "blk-same")), "work · Agent blocked".to_owned(), "during reconnect".to_owned())]);
    });
}

impl RexHub {
    /// Seed the offline hub without starting the desktop bridge.
    pub(crate) fn test_demo_workspace(&self) {
        self.populate_demo_workspace();
    }

    /// Drive a single generation of the host's follow stream without
    /// starting a helper. None represents the end of that stream.
    pub(crate) fn test_agent_follower(&self, host: &'static str) -> impl Fn(Option<&str>) + '_ {
        let generation = self.inner.invalidate_agents_follower(host, true);
        move |line| {
            let _entered = self.rt.enter();
            if let Some(line) = line {
                self.inner.agents_frame_for_gen(host, generation, line);
            } else {
                self.inner.agents_follower_ended(host, generation);
            }
        }
    }
}

#[test]
fn force_close_requires_a_complete_inventory_after_a_missing_window() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (ctrl, mut wire) = hub.test_requests().await;
        let mut host = HostRuntime::test_connected("local", HashMap::new());
        host.is_local = true;
        host.control = Some(ctrl);
        let pin = {
            let mut st = hub.state.lock().unwrap();
            st.hosts.insert("local".into(), host);
            st.agents_told.insert("local".into());
            st.agents_snapshot.insert("local".into(), 1);
            st.child_tab_close_pin("local").unwrap()
        };
        let error = |code: &str| json!({"$test_rpc_error":{"code":code,"status":404,"message":"service-id-private"}});
        let present = json!({"session_id":"s", "windows":[{"window_id":"w","layers":[{"blocks":[{"block_id":"sibling"}]}]}]});
        let gone = json!({"session_id":"s","windows":[]});
        for (why, view, list, closed) in [
            ("window_not_found", gone, Value::Null, true),
            ("window_not_found", present, Value::Null, false),
            ("window_not_found", json!({"session_id":"another","windows":[]}), Value::Null, false),
            ("window_not_found", json!({"session_id":"s","windows":[],"active_window_id":"w"}), Value::Null, false),
            ("window_not_found", json!({"session_id":"s"}), Value::Null, false),
            ("session_not_found", error("session_not_found"), json!({"sessions":[]}), true),
            ("session_not_found", error("session_not_found"), json!({"sessions":[{"session_id":"s"}]}), false),
            ("session_not_found", error("session_not_found"), json!({"sessions":null}), false),
            ("permission_denied", Value::Null, Value::Null, false),
        ] {
            let mut close = hub.close_child_window("local", "s", "w", pin.clone(), "Review".into(), crate::ui::Feedback::for_manage());
            let (ask, answer) = tokio::time::timeout(Duration::from_secs(3), wire.recv()).await.unwrap().unwrap();
            assert_eq!(ask["method"], "session.close_window");
            answer.send(error(why)).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    tokio::select! {
                        done = &mut close => break done.unwrap(),
                        call = wire.recv() => {
                            let (ask, answer) = call.unwrap();
                            match ask["method"].as_str() {
                                Some("session.view") if why != "permission_denied" => {
                                    assert_eq!(ask["payload"]["session_id"], "s");
                                    answer.send(view.clone()).unwrap();
                                }
                                Some("session.list") if !list.is_null() => answer.send(list.clone()).unwrap(),
                                _ => panic!("unexpected request {ask}"),
                            }
                        }
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(result == CloseChildTab::Closed, closed, "{why} {view} {list}");
            assert!(!format!("{result:?}").contains("service-id-private"));
        }
    });
}

#[test]
fn an_activity_stop_cannot_follow_a_reconnected_local_host() {
    use crate::ui::{ChildMenuRow, activity_child_menu};
    use std::os::unix::fs::PermissionsExt as _;
    let home = crate::test_dir::new("rex-stop-");
    let test = "hub::tests::an_activity_stop_cannot_follow_a_reconnected_local_host";
    if olo_kit::lint::own_program_with(test, |child| {
        let helper = home.path().join("record-requests");
        std::fs::write(
            &helper,
            r#"#!/bin/sh
IFS= read -r line || exit 1
printf '%s\n' "$line" >> "$HOME/requests"
IFS= read -r reply < "$HOME/reply" || exit 1
printf '%s\n' "$reply"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        child.env_clear().env("OLO_HEADLESS", "1").env(crate::activity_watch::LOCAL_HELPER_ENV, helper);
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", path);
        }
        for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            child.env(key, home.path());
        }
    })
    .is_some()
    {
        return;
    }

    let base = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(crate::activity_watch::local_helper_path(), Some(base.join("record-requests")));
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        let (old, _old_peer) = hub.test_requests().await;
        let (replacement, _new_peer) = hub.test_requests().await;
        let mut host = HostRuntime::test_connected("local", HashMap::new());
        host.is_local = true;
        host.screens_conn_id = 0;
        host.server_socket = Some(base.join("unused.sock"));
        host.control = Some(old);
        let mut row = {
            let mut st = hub.state.lock().unwrap();
            st.hosts.insert("local".into(), host);
            st.agents_told.insert("local".into());
            st.agents_snapshot.insert("local".into(), 7);
            ChildMenuRow {
                bk: BlockKey { host_key: "local".into(), session_id: "s".into(), block_id: "b".into() },
                window_id: "w".into(),
                title: "Review".into(),
                help: Default::default(),
                minds: false,
                tab: false,
                close_pin: st.child_tab_close_pin("local"),
            }
        };
        let stops = |row: &ChildMenuRow| {
            let (menu, _) = activity_child_menu(&hub, row, false, false, None, true);
            menu.items
                .iter()
                .filter_map(|item| match item {
                    olo_kit::menu::MenuItem::Action(a) if matches!(a.command.to_string().as_str(), "sub.stop" | "sub.stop_tree") => Some(a.enabled),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(stops(&row), [true, true]);
        let pin = row.close_pin.clone().unwrap();
        // This runtime has one thread. Replacing the connection before the
        // first await puts the reconnect after the click, before dispatch.
        let one = hub.stop_subagent_pinned("local", pin.clone(), "s", "w", false, false, crate::ui::Feedback::for_manage());
        let tree = hub.stop_subagent_pinned("local", pin.clone(), "s", "w", false, true, crate::ui::Feedback::for_manage());
        let many = hub.stop_subagents_in_order_pinned("local", pin, "s", vec!["child".into(), "w".into()], crate::ui::Feedback::for_manage());
        hub.state.lock().unwrap().hosts.get_mut("local").unwrap().control = Some(replacement);
        for stop in [one, tree, many] {
            tokio::time::timeout(Duration::from_secs(5), stop).await.unwrap().unwrap();
        }
        assert!(!base.join("requests").exists(), "a stale stop reached the replacement server");
        assert_eq!(stops(&row), [false, false]);
        row.close_pin = hub.state.lock().unwrap().child_tab_close_pin("local");
        assert_eq!(stops(&row), [true, true]);
        let pin = row.close_pin.unwrap();
        let stop = |reply: Value| {
            std::fs::write(base.join("reply"), format!("{reply}\n")).unwrap();
            hub.stop_subagent_pinned("local", pin.clone(), "s", "w", false, true, crate::ui::Feedback::for_manage())
        };
        let complete = json!({"ok":true,"data":{"stopped":["agent"],"programs":[],"ended":true}});
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), stop(complete)).await.unwrap().unwrap(), olo_kit::words::tr("The tab closed."));
        let request: Value = serde_json::from_str(&std::fs::read_to_string(base.join("requests")).unwrap()).unwrap();
        assert_eq!(request["op"], "stop");
        assert_eq!(request["obj"]["exact_window"], "w");
        assert_eq!(request["obj"]["tree"], true);

        let mut child = mk_test_subagent("agent", "parent", None, false, None, None, None);
        child.session_id = "s".into();
        child.window_id = "w".into();
        child.block_id = "b".into();
        hub.state.lock().unwrap().subagents.register(child);
        for (reply, expected) in [
            (json!({"ok":true}), "Olo Rex Client couldn’t confirm which tabs closed."),
            (json!({"ok":true,"data":{"stopped":["agent"],"programs":[{"ended":false}],"ended":false}}), "A program from a closed tab is still running."),
            (json!({"ok":false,"code":1,"data":{"stopped":["agent"],"failed":[{"id":"child"}],"programs":[],"ended":true}}), "Some tabs closed. Others stayed open."),
            (json!({"ok":false,"code":1,"data":{"reason":"missing_record"}}), "The host has no record of this tab. You can still choose “Force Close Tab”."),
            (
                json!({"ok":false,"code":1,"stderr":"olo agent stop: the window is no longer available in this session\n"}),
                "The host has no record of this tab. You can still choose “Force Close Tab”.",
            ),
            (json!({"ok":false,"code":69,"stderr":"olo agent stop: the window is no longer available in this session\n"}), "The host refused the stop request."),
        ] {
            assert_eq!(tokio::time::timeout(Duration::from_secs(5), stop(reply)).await.unwrap().unwrap(), olo_kit::words::tr(expected));
        }
        hub.state.lock().unwrap().subagents.entries.clear();
        let missing = stop(json!({"ok":false,"code":1,"data":{"reason":"missing_record"}}));
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), missing).await.unwrap().unwrap(), olo_kit::words::tr("This tab is no longer available."));
    });
}

#[test]
fn r3_polish_astra_f1_host_live_pin_and_host_matches_pin_reject_wildcards_and_replacements() {
    let mut hosts: HashMap<String, HostRuntime> = HashMap::new();
    let mut local = HostRuntime::test_connected("local", HashMap::new());
    local.is_local = true;
    local.host_instance_id = 11;
    local.screens_conn_id = 0;
    hosts.insert("local".into(), local);

    let mut remote = HostRuntime::test_connected("dev-box", HashMap::new());
    remote.is_local = false;
    remote.host_instance_id = 22;
    remote.screens_conn_id = 7;
    hosts.insert("dev-box".into(), remote);

    let mut offline = HostRuntime::test_connected("offline-box", HashMap::new());
    offline.is_local = false;
    offline.host_instance_id = 33;
    offline.screens_conn_id = 0;
    hosts.insert("offline-box".into(), offline);

    // Live pin capture:
    assert_eq!(host_live_pin_in(&hosts, "local"), Some((11, 0)));
    assert_eq!(host_live_pin_in(&hosts, "dev-box"), Some((22, 7)));
    assert_eq!(host_live_pin_in(&hosts, "offline-box"), None, "disconnected remote host must not yield wildcard pin");
    assert_eq!(host_live_pin_in(&hosts, "missing"), None);

    // Pin matching:
    assert!(host_matches_pin_in(&hosts, "local", 11, 0));
    assert!(host_matches_pin_in(&hosts, "dev-box", 22, 7));
    assert!(!host_matches_pin_in(&hosts, "dev-box", 0, 0), "zero instance wildcard must be rejected");
    assert!(!host_matches_pin_in(&hosts, "dev-box", 22, 0), "zero remote conn_id wildcard must be rejected");
    assert!(!host_matches_pin_in(&hosts, "dev-box", 22, 6), "stale remote conn_id after reconnect must be rejected");
    assert!(!host_matches_pin_in(&hosts, "dev-box", 21, 7), "stale host_instance_id after host replacement must be rejected");
    assert!(!host_matches_pin_in(&hosts, "offline-box", 33, 0), "disconnected remote host must not match");
}

#[test]
fn the_offline_bridge_keeps_arguments_and_refusals_separate_from_ui_actions() {
    let home = crate::test_dir::new("rex-offline-bridge-");
    let test = "hub::tests::the_offline_bridge_keeps_arguments_and_refusals_separate_from_ui_actions";
    if olo_kit::lint::own_program_with(test, |child| {
        child.env_clear().env("OLO_HEADLESS", "1").env("OLO_REX_DEMO", "1");
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", path);
        }
        for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME"] {
            child.env(key, home.path());
        }
    })
    .is_some()
    {
        return;
    }
    // Demo mode stops the agent request before it can look for a host helper.
    assert!(crate::server::demo_mode());
    let (tx, rx) = std::sync::mpsc::channel();
    let hub = RexHub::test_offline(move |event| {
        let HubNotice::Attention { target: Target::Host(host), title, body, .. } = event else { panic!("unexpected desktop effect") };
        tx.send((host, title, body)).unwrap();
    });
    let host = HostRuntime::test_connected("Studio", HashMap::new());
    assert!(!host.is_local && host.endpoint.is_none() && host.control.is_none());
    {
        let mut state = hub.state.lock().unwrap();
        assert_eq!(state.settings.policy_for_host("Studio", false), crate::settings::HostBridgePolicy::default());
        state.hosts.insert("Studio".into(), host);
    }
    let mut tested = HashSet::new();
    let mut call = |id: &'static str, args: Value| {
        tested.insert(id);
        hub.rt.block_on(hub.inner.handle_client_perform("Studio", None, id.to_owned(), Some(args), None, None, None, None))
    };
    for id in ["olo.op", "olo.screen", "olo.get", "olo.ls", "olo.send", "olo.sync", "olo.forward", "olo.run", "olo.open"] {
        let args = if id == "olo.open" { json!({"target":"fixture"}) } else { json!({"args":[]}) };
        let answer = call(id, args).unwrap_or_else(|| panic!("{id} had no reply"));
        assert_eq!(answer["ok"], false, "{id} {answer}");
        assert_eq!(answer["data"]["code"], bridge::REFUSED, "{id} {answer}");
    }
    assert_eq!(call("olo.open", json!({"target":"file:///fixture"})), None);
    // Only this isolated child substitutes a desktop opener. No request
    // in this test can start a desktop app or contact a running Tracker.
    let (launched, opened) = std::sync::mpsc::channel();
    assert!(
        bridge::TEST_OPEN
            .set(Box::new(move |target| {
                let olo_xdg::open::Target::Url(target) = target else { panic!("a URL reached the desktop as a filename") };
                launched.send(target.to_owned()).unwrap();
                if target == "rex://Studio/unavailable" { Err(std::io::Error::from(std::io::ErrorKind::NotFound)) } else { Ok(()) }
            }))
            .is_ok()
    );
    hub.state.lock().unwrap().settings.host_policies.insert("Studio".into(), crate::settings::HostBridgePolicy { allow_open_url: true, ..Default::default() });
    for args in [
        json!({}),
        json!({"target":1}),
        json!({"target":""}),
        json!({"target":"notes.txt"}),
        json!({"target":"rex:///bad"}),
        json!({"target":"rex://Studio/bad%00name"}),
        json!({"target":"rex://Studio/%ff"}),
        json!({"target":"https://"}),
    ] {
        let answer = call("olo.open", args.clone()).unwrap();
        assert_eq!(answer["ok"], false, "{args} opened: {answer}");
    }
    assert!(opened.try_recv().is_err());
    for target in ["rex://local/home/user/a%20b", "rex://Studio/notes", "https://example.org/path?q=a%20b#one", "MAILTO:me@example.org", "rex://Studio/unavailable"] {
        let answer = call("olo.open", json!({"target":target})).unwrap();
        assert_eq!(answer["ok"], target != "rex://Studio/unavailable", "{target}: {answer}");
        assert_eq!(opened.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), target);
    }
    hub.state.lock().unwrap().settings.host_policies.remove("Studio");
    for label in [".", ".."] {
        let folder = host_here(label).unwrap();
        assert!(folder.file_name().is_some() && folder.parent().unwrap().ends_with("Downloads/Rex"), "{folder:?}");
    }
    assert_eq!(call("olo.clipboard.get", json!({})), None);
    assert_eq!(call("olo.clipboard.set", json!({"text":"fixture"})), None);
    // Only the agent bridge can verify the sender on its live control
    // connection. The offline handler must leave both requests alone.
    assert_eq!(call("olo.targets", json!({"json":true})), None);
    assert_eq!(call("olo.tell", json!({"target":"rex-agent://Studio/block:same","text":"Test","wait":0,"json":true})), None);
    for entry in keymap::bridge_catalog().into_iter().filter(|e| e.id.starts_with("olo.agent.")) {
        for args in [json!({}), json!({"args":[]})] {
            let answer = call(entry.id, args).unwrap_or_else(|| panic!("{} had no reply", entry.id));
            assert_eq!(answer["ok"], false, "{} {answer}", entry.id);
            assert_eq!(answer["data"]["unreached"], true, "{} {answer}", entry.id);
        }
    }
    assert_eq!(call("olo.run.poll", json!({"id":"missing"})).unwrap()["data"]["code"], 1);
    assert_eq!(call("olo.run.cancel", json!({"id":"missing"})), Some(json!({"ok":true})));
    assert_eq!(call("olo.wait", json!({"id":"missing"})).unwrap()["ok"], false);
    let reply = hub.rt.block_on(hub.inner.bridge_calls.answer(async {
        let file = bridge::Carried { path: "note".into(), bytes: b"abcd".to_vec(), ..Default::default() };
        bridge::BridgeResponse { ok: true, carried: vec![file], ..Default::default() }
    }));
    let file = reply["files"][0]["id"].as_str().unwrap();
    assert_eq!(call("olo.file", json!({"id":file,"offset":2})), Some(json!({"ok":true,"base64":"Y2Q=","count":2,"done":true})));
    assert_eq!(call("olo.file", json!({"id":file})).unwrap()["ok"], false);
    assert_eq!(call("olo.notify", json!({"title":"Build","body":"Ready"})), Some(json!({"ok":true})));
    let (host, title, body) = rx.try_recv().unwrap();
    assert_eq!((host.as_str(), title.as_str(), body.as_str()), ("Studio", "Studio · Build", "Ready"));
    assert!(rx.try_recv().is_err());
    let registered: HashSet<_> = keymap::bridge_catalog().into_iter().map(|entry| entry.id).collect();
    assert_eq!(tested, registered);
    assert!(hub.state.lock().unwrap().settings.host_policies.is_empty());
}
