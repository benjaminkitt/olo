use super::*;
use crate::{
    subagents,
    went::{Place, Went},
};
use olo_rex_client::SessionView;
use serde_json::json;
use std::collections::HashSet;

fn window() -> WindowView {
    serde_json::from_value(json!({
        "window_id": "editor",
        "focused_block_id": "log",
        "layers": [
            {"kind": "tiled", "layer_id": "grid", "blocks": [{"block_id":"b"}, {"block_id":"a"}],
                "layout": {"split": {"split_id":"across", "direction":"horizontal", "ratio":0.25,
                        "before":{"block_id":"a"}, "after":{"block_id":"b"}}}},
            {"kind": "floating", "layer_id": "tools", "bounds":[0.2,0.3,0.5,0.6],
                "blocks": [{"block_id":"log"}, {"block_id":"shell"}, {"block_id":"test"}],
                "layout": {"split":{"split_id":"out", "direction":"vertical", "ratio":0.65,
                    "before":{"block_id":"shell"},
                    "after":{"split":{"split_id":"in", "direction":"vertical","ratio":0.4,
                        "before":{"block_id":"test"}, "after":{"block_id":"log"}}}}}},
            {"kind": "future", "layer_id": "notes", "blocks":[{"block_id":"paper"}]},
            {"kind": "floating", "layer_id": "closed", "state":"minimized", "blocks":[{"block_id":"hidden"}]}
        ]
    }))
    .unwrap()
}

#[test]
fn the_host_and_the_view_see_the_same_recursive_layers_in_paint_order() {
    let mut w = window();
    assert_eq!(crate::hub::panes_shown(&w), ["a", "b", "shell", "test", "log", "paper"]);
    assert_eq!(focused(&w), Some("log"));
    w.tiled_zoomed_block_id = Some("a".into());
    assert_eq!(visible_blocks(&w), ["a", "shell", "test", "log", "paper"]);
    w.zoomed_block_id = Some("log".into());
    assert_eq!(visible_blocks(&w), ["a", "paper", "log"]);
    assert_eq!(surfaces(&w).filter(|s| s.zoomed).count(), 2);
    w.layers[1].state = Some("minimized".into());
    assert_eq!(visible_blocks(&w), ["a", "paper"]);
    assert_eq!(focused(&w), Some("a"));
    w.layers[1].state = None;
    w.zoomed_block_id = None;
    assert_eq!(visible_blocks(&w), ["a", "shell", "test", "log", "paper"]);
    assert_eq!(w.layers[1].bounds, [0.2, 0.3, 0.5, 0.6]);
}

#[test]
fn only_ids_in_the_same_layer_are_targets_in_legacy_and_new_views() {
    let mut w = window();
    w.zoomed_block_id = Some("b".into());
    assert_eq!(visible_blocks(&w), ["b", "shell", "test", "log", "paper"]);
    w.zoomed_block_id = Some("stale".into());
    w.layers[0].layout.as_mut().unwrap().split.as_mut().unwrap().before.block_id = Some("hidden".into());
    assert_eq!(visible_blocks(&w), ["b", "shell", "test", "log", "paper"]);
    w.layers[0].layout = None;
    w.layers[0].blocks.clear();
    assert_eq!(visible_blocks(&w), ["shell", "test", "log", "paper"]);
    assert_eq!(minimize(&w, "log", true), ["notes"]);
    w.layers[2].state = Some("minimized".into());
    assert!(minimize(&w, "log", false).is_empty());
    w.layers[1].state = Some("minimized".into());
    assert!(visible_blocks(&w).is_empty());
    assert_eq!(focused(&w), None);
}

#[test]
fn balance_and_resize_address_the_actual_divider_in_a_split_float() {
    let mut w = window();
    assert_eq!(balance(&w, "log"), [("in".into(), 0.5), ("out".into(), 1. / 3.)]);
    assert_eq!(balance(&w, "a"), [("across".into(), 0.5)]);
    assert_eq!(resize(&w, "b", "left", 5.), Some(("across".into(), 0.20)));
    assert_eq!(resize(&w, "log", "down", 5.), Some(("in".into(), 0.45)));
    assert!(resize(&w, "log", "left", 5.).is_none());
    assert!(resize(&w, "log", "up", 100.).is_none());
    assert!(resize(&w, "log", "up", f64::NAN).is_none());
    assert_eq!(move_target(&w, "a", "right"), Some("b"));
    assert_eq!(move_target(&w, "log", "up"), Some("test"));
    assert_eq!(move_target(&w, "shell", "up"), None);
    let split = w.layers[1].layout.as_mut().unwrap().split.as_mut().unwrap();
    split.after.split.as_mut().unwrap().direction = olo_rex_client::SplitDirection::Horizontal;
    assert_eq!(balance(&w, "test"), [("in".into(), 0.5), ("out".into(), 0.5)]);
}

