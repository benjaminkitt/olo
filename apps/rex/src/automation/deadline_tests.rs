use super::*;
use tokio::sync::oneshot;

fn permit() -> (Permit, Submission) {
    Permit::test(Instant::now() + Duration::from_secs(30))
}

#[tokio::test]
async fn an_expired_request_cannot_enter_a_provider() {
    let (permit, _submission) = Permit::test(Instant::now());
    let task = async { permit.invoke(|| panic!("a stale command reached the window")) };
    permit
        .drive(task, |reply| {
            assert!(matches!(reply.unwrap(), Outcome::Interrupted { completed: 0, operation: 1, status: Status::NotStarted, .. }));
        })
        .await;
}

#[tokio::test]
async fn a_queued_item_expires_without_changing_completed_results() {
    let (permit, submission) = permit();
    let result = json!({"target":"one","status":true});
    let task = async {
        permit.begin()?;
        permit.record(|| result.clone());
        let queued = permit.item(1);
        queued.waiting()?;
        submission.cancel();
        assert!(queued.begin().is_err());
        assert!(permit.begin().is_err());
        std::future::pending().await
    };
    permit
        .drive(task, |reply| {
            let value = serde_json::to_value(reply.unwrap()).unwrap();
            assert_eq!(value["result"], "interrupted");
            assert_eq!(value["results"], json!([result]));
            assert_eq!(value["completed"], 1);
            assert_eq!(value["operation"], 2);
            assert_eq!(value["status"], "not_started");
        })
        .await;
}

#[tokio::test]
async fn a_commit_finishes_after_the_caller_leaves_but_no_later_item_starts() {
    let (permit, submission) = permit();
    let (resume, blocked) = oneshot::channel();
    let (finished, observed) = oneshot::channel();
    let task = async {
        permit.begin()?;
        drop(submission);
        blocked.await.unwrap();
        finished.send(()).unwrap();
        permit.record(|| json!(true));
        assert!(permit.item(1).begin().is_err());
        Ok(Outcome::Actions { results: vec![json!(true)] })
    };
    permit
        .drive(task, |reply| {
            assert!(matches!(reply.unwrap(), Outcome::Interrupted { status: Status::Unknown, completed: 0, operation: 1, .. }));
            resume.send(()).unwrap();
        })
        .await;
    observed.await.unwrap();
}

#[tokio::test]
async fn a_completed_command_keeps_its_result_when_the_caller_stops_waiting() {
    let (permit, submission) = permit();
    let task = async {
        assert!(Permit::current().is_none());
        permit.invoke(|| assert!(Permit::current().is_some()))?;
        assert!(Permit::current().is_none());
        let result = json!({"tab":"hello"});
        permit.record(|| result.clone());
        submission.cancel();
        Ok(Outcome::Actions { results: vec![result] })
    };
    permit
        .drive(task, |reply| {
            assert_eq!(serde_json::to_value(reply.unwrap()).unwrap(), json!({"result":"actions","results":[{"tab":"hello"}]}));
        })
        .await;
}

#[tokio::test]
async fn cancelling_open_link_differs_from_a_failure_after_confirmation() {
    for choice in [None, Some(1), Some(0)] {
        let (permit, _submission) = permit();
        let task = async {
            permit.record(|| json!("first"));
            let second = permit.item(1);
            second.transition(Status::Cancelled, None)?;
            crate::ui::files::mock_link_reply(second, choice).await?;
            Err("The selected host changed.".to_owned())
        };
        permit
            .drive(task, |reply| {
                let Outcome::Interrupted { completed: 1, results, operation: 2, status, reason } = reply.unwrap() else { panic!("expected a partial result") };
                assert_eq!(results, [json!("first")]);
                if choice == Some(0) {
                    assert_eq!(status, Status::Failed);
                    assert_eq!(reason, "The selected host changed.");
                } else {
                    assert_eq!(status, Status::Cancelled);
                    assert_eq!(reason, "Opening the link was cancelled.");
                }
            })
            .await;
    }
}

#[test]
fn a_disconnected_caller_closes_its_confirmation_without_approval() {
    use std::sync::mpsc::{self, RecvTimeoutError};
    let Some(_desk) = crate::ui::client_tests::Desk::open("ui::automation::deadline::tests::a_disconnected_caller_closes_its_confirmation_without_approval") else { return };
    let (permit, submission) = permit();
    let (choice, answer) = mpsc::channel();
    let alert = widgets::alert::open_protected_alert("Run Command", "warning", "Run this command?", &["Run", "Cancel"], move |button| {
        let _ = choice.send(button);
    });
    permit.prompt(&alert).unwrap();
    olo_kit::lint::drawn(&alert, |_| ());
    submission.cancel();
    assert!(permit.begin().is_err());
    assert!(matches!(answer.recv_timeout(Duration::from_secs(5)), Err(RecvTimeoutError::Disconnected) | Ok(None)));
}

#[test]
fn a_failed_second_command_reports_the_completed_first_result() {
    let Some(desk) = crate::ui::client_tests::Desk::open("ui::automation::deadline::tests::a_failed_second_command_reports_the_completed_first_result") else { return };
    let (done, receive) = oneshot::channel();
    let intent = serde_json::from_value(json!({
        "intent": "RunRexActionIntent",
        "action": ["client.sidebar.toggle", "unknown_command", "client.sidebar.toggle"]
    }))
    .unwrap();
    let _request = submit_until(Instant::now() + Duration::from_secs(10), intent, move |result| {
        let _ = done.send(result);
    })
    .unwrap();
    let reply = desk.hub.rt.block_on(receive).unwrap().unwrap();
    let Outcome::Interrupted { completed: 1, results, operation: 2, status: Status::Failed, .. } = reply else { panic!("expected a partial result") };
    assert_eq!(results.len(), 1);
    let shown = olo_kit::lint::drawn(&desk.window, |cx| cx.update_main_view(|view: &mut RexWindow, _| !view.side_pane.collapsed()).unwrap());
    assert_eq!(results[0], json!({"shown":shown}));
}
