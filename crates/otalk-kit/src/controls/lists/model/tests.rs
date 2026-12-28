use super::*;

fn row(key: &str, selected: bool) -> Node {
    let mut node = Node { kind: "ListItem".into(), key: key.into(), ..Default::default() };
    node.props.insert("id".into(), key.into());
    node.props.insert("selected".into(), selected.into());
    node.callbacks.insert("press".into(), 1);
    node
}

fn items(order: &str, selected: &str) -> Node {
    let mut node = Node { kind: "ItemList".into(), key: "tasks".into(), ..Default::default() };
    for key in order.split_whitespace() {
        let mut entry = row(key, key == selected);
        match key {
            "#" => {
                entry.kind = "Text".into();
                entry.callbacks.clear();
                entry.props.insert("style".into(), "heading".into());
            }
            "x" => {
                entry.props.insert("disabled".into(), true.into());
            }
            "." => {
                entry.props.insert("hidden".into(), true.into());
            }
            _ => {}
        }
        node.children.push(entry);
    }
    node
}

fn rows(start: usize, order: &str) -> Slice {
    let mut list = items(order, "");
    list.kind = "Rows".into();
    list.props.insert("count".into(), 100.into());
    for (i, node) in list.children.iter_mut().enumerate() {
        let item = std::mem::take(node);
        node.props.insert("row".into(), (start + i).into());
        node.children.push(item);
    }
    Slice::read(&list)
}

#[test]
fn a_late_reply_acknowledges_the_requested_item_without_moving_the_cursor_back() {
    let mut model = Model::default();
    model.publish(Slice::read(&items("A B C D", "A")), None, 1, false);
    model.browse(1, true);
    model.requested(2, model.active().unwrap().key.clone());
    model.browse(3, true);
    assert_eq!(model.publish(Slice::read(&items("A B C D", "B")), None, 2, true), None);
    assert_eq!(model.active().unwrap().key.id, "D");
    assert_eq!(model.publish(Slice::read(&items("A D B C", "B")), None, 3, true), Some(1));
    assert_eq!(model.active().unwrap().key.id, "D");
    assert_eq!(model.publish(Slice::read(&items("A D B C", "C")), None, 4, true), Some(3));
    assert_eq!(model.active().unwrap().key.id, "C");
}

#[test]
fn headings_and_disabled_items_count_in_the_page_but_cannot_be_chosen() {
    let mut model = Model::default();
    model.publish(Slice::read(&items("# A x . # B # x", "")), None, 1, true);
    assert_eq!(model.at(), Some(1));
    assert_eq!(model.slice.group(1), 0);
    assert_eq!(model.browse(2, true), Some(5));
    assert_eq!(model.slice.group(5), 4);
    assert_eq!(model.browse(7, true), Some(5));
    assert_eq!(model.browse(0, false), Some(1));
    assert_eq!(model.browse(4, false), Some(1));
    model.publish(Slice::read(&items("# Z . x B", "")), None, 2, true);
    assert_eq!(model.active().unwrap().key.id, "Z");
    model.browse(4, true);
    model.publish(Slice::read(&items("# Z . x", "")), None, 3, true);
    assert_eq!(model.active().unwrap().key.id, "Z");
}

#[test]
fn a_missing_click_can_only_move_the_cursor_when_the_slice_arrives() {
    let mut model = Model::default();
    model.publish(rows(0, "A B"), None, 1, true);
    model.click(40);
    assert_eq!(model.waiting(), Some(40));
    assert!(model.active().is_none());
    assert_eq!(model.publish(rows(38, "J K # M"), None, 2, true), None);
    assert_eq!(model.at(), Some(0));
    assert!(model.active().is_none());
    model.click(70);
    assert_eq!(model.publish(rows(69, "T U V"), None, 3, true), None);
    assert_eq!(model.active().unwrap().key.id, "U");
    assert!(!model.keyboard);
}

#[test]
fn moving_again_and_scrolling_cancel_the_old_destination() {
    let mut model = Model::default();
    model.publish(rows(0, "A B"), Some(0), 1, true);
    model.browse(99, false);
    assert_eq!(model.waiting(), Some(99));
    model.browse(model.at().unwrap() - 1, false);
    model.publish(rows(96, "Y Z # x"), Some(0), 2, true);
    assert_eq!(model.active().unwrap().key.id, "Z");
    model.browse(0, true);
    model.pending_y = Some(-0.2);
    assert!(!model.scrolled(0., 1.5));
    assert!(model.scrolled(-520., 1.5));
    model.publish(rows(0, "A B"), Some(0), 3, true);
    assert_eq!(model.at(), Some(97));
    assert!(model.active().is_none());
    model.browse(50, true);
    model.publish(rows(80, "R S"), Some(80), 4, true);
    assert_eq!(model.active().unwrap().key.id, "R");
}

#[test]
fn reveal_keeps_the_job_across_pages_and_tracks_its_new_position() {
    let mut model = Model::default();
    model.publish(rows(0, "A B C"), Some(0), 1, true);
    model.browse(1, true);
    assert_eq!(model.publish(rows(0, "B A C"), Some(2), 2, true), Some(2));
    assert_eq!(model.active().unwrap().index, 0);
    assert_eq!(model.publish(rows(70, "X Y Z"), Some(71), 3, true), Some(71));
    assert!(model.active().is_none());
    model.publish(rows(0, "Q A C"), Some(71), 4, true);
    assert!(model.active().is_none());
    model.publish(rows(0, "Q A B"), Some(71), 5, true);
    assert_eq!(model.active().unwrap().key.id, "B");
    assert_eq!(model.active().unwrap().index, 2);
}

