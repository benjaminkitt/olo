use super::*;
use olo_kit::{
    MouseButton,
    lint::{self, Lint},
    point,
};
use otalk_lang::{Inputs, compile};
use serde_json::json;
use std::{sync::mpsc, time::Duration};

const WAIT: Duration = Duration::from_secs(8);

fn model() -> anyhow::Result<otalk_runtime::Runtime> {
    let app = r#"app Roster {
        state count = 0
        view {
            Panel {
                Text("{count}", name: "Count")
                Button("Mark", press: () => count += 1)
            }
        }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
}

fn example(revision: u64) -> Page {
    Page { revision, desktop: Desktop::new("olo.panel-test", "Forged title", model) }
}

fn delayed(revision: u64, valid: bool) -> (Page, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (started, start) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = std::sync::Mutex::new(wait);
    let desktop = Desktop::new("olo.panel-test", "Delayed", move || -> anyhow::Result<otalk_runtime::Runtime> {
        let _ = started.send(());
        wait.lock().unwrap().recv_timeout(WAIT)?;
        anyhow::ensure!(valid, "Invalid update");
        model()
    });
    (Page { revision, desktop }, start, release)
}

fn fixture(mode: Mode, page: Page) -> (Handle, mpsc::Receiver<Event>, mpsc::Receiver<(u64, Value)>) {
    fn shared<T: Send + Sync>() {}
    shared::<Handle>();
    let (event, events) = mpsc::channel();
    let (save, saved) = mpsc::channel();
    let handle = open(
        "  Lab\u{202e}\n / localhost ",
        mode,
        page,
        move |e| {
            let _ = event.send(e);
        },
        move |revision, state, _| {
            let _ = save.send((revision, state));
        },
    );
    lint::drawn(&handle.window, |cx| cx.headless_active(true));
    lint::until_drawn(&handle.window, "the test window to have focus", |_, cx| cx.is_window_active());
    (handle, events, saved)
}

// Only the isolated headless test knows its own protected controls.
// The external tree of an approval window must remain empty.
fn click(handle: &Handle, name: &'static str) {
    click_control(handle, "Button", name);
}

fn click_control(handle: &Handle, role: &'static str, name: &'static str) {
    let at = lint::drawn(&handle.window, move |cx| {
        let node = cx.agent_nodes().into_iter().find(|n| n.role == role && n.name.as_ref().map(|s| s.as_str()) == Some(name)).unwrap_or_else(|| panic!("Missing {name}"));
        assert!(node.enabled);
        let b = node.bounds;
        point(b.left() + b.size.width / 2., b.top() + b.size.height / 2.)
    });
    for down in [true, false] {
        lint::drawn(&handle.window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
    }
}

fn wait_for_count(handle: &Handle, count: u64) {
    lint::until_drawn(&handle.window, "the edited sample", move |w, cx| w.visible.as_ref().and_then(|f| f.pane.0.read(cx).sample_state()).is_some_and(|s| s["count"] == count));
}

#[test]
fn program_panel_sends_current_fields_and_saves_only_restorable_metadata() {
    let _lint = Lint::new();
    let (handle, events, saved) = fixture(Mode::Form, example(7));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(7));
    let nodes = lint::nodes(&handle.window);
    assert_eq!(nodes[0].name.as_deref(), Some("Program panel"));
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Lab / localhost")));
    assert!(events.try_recv().is_err() && saved.try_recv().is_err());
    for count in [1, 2] {
        click(&handle, "Mark");
        wait_for_count(&handle, count);
        assert!(events.try_recv().is_err());
        click(&handle, "Send");
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Send(7, json!({"count":count})));
    }
    click(&handle, "Save a Copy…");
    let (revision, state) = saved.recv_timeout(WAIT).unwrap();
    assert_eq!(revision, 7);
    assert_eq!(state["count"], 2);
    assert_eq!(state["$otalk"]["app"], "Roster");
    assert_eq!(state["$otalk"].as_object().unwrap().len(), 3);
    assert!(state["$otalk"]["slots"].get("count").is_some());
    assert!(handle.notice("Could not save".into()));
    lint::until_drawn(&handle.window, "the broker notice", |w, _| w.notice == "Could not save");
    click(&handle, "Close");
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Dismissed);
    assert!(!handle.update(example(8)) && !handle.close());
}

#[test]
fn program_panel_keeps_the_old_child_interactive_through_a_failed_replacement() {
    let _lint = Lint::new();
    let (handle, events, _) = fixture(Mode::Panel, example(1));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(1));
    let (blocked, started, resume) = delayed(2, false);
    assert!(handle.update(blocked));
    started.recv_timeout(WAIT).unwrap();
    click(&handle, "Mark");
    wait_for_count(&handle, 1);
    assert!(events.try_recv().is_err());
    resume.send(()).unwrap();
    assert!(matches!(events.recv_timeout(WAIT).unwrap(), Event::Failed(2, error) if error.contains("Invalid update")));
    click(&handle, "Send");
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Send(1, json!({"count":1})));
    assert!(!handle.update(example(1)));
    assert!(handle.update(example(3)));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(3));
    wait_for_count(&handle, 0);
    assert!(handle.close());
    assert!(!handle.close());
    assert!(matches!(events.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected)));
}