#[test]
fn a_queued_request_never_retargets_after_focus_changes() {
    let mut session = SessionView { revision: 7, session_id: "s".into(), active_window_id: Some("editor".into()), windows: vec![window()], ..Default::default() };
    let pin = Pin::new(&session);
    assert!(pin.check(&session).is_ok());
    session.revision = 6;
    assert!(pin.check(&session).is_err());
    session.revision = 8;
    session.windows[0].focused_block_id = Some("a".into());
    assert!(pin.check(&session).is_err());
    session.windows[0].focused_block_id = Some("log".into());
    session.session_id = "different".into();
    assert!(pin.check(&session).is_err());
    assert_eq!(tab_index(-1, 14), Some(13));
    assert_eq!(tab_index(12, 14), Some(11));
    for index in [-2, 0, 15, i64::MAX] {
        assert_eq!(tab_index(index, 14), None);
    }
    assert_eq!(tab_index(-1, 0), None);
}

#[test]
fn a_confirmed_transfer_preserves_the_child_cursor_and_only_existing_broadcasts() {
    let mut registry = subagents::SubagentRegistry::default();
    registry.entries.push(
        serde_json::from_value(json!({
            "host_key":"host","session_id":"from","id":"task","window_id":"child","block_id":"worker",
            "parent_window_id":"editor","cli":"command","title":"Counter","model":"","effort":""
        }))
        .unwrap(),
    );
    let child = serde_json::from_value(json!({"window_id":"child","layers":[{"kind":"tiled","layer_id":"one","blocks":[{"block_id":"worker"}]}]})).unwrap();
    let mut src = SessionView { session_id: "from".into(), windows: vec![window(), child], ..Default::default() };
    let mut dst = SessionView { session_id: "to".into(), ..Default::default() };
    let tabs = Tab::tree("host", &src, "child", &registry);
    assert_eq!(tabs.len(), 2);
    let moved = Transfer { host: "host".into(), from: "from".into(), to: "to".into(), tabs };
    let mut broadcasts = HashSet::from([("host".into(), "from".into(), "editor".into()), ("elsewhere".into(), "from".into(), "child".into())]);
    let mut history = Went::default();
    let place = |session: &str, id: &str| Place::Tab { host: "host".into(), session: session.into(), window: id.into(), pane: None };
    history.shows(place("from", "child"), Some("editor"));
    history.shows(place("from", "other"), Some("other"));
    assert!(!moved.confirmed(&src, &dst));
    dst.windows.push(src.windows.remove(0));
    assert!(!moved.confirmed(&src, &dst));
    dst.windows.append(&mut src.windows);
    assert!(moved.confirmed(&src, &dst));
    dst.windows[1].layers[0].blocks[0].block_id = "replacement".into();
    assert!(!moved.confirmed(&src, &dst));
    assert_eq!(registry.entries[0].session_id, "from");
    dst.windows[1].layers[0].blocks[0].block_id = "worker".into();
    subagents::transferred(&mut registry, &moved);
    moved.move_broadcast(&mut broadcasts);
    history.transferred(&moved);
    assert_eq!(registry.entries[0].session_id, "to");
    assert_eq!(registry.entries[0].parent_window_id, "editor");
    assert_eq!(broadcasts, HashSet::from([("host".into(), "to".into(), "editor".into()), ("elsewhere".into(), "from".into(), "child".into())]));
    assert_eq!(history.chosen("host", "to", "editor", false, |_| true), "child");
    assert_eq!(history.step(-1, |_| true), Some(place("to", "child")));
    assert_eq!(history.step(1, |_| true), Some(place("from", "other")));
}

#[test]
fn a_close_never_includes_panes_added_while_waiting_for_confirmation() {
    let mut session = SessionView { session_id: "s".into(), windows: vec![window()], ..Default::default() };
    let keep = Closing::capture(&session, Close::Tab, false).unwrap();
    let last = Closing::capture(&session, Close::Tab, true).unwrap();
    assert_eq!(keep.scope, Close::Tab);
    assert_eq!(last.scope, Close::Session);
    let others = Closing::capture(&session, Close::OtherPanes, true).unwrap();
    assert!(!others.panes.iter().any(|id| id == "log"));
    assert!(others.current(&session));
    assert!(Closing::capture(&session, Close::OtherTabs, true).is_err());
    session.windows[0].layers[0].blocks.push(BlockInfo { block_id: "later".into(), ..Default::default() });
    for pending in [keep, last, others] {
        assert!(!pending.current(&session));
    }
    session.windows.clear();
    assert!(Closing::capture(&session, Close::Tab, true).is_err());
}

