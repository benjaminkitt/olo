//! The floating notice and deferred update review share a workspace.
use super::*;

fn show(desk: &Desk, serial: u64) {
    drawn(&desk.window, move |cx| {
        cx.update_main_view(|view: &mut RexWindow, cx| {
            view.message(WinMsg::StartFeedback(serial), cx);
            view.message(WinMsg::Confirmation(serial, "Saved.".into()), cx);
        })
        .unwrap();
    });
}

fn close_button(desk: &Desk) -> Point<Pixels> {
    drawn(&desk.window, |cx| {
        let name = olo_kit::words::tr("Dismiss Notice");
        cx.agent_nodes().iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == name)).expect("notice close button").bounds.center()
    })
}

fn status(desk: &Desk) -> (bool, bool) {
    drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, _| (view.notice.text().is_some(), view.window_requests.review.pending())).unwrap())
}

#[test]
fn hovering_pauses_the_notice_and_leaving_rearms_its_original_timer() {
    let Some(desk) = Desk::open("notices::hovering_pauses_the_notice_and_leaving_rearms_its_original_timer") else { return };
    let profile = crate::test_dir::new("rex-notice-hover-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    select_copy_test_pane(&desk);
    let pointer = |at| {
        drawn(&desk.window, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
    };
    let timers = || drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, _| (view.notice.until(), view.due.when())).unwrap());
    let away = point(px(450.0), px(320.0));
    pointer(away);
    show(&desk, 1);
    let (Some(original), timer) = timers() else { panic!("No notice deadline") };
    assert_eq!(timer, Some(original));
    pointer(close_button(&desk));
    assert_eq!(timers(), (None, None));
    assert_eq!(status(&desk), (true, false));
    pointer(away);
    let (Some(resumed), timer) = timers() else { panic!("The timer did not resume") };
    assert!(resumed >= original);
    assert_eq!(timer, Some(resumed));
    assert_eq!(desk.run("client.notice.dismiss"), Value::Null);
    assert_eq!(timers(), (None, None));
}

#[test]
fn a_press_on_one_notice_cannot_dismiss_a_replacement_with_the_same_label() {
    let Some(desk) = Desk::open("notices::a_press_on_one_notice_cannot_dismiss_a_replacement_with_the_same_label") else { return };
    let profile = crate::test_dir::new("rex-notice-replace-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    select_copy_test_pane(&desk);
    show(&desk, 1);
    let at = close_button(&desk);
    let press = |down| {
        drawn(&desk.window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
    };
    press(true);
    show(&desk, 2);
    assert_eq!(close_button(&desk), at);
    press(false);
    assert_eq!(status(&desk), (true, false));
    press(true);
    press(false);
    assert_eq!(status(&desk), (false, false));
}

#[test]
fn dismissing_a_visible_notice_leaves_a_pending_update_review_alone() {
    let Some(desk) = Desk::open("notices::dismissing_a_visible_notice_leaves_a_pending_update_review_alone") else { return };
    let profile = crate::test_dir::new("rex-notice-review-");
    let _client = crate::HostedRex::prepare(profile.path()).unwrap();
    select_copy_test_pane(&desk);
    // Retain the pending receiver without polling its future. Nothing asks the desktop about an update.
    let review = || drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, cx| view.run_command("client.update.accept_when_idle", None, cx)).unwrap());
    let _pending = review();
    show(&desk, 1);
    assert_eq!(status(&desk), (true, true));
    assert_eq!(desk.run("client.notice.dismiss"), Value::Null);
    assert_eq!(status(&desk), (false, true));
    show(&desk, 2);
    desk.click(olo_kit::words::tr("Dismiss Notice"));
    assert_eq!(status(&desk), (false, true));
    show(&desk, 3);
    desk.click(olo_kit::words::tr("Cancel Update Review"));
    assert_eq!(status(&desk), (true, false));
    desk.click(olo_kit::words::tr("Dismiss Notice"));
    assert_eq!(status(&desk), (false, false));
    let _again = review();
    assert_eq!(status(&desk), (false, true));
    assert_eq!(desk.run("client.notice.dismiss"), Value::Null);
    assert_eq!(status(&desk), (false, false));
}