#[test]
fn program_panel_dismissal_while_loading_is_reported_once() {
    let _lint = Lint::new();
    let (page, started, release) = delayed(1, false);
    let (handle, events, _) = fixture(Mode::Panel, page);
    started.recv_timeout(WAIT).unwrap();
    click(&handle, "Close");
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Dismissed);
    let _ = release.send(());
    assert!(matches!(events.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected)));
}

#[test]
fn program_panel_approval_needs_a_local_choice_and_decline_sends_no_state() {
    let _lint = Lint::new();
    for (label, reply) in [("Approve", Event::Approve(4, json!({"count":1}))), ("Decline", Event::Decline(4))] {
        let (handle, events, saved) = fixture(Mode::Approval, example(4));
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(4));
        assert!(lint::nodes(&handle.window).is_empty());
        click(&handle, "Mark");
        wait_for_count(&handle, 1);
        assert!(events.try_recv().is_err());
        click(&handle, label);
        assert_eq!(events.recv_timeout(WAIT).unwrap(), reply);
        lint::until_drawn(&handle.window, "the one answer", |w, cx| w.answered && w.ready(cx).is_none());
        assert!(saved.try_recv().is_err());
        assert!(handle.close());
        assert!(matches!(events.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected)));
    }
}

#[test]
fn program_panel_never_exports_removed_state_timers_or_provider_metadata() {
    let sample = json!({
        "answer":"Monday",
        "$private":"extra",
        "$otalk":{"app":"Roster", "version":1, "slots":{}, "removed":{"old":"X"}, "timers":[1], "reads":{}, "tables":[]}
    });
    assert_eq!(answer(&sample, false), Some(json!({"answer":"Monday"})));
    assert_eq!(answer(&sample, true), Some(json!({"answer":"Monday","$otalk":{"app":"Roster","version":1,"slots":{}}})));
    assert_eq!(answer(&Value::Null, true), None);
}

fn snapshot(task: impl Future<Output = Option<Value>> + Send + 'static) -> Option<Value> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    rt.block_on(async { tokio::time::timeout(WAIT, task).await.unwrap() })
}

#[test]
fn program_panel_snapshot_restores_the_current_fields_without_answering() {
    let _lint = Lint::new();
    let (handle, events, saved) = fixture(Mode::Form, example(7));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(7));
    click(&handle, "Mark");
    wait_for_count(&handle, 1);
    let state = snapshot(handle.snapshot()).unwrap();
    assert_eq!(state["count"], 1);
    assert_eq!(state["$otalk"]["app"], "Roster");
    assert_eq!(state["$otalk"].as_object().unwrap().len(), 3);
    let stale = handle.snapshot();
    let desktop = Desktop::new("olo.panel-test", "Replacement", move || {
        let mut runtime = model()?;
        runtime.restore_window(&state)?;
        Ok(runtime)
    });
    assert!(handle.update(Page { revision: 8, desktop }));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(8));
    assert!(snapshot(stale).is_none());
    wait_for_count(&handle, 1);
    assert!(saved.try_recv().is_err() && events.try_recv().is_err());
    click(&handle, "Send");
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Send(8, json!({"count":1})));
    assert!(handle.close());
    assert!(snapshot(handle.snapshot()).is_none());
}

#[test]
fn program_panel_keeps_an_edit_made_before_or_during_the_replacement_build() {
    let _lint = Lint::new();
    for before in [true, false] {
        let (handle, events, saved) = fixture(Mode::Panel, example(1));
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(1));
        assert_eq!(snapshot(handle.snapshot()).unwrap()["count"], 0);
        if before {
            click(&handle, "Mark");
            wait_for_count(&handle, 1);
        }
        let (page, started, release) = delayed(2, true);
        assert!(handle.update(page));
        started.recv_timeout(WAIT).unwrap();
        assert!(snapshot(handle.snapshot()).is_none());
        if !before {
            click(&handle, "Mark");
            wait_for_count(&handle, 1);
        }
        release.send(()).unwrap();
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), Event::Failed(2, _)));
        wait_for_count(&handle, 1);
        assert_eq!(snapshot(handle.snapshot()).unwrap()["count"], 1);
        assert!(events.try_recv().is_err() && saved.try_recv().is_err());
        click(&handle, "Send");
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Send(1, json!({"count":1})));
        assert!(handle.close());
    }
}

