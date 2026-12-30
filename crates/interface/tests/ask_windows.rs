//! A restart needs every document window to finish saving its state.
//! This test starts its own headless program so it owns both loopers.

use std::{sync::mpsc, time::Duration};

use olo_interface::{Cx, Element, View, WindowSpec, ask_windows, ask_windows_complete, div};

const GUARD: Duration = Duration::from_secs(10);

struct Note;

impl View for Note {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        div()
    }
}

#[test]
fn a_busy_window_makes_a_snapshot_incomplete_until_it_answers() {
    // SAFETY: this program's only test, before it starts any thread.
    unsafe { std::env::set_var("OLO_HEADLESS", "1") };
    let (send, opened) = mpsc::channel();
    std::thread::spawn(move || {
        olo_interface::run("olo.ask-windows-test", move |_| {
            let open = |title: &'static str| olo_interface::open_window(WindowSpec::new(title, 240., 160.), |_| Note);
            let _ = send.send([open("List"), open("Plan")]);
        });
    });
    let [list, plan] = opened.recv_timeout(GUARD).expect("the program opens both windows");
    let list_id = list.id();
    let plan_id = plan.id();
    let ids = ask_windows_complete(GUARD, |cx| Some(cx.window_id())).expect("both windows answer");
    assert!(ids.contains(&list_id) && ids.contains(&plan_id));

    let (release, hold) = mpsc::channel();
    plan.with(move |_| {
        let _ = hold.recv_timeout(GUARD);
    });
    let deadline = Duration::from_millis(500);
    assert_eq!(ask_windows(deadline, |cx| Some(cx.window_id())), [list_id]);
    assert_eq!(ask_windows_complete(deadline, |cx| Some(cx.window_id())), None);

    release.send(()).expect("the second window is still waiting");
    // The list has no state to save. The plan now answers the new request.
    let saved = ask_windows_complete(GUARD, move |cx| (cx.window_id() != list_id).then_some(cx.window_id()));
    assert_eq!(saved, Some(vec![plan_id]));
    plan.close();
    assert_eq!(ask_windows_complete(GUARD, |cx| Some(cx.window_id())), Some(vec![list_id]));
    list.close();
}