#[test]
fn restore_only_the_minimized_floats_selected_from_this_tab() {
    let mut w = window();
    let one = vec!["closed".into()];
    let both = vec!["tools".into(), "closed".into()];
    assert!(restorable(&w, &one));
    assert!(!restorable(&w, &both));
    assert!(!restorable(&w, &[]));
    assert!(!restorable(&w, &["closed".into(), "closed".into()]));
    w.layers[1].state = Some("minimized".into());
    assert!(restorable(&w, &both));
    assert!(restorable(&w, &one));
    w.layers[0].state = Some("minimized".into());
    assert!(!restorable(&w, &["grid".into()]));
    w.layers[1].layer_id = "other".into();
    assert!(!restorable(&w, &both));
    assert!(restorable(&w, &one));
}

#[test]
fn restoring_a_split_float_reveals_its_children_and_keeps_the_tile_zoom() {
    let mut w = window();
    w.tiled_zoomed_block_id = Some("b".into());
    w.layers[1].state = Some("minimized".into());
    assert_eq!(visible_blocks(&w), ["b", "paper"]);
    focus(&mut w, "test");
    assert_eq!(visible_blocks(&w), ["b", "shell", "test", "log", "paper"]);
    assert_eq!(focused(&w), Some("test"));
    w.zoomed_block_id = Some("log".into());
    focus(&mut w, "a");
    assert_eq!(focused(&w), Some("a"));
    assert!(!zoomed(&w));
}

#[test]
fn close_boxes_name_their_own_tab_and_pane_independent_of_focus() {
    let other = WindowView { window_id: "blank".into(), ..Default::default() };
    let mut view = SessionView { windows: vec![other, window()], ..Default::default() };
    let tab = Closing::at(&view, Some("editor"), None, true).unwrap();
    let pane = Closing::at(&view, None, Some("shell"), true).unwrap();
    assert_eq!(tab.scope, Close::Tab);
    assert_eq!(pane.panes, ["shell"]);
    assert!(tab.current(&view) && pane.current(&view));
    view.windows[1].focused_block_id = Some("test".into());
    assert!(tab.current(&view) && pane.current(&view));
    view.windows[1].layers[1].blocks.pop();
    assert!(!tab.current(&view) && !pane.current(&view));
    assert!(Closing::at(&view, Some("blank"), Some("shell"), false).is_err());
}

#[test]
fn automatic_balance_stays_in_the_layer_the_split_was_created_in() {
    let view = SessionView { windows: vec![window()], ..Default::default() };
    assert_eq!(after_split(&view, "a", "b"), Some(vec![("across".into(), 0.5)]));
    assert_eq!(after_split(&view, "log", "test"), Some(balance(&view.windows[0], "log")));
    assert_eq!(after_split(&view, "log", "shell"), None);
    assert_eq!(after_split(&view, "log", "a"), None);
    assert_eq!(after_split(&view, "log", "closed"), None);
}

#[test]
fn closing_a_float_never_closes_panes_that_left_it_during_confirmation() {
    let mut view = SessionView { windows: vec![window()], ..Default::default() };
    assert!(Closing::floating(&view, "grid", true).is_err());
    let plan = Closing::floating(&view, "tools", true).unwrap();
    assert_eq!(plan.scope, Close::Layer);
    assert_eq!(plan.panes, ["log", "shell", "test"]);
    assert!(plan.current(&view));
    let moved = view.windows[0].layers[1].blocks.pop().unwrap();
    view.windows[0].layers[2].blocks.push(moved);
    assert!(!plan.current(&view));
    view.windows[0].layers.retain(|l| l.layer_id == "tools");
    assert_eq!(Closing::floating(&view, "tools", false).unwrap().scope, Close::Tab);
    assert_eq!(Closing::floating(&view, "tools", true).unwrap().scope, Close::Session);
}

#[test]
fn temporary_pane_cleanup_requires_both_ids_in_the_new_tab_and_nothing_else() {
    let mut w = window();
    w.layers.truncate(1);
    let mut view = SessionView { windows: vec![w], ..Default::default() };
    assert!(new_tab_placement(&view, "editor", "a", Some("b")));
    assert!(!new_tab_placement(&view, "editor", "a", None));
    assert!(!new_tab_placement(&view, "editor", "a", Some("a")));
    assert!(!new_tab_placement(&view, "other", "a", Some("b")));
    assert!(!new_tab_placement(&view, "editor", "a", Some("other")));
    let blocks = &mut view.windows[0].layers[0].blocks;
    blocks.push(BlockInfo { block_id: "extra".into(), ..Default::default() });
    assert!(!new_tab_placement(&view, "editor", "a", Some("b")));
    view.windows[0].layers[0].blocks.retain(|b| b.block_id == "a");
    assert!(new_tab_placement(&view, "editor", "a", None));
    assert!(!new_tab_placement(&view, "editor", "a", Some("b")));
}