#[test]
fn program_panel_can_shorten_an_oversized_reply_and_retry_the_same_choice() {
    let _lint = Lint::new();
    for (mode, label) in [(Mode::Panel, "Send"), (Mode::Form, "Send"), (Mode::Approval, "Approve")] {
        let desktop = Desktop::new("olo.panel-test", "Reply", || {
            let app = r#"app Note {
                state note = ""
                view { Button("Shorten", press: () => note = "ok") }
            }"#;
            let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
            let mut runtime = otalk_runtime::Runtime::new(Arc::new(program))?;
            // A newline occupies two bytes inside the JSON string.
            runtime.restore(&json!({"note":"\n".repeat(64 * 1024)}))?;
            Ok(runtime)
        });
        let (handle, events, saved) = fixture(mode, Page { revision: 1, desktop });
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(1));
        click(&handle, label);
        lint::until_drawn(&handle.window, "the reply size check", |w, _| !w.collecting);
        assert!(events.try_recv().is_err(), "A large {mode:?} reply left the panel");
        assert!(saved.try_recv().is_err());
        lint::until_drawn(&handle.window, "the same action after the warning", |w, cx| !w.notice.is_empty() && !w.answered && w.ready(cx) == Some(1));
        click(&handle, "Shorten");
        lint::until_drawn(&handle.window, "the shorter note", |w, cx| w.sample(cx).is_some_and(|(_, state)| state["note"] == "ok"));
        click(&handle, label);
        let values = json!({"note":"ok"});
        let expected = if mode == Mode::Approval { Event::Approve(1, values) } else { Event::Send(1, values) };
        assert_eq!(events.recv_timeout(WAIT).unwrap(), expected);
        assert!(handle.close());
    }
}

#[test]
fn program_panel_budget_counts_only_the_encoded_reply_and_allows_the_limit() {
    let overhead = serde_json::to_vec(&json!({"text":""})).unwrap().len();
    let text = "a".repeat(MAX_REPLY_BYTES - overhead);
    let mut state = json!({"text": text, "$otalk":{"app":"Note", "version":1, "slots":{}}});
    assert_eq!(collect(&state, false).unwrap(), json!({"text":text}));
    state["text"] = Value::String(text + "b");
    assert_eq!(collect(&state, false).unwrap_err(), CollectError::TooLarge);
    assert_eq!(collect(&state, true).unwrap(), state);
}

fn required_stop() -> Page {
    let desktop = Desktop::new("olo.panel-test", "Route", || {
        let app = r#"app Route {
            state stop = ""
            view {
                Panel {
                    Form {
                        Labeled("Stop") {
                            Field(stop, name: "Destination", change: text => stop = text)
                            Problem("Enter a stop.", away: !stop.trim().is_empty)
                        }
                    }
                    Column(away: true) { Problem("Another page.") }
                    Button("Clear stop", press: () => stop = "")
                }
            }
        }"#;
        let program = compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
        Ok(otalk_runtime::Runtime::new(Arc::new(program))?)
    });
    Page { revision: 1, desktop }
}

fn enabled(cx: &WindowCx, label: &str) -> bool {
    cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().map(|s| s.as_str()) == Some(label) && n.enabled)
}

#[test]
fn program_panel_visible_problem_blocks_only_replies_until_the_field_is_corrected() {
    let _lint = Lint::new();
    for (mode, label) in [(Mode::Panel, "Send"), (Mode::Form, "Send"), (Mode::Approval, "Approve")] {
        let (handle, events, saved) = fixture(mode, required_stop());
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(1));
        lint::drawn(&handle.window, move |cx| {
            assert!(enabled(cx, "Close") && enabled(cx, "Save a Copy…"));
            assert!(!enabled(cx, label));
        });
        click(&handle, "Save a Copy…");
        let (revision, state) = saved.recv_timeout(WAIT).unwrap();
        assert_eq!(revision, 1);
        assert_eq!(state["stop"], "");
        click_control(&handle, "TextInput", "Destination");
        lint::drawn(&handle.window, |cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("Port".into())));
        lint::until_drawn(&handle.window, "the corrected stop", move |w, cx| enabled(cx, label) && w.sample(cx).is_some_and(|(_, s)| s["stop"] == "Port"));
        if mode == Mode::Form {
            click(&handle, label);
            assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Send(1, json!({"stop":"Port"})));
        }
        click(&handle, "Clear stop");
        lint::until_drawn(&handle.window, "the required stop", move |w, cx| !enabled(cx, label) && w.sample(cx).is_some_and(|(_, s)| s["stop"] == ""));
        assert!(events.try_recv().is_err());
        if mode == Mode::Approval {
            click(&handle, "Decline");
            assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Decline(1));
        }
        click(&handle, "Close");
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Dismissed);
    }
}

#[test]
fn program_panel_visible_problem_rejects_a_stale_click_and_a_late_reply() {
    let _lint = Lint::new();
    for (mode, action) in [(Mode::Form, Action::Send), (Mode::Approval, Action::Approve)] {
        let (handle, events, _) = fixture(mode, required_stop());
        assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Presented(1));
        lint::drawn(&handle.window, move |cx| {
            cx.update_main_view(|w: &mut Panel, cx| {
                assert_eq!(w.ready(cx), Some(1));
                w.act(action, 1, cx);
                assert!(!w.collecting);
                let input = w.input(cx).unwrap();
                w.collecting = true;
                w.collected(1, input, action, Ok(json!({"stop":""})), cx);
                assert!(!w.collecting && !w.answered);
            })
            .unwrap();
        });
        assert!(events.try_recv().is_err());
        assert!(handle.close());
    }
}