#[test]
fn end_keeps_its_destination_when_a_selection_enters_the_new_slice() {
    let mut model = Model::default();
    model.publish(rows(0, "A B C"), None, 1, false);
    model.browse(99, false);
    model.pending_y = Some(-2400.);
    assert!(model.scrolled(-520., 1.25));
    assert_eq!(model.at(), Some(0));
    assert_eq!(model.publish(rows(95, "V W X Y Z"), None, 2, true), None);
    assert_eq!(model.at(), Some(0));
    model.publish(rows(0, "A B C"), None, 3, true);
    model.browse(99, false);
    let mut end = rows(95, "V W X Y Z");
    end.selected = Some(Cursor { index: 95, key: end.key(95).unwrap().clone() });
    assert_eq!(model.publish(end, None, 4, true), Some(99));
    assert_eq!(model.active().unwrap().key.id, "Z");
}

#[test]
fn sorting_keeps_the_unselected_cursor_and_reveals_a_heading_over_disabled_rows() {
    let mut model = Model::default();
    model.publish(rows(0, "A # x B C"), Some(0), 1, false);
    model.browse(1, true);
    assert_eq!(model.slice.group(3), 1);
    assert_eq!(model.publish(rows(0, "# x B C A"), Some(4), 2, true), Some(2));
    assert_eq!(model.active().unwrap().key.id, "B");
    assert_eq!(model.slice.group(2), 0);
}

#[test]
fn delivery_checks_the_current_parent_item_and_action() {
    let mut frame = View { nodes: vec![items("A B", "")], ..Default::default() };
    let target = Target { list: "tasks".into(), virtual_rows: false, parent_source: (0, 0), nested: false, item: Key::of(&frame.nodes[0].children[0]), action: "press", after_press: None };
    let valid = |view: &View| target.current(view.nodes[0].children.iter().find(|n| n.key == "A").unwrap(), view);
    frame.nodes[0].children.reverse();
    assert!(valid(&frame));
    frame.nodes[0].children[1].props.insert("hidden".into(), true.into());
    assert!(!valid(&frame));
    frame.nodes[0].children[1].props.remove("hidden");
    frame.nodes[0].key = "other".into();
    assert!(!valid(&frame));
    frame.nodes[0].key = "tasks".into();
    frame.nodes[0].children[1].props.remove("id");
    assert!(!valid(&frame));
    let key = Key::of(&frame.nodes[0].children[1]);
    frame.nodes[0].children[1].props.insert("name".into(), "Replacement".into());
    assert_ne!(Key::of(&frame.nodes[0].children[1]), key);
}

#[test]
fn only_the_second_action_of_return_can_expire_with_the_row() {
    let mut frame = View { nodes: vec![items("A B", "")], ..Default::default() };
    let row = &mut frame.nodes[0].children[0];
    row.props.insert("name".into(), "Pump".into());
    row.callbacks.insert("double_press".into(), 2);
    let mut guard = Target { list: "tasks".into(), virtual_rows: false, parent_source: (0, 0), nested: false, item: Key::of(row), action: "double_press", after_press: Some(1) };
    assert!(guard.current(&frame.nodes[0].children[0], &frame));
    frame.nodes[0].children[0].callbacks.remove("double_press");
    assert!(!guard.current(&frame.nodes[0].children[0], &frame));
    assert!(!guard.retired(&frame));
    frame.nodes[0].children[0].callbacks.insert("double_press".into(), 3);
    frame.nodes[0].children[0].props.insert("name".into(), "Filter".into());
    let changed = &frame.nodes[0].children[0];
    assert!(guard.item.follows(&Key::of(changed)));
    assert!(!guard.current(changed, &frame));
    assert!(guard.retired(&frame));
    frame.nodes[0].children.remove(0);
    assert!(guard.retired(&frame));
    guard.after_press = None;
    assert!(!guard.retired(&frame));
    guard.action = "press";
    guard.after_press = Some(1);
    assert!(!guard.retired(&frame));
}

#[test]
fn a_reordered_partial_list_never_activates_the_old_position() {
    let mut model = Model::default();
    model.publish(rows(0, "A B C D"), None, 1, true);
    model.browse(1, true);
    model.publish(rows(0, "A X C D"), None, 2, true);
    assert!(model.replaced());
    assert!(model.active().is_none());
    assert_eq!(model.at(), Some(1));
    model.publish(rows(70, "W B Y Z"), None, 3, true);
    assert_eq!(model.active().unwrap().index, 71);
    assert!(!model.replaced());
    let mut shorter = rows(9, "K L M N");
    shorter.total = 13;
    model.publish(shorter, None, 4, true);
    assert_eq!(model.at(), Some(12));
    assert!(model.active().is_none());
    assert_eq!(model.browse(11, false), Some(11));
    assert_eq!(model.active().unwrap().key.id, "M");
}

#[test]
fn a_read_only_picker_or_matrix_keeps_each_job_in_the_tab_order() {
    for kind in ["DatePicker", "ToggleMatrix"] {
        let mut list = items("A B", "");
        let control = Node { kind: kind.into(), ..Default::default() };
        list.children.push(Node { kind: "ListItem".into(), children: vec![control], ..Default::default() });
        assert!(Slice::read(&list).mixed, "{kind}");
        list.children[2].children[0].props.insert("away".into(), true.into());
        assert!(!Slice::read(&list).mixed, "{kind}");
    }
}
