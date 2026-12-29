use super::*;
use olo_rex_client::{ServerStatus, SessionSummary};

#[test]
fn manual_marks_return_once_to_their_original_server_and_session() {
    let mut host = HostRuntime::demo_connected("coast", "Coast", "", Vec::new());
    let mark = || HashMap::from([("pane".to_owned(), PaneMark { unread: true, reporter: Some(Arc::new(olo_rex_client::ProcessOwner { pid: 37, name: "fixture".into() })) })]);
    let entries = || Some(Box::new(ManualMarks { server: "first".into(), sessions: ["editor", "logs", "closed"].map(|key| (key.into(), mark())).into() }));
    host.session_summaries = ["editor", "logs"].map(|session| SessionSummary { session_id: session.into(), label: "Studio".into() }).into();
    for instance in ["", "second", "first"] {
        host.pending_marks = entries();
        host.server_status = Some(ServerStatus { instance_id: instance.into(), ..Default::default() });
        host.check_marks();
        assert!(host.take_marks("closed").is_none());
        for id in ["logs", "editor"] {
            assert_eq!(host.take_marks(id), (instance == "first").then(mark));
            assert!(host.take_marks(id).is_none());
        }
        assert!(host.pending_marks.is_none());
    }
}
