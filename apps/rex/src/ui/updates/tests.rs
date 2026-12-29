use super::*;

#[test]
fn deferred_review_waits_for_a_state_change_and_cancels_on_close() {
    use std::cell::Cell;
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(async {
        for cancel in [false, true] {
            let (tx, mut wake) = tokio::sync::mpsc::channel(1);
            let mut review = Review { wake: Some(tx), ..Default::default() };
            let busy = Cell::new(true);
            let polls = Cell::new(0);
            let (_send, mut hidden) = tokio::sync::watch::channel(true);
            let wait = idle(&mut wake, &mut hidden, || {
                polls.set(polls.get() + 1);
                busy.get()
            });
            let change = async {
                tokio::task::yield_now().await;
                assert_eq!(polls.get(), 1);
                assert!(review.pending());
                if cancel {
                    review.cancel();
                } else {
                    busy.set(false);
                    review.changed();
                }
            };
            let (opened, ()) = tokio::join!(biased; wait, change);
            assert_eq!(opened.unwrap(), !cancel);
            assert_eq!(polls.get(), if cancel { 1 } else { 2 });
        }
    });
}

#[test]
fn only_the_current_source_can_supply_an_update_or_a_check_time() {
    let scratch = crate::test_dir::new("rex-update-");
    let dir = scratch.path();
    let source = SourceState { generation: "new".into(), selected: Some(updates::Source::official()), repositories: true, version: Some("1.1".into()), ..Default::default() };
    let publish = |name: &str, value: Value| std::fs::write(dir.join(name), value.to_string()).unwrap();
    publish("upgrade-test.source.json", json!(source));
    publish("upgrade-test.json", json!({"generation":"old","release":{"version":"1.2"}}));
    publish("upgrade-releases-test.json", json!({"repo":"somebody/else","at":10}));
    let old = Status::read(dir, "test").unwrap();
    assert_eq!(old.name, "unknown");
    assert!(!old.available);
    assert_eq!(old.checked, None);
    publish("upgrade-test.json", json!({"generation":"new","selected":source.selected,"release":{"version":"1.3","summary":"private notes"}}));
    publish("upgrade-releases-test.json", json!({"at":20, "newer":true}));
    let ready = Status::read(dir, "test").unwrap();
    assert_eq!(ready.name, "available");
    assert_eq!(ready.checked, Some(20));
    assert_eq!(ready.report()["available_version"], "1.3");
    assert!(!ready.report().to_string().contains("private"));
    publish("upgrade-test.json", json!({"generation":"new","selected":source.selected,"release":{"version":"1.4"}}));
    assert!(!ready.same_offer(&Status::read(dir, "test").unwrap()));
    assert!(!dir.join("upgrade-choice-test").exists());
}

#[test]
fn a_waiting_build_and_a_failed_check_are_not_current_or_ready_for_review() {
    let scratch = crate::test_dir::new("rex-build-");
    let dir = scratch.path();
    let source = SourceState { generation: "a".into(), selected: Some(updates::Source::Folder(dir.into())), checked: Some(42), folders: true, build: Some("key".into()), ..Default::default() };
    let publish = |name: &str, value: Value| std::fs::write(dir.join(name), value.to_string()).unwrap();
    publish("upgrade-test.source.json", json!(source));
    publish("upgrade-test.json", json!({"generation":"a","selected":source.selected,"programs":["olo-rex"],"waiting":true}));
    let state = Status::read(dir, "test").unwrap();
    assert_eq!(state.name, "waiting");
    assert!(!state.available);
    publish("upgrade-test.json", json!({"generation":"a","selected":source.selected,"failed":"a private path"}));
    let state = Status::read(dir, "test").unwrap();
    assert_eq!(state.name, "failed");
    assert!(!state.available);
    assert!(!state.report().to_string().contains("private"));
    assert!(!dir.join("upgrade-choice-test").exists());
}