#[test]
fn renaming_keeps_the_original_session_tab_or_pane_and_accepts_only_valid_blanks() {
    let mut view = SessionView { session_id: "s".into(), label: "Work".into(), windows: vec![window()], ..Default::default() };
    let session = Label::Session;
    let tab = Label::Tab("editor".into());
    let pane = Label::Pane { tab: "editor".into(), pane: "log".into() };
    assert_eq!(session.current(&view), Some("Work"));
    assert!(!session.accepts("  "));
    assert!(tab.accepts("") && pane.accepts(""));
    view.windows[0].label = "Review".into();
    view.windows[0].layers[1].blocks[0].label = "Output".into();
    view.windows.insert(0, WindowView { window_id: "other".into(), label: "Review".into(), ..Default::default() });
    assert_eq!(tab.current(&view), Some("Review"));
    assert_eq!(pane.current(&view), Some("Output"));
    view.windows.remove(1);
    assert_eq!(tab.current(&view), None);
    assert_eq!(pane.current(&view), None);
}

#[test]
fn a_group_split_uses_only_this_panes_ancestors_and_counts_the_new_fraction() {
    let mut view = SessionView { session_id: "s".into(), windows: vec![window()], ..Default::default() };
    assert_eq!(Arrangement::anchors(&view, "log"), [("log".into(), 1), ("in".into(), 2), ("out".into(), 3)]);
    let split = json!({"mode":"split","direction":"left","percent":30,"pair":true,"anchor_id":"in"});
    let plan = Arrangement::capture(&view, &split).unwrap();
    let data = plan.split(Some(&json!({"cwd":"/host/sample"}))).unwrap();
    assert_eq!(data["session_id"], "s");
    assert_eq!(data["anchor_id"], "in");
    assert_eq!(data["direction"], "horizontal");
    assert_eq!(data["side"], "before");
    assert_eq!(data["ratio"], 0.3);
    let inserted = &data["layout"]["split"];
    assert_eq!(inserted["direction"], "vertical");
    assert_eq!(inserted["ratio"], 0.5);
    for side in ["before", "after"] {
        assert_eq!(inserted[side]["block"]["options"]["cwd"], "/host/sample");
    }
    let mut other = split.clone();
    other["direction"] = json!("down");
    other["pair"] = json!(false);
    let data = Arrangement::capture(&view, &other).unwrap().split(None).unwrap();
    assert_eq!(data["direction"], "vertical");
    assert_eq!(data["side"], "after");
    assert_eq!(data["ratio"], 0.7);
    assert!(data["layout"]["block"].get("options").is_none());
    for invalid in ["test", "across", "hidden", "gone"] {
        other["anchor_id"] = json!(invalid);
        assert!(Arrangement::capture(&view, &other).is_err());
    }
    for invalid in [json!(0), json!(100), json!(1.5), json!("50")] {
        let mut other = split.clone();
        other["percent"] = invalid;
        assert!(Arrangement::capture(&view, &other).is_err());
    }
    view.revision += 1;
    view.windows[0].layers[1].layout.as_mut().unwrap().split.as_mut().unwrap().ratio = 0.54;
    assert!(plan.current(&view));
    let nested = view.windows[0].layers[1].layout.as_mut().unwrap().split.as_mut().unwrap().after.split.as_mut().unwrap();
    std::mem::swap(&mut nested.before, &mut nested.after);
    assert!(!plan.current(&view));
}

#[test]
fn swaps_keep_both_tabs_and_refuse_hidden_moved_or_replaced_panes() {
    let other = serde_json::from_value(json!({"window_id":"docs","focused_block_id":"notes",
        "layers":[{"kind":"tiled","layer_id":"sheet","blocks":[{"block_id":"notes"}],"layout":{"block_id":"notes"}}]}))
    .unwrap();
    let mut view = SessionView { session_id: "s".into(), active_window_id: Some("editor".into()), windows: vec![window(), other], ..Default::default() };
    let swap = |id: &str| json!({"mode":"swap","block_id":id});
    let plan = Arrangement::capture(&view, &swap("notes")).unwrap();
    assert_eq!(plan.swap(), Some(("log", "notes")));
    for id in ["log", "hidden", "gone"] {
        assert!(Arrangement::capture(&view, &swap(id)).is_err());
    }
    assert_eq!(Arrangement::capture(&view, &swap("test")).unwrap().swap(), Some(("log", "test")));
    view.windows.swap(0, 1);
    view.windows[0].label = view.windows[1].label.clone();
    assert!(plan.current(&view));
    view.windows[0].window_id = "new".into();
    assert!(!plan.current(&view));
    view.windows[0].window_id = "docs".into();
    view.windows[1].focused_block_id = Some("test".into());
    assert!(!plan.current(&view));
    view.windows[1].focused_block_id = Some("log".into());
    view.windows[0].layers[0].blocks.clear();
    assert!(!plan.current(&view));
}
