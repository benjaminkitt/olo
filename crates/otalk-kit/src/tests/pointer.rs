//! Pointer gestures that cross the point where a window is asked to vote.

use super::*;
use olo_kit::{MouseButton, Pixels, Point, point};

fn open(width: f32) -> (Hub, mpsc::Receiver<HubEvent>) {
    let desktop = Desktop::new("olo.otalk-select", "Counter", || counter_with_note(1, "Review the tide chart")).size(width, 360.);
    let (tx, events) = mpsc::channel();
    let mut hub = Hub::new(
        Arc::new(desktop.options),
        Proxy::new(move |event| {
            let _ = tx.send(*event.downcast::<HubEvent>().unwrap());
        }),
    );
    hub.open(None);
    wait(&hub.windows[&1]);
    (hub, events)
}

fn at(window: &WindowHandle<Window>, name: &str) -> Point<Pixels> {
    // A pause can add Cancel to the menu bar on the next frame.
    let nodes = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
    let field = nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("Missing {name} in {nodes:?}"));
    point(px(field.x + 8.), px(field.y + 8.))
}

fn motion(window: &WindowHandle<Window>, to: Point<Pixels>, down: bool) {
    on(window, move |_, cx| cx.headless_move(to, down.then_some(MouseButton::Left), Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
}

fn button(window: &WindowHandle<Window>, at: Point<Pixels>, down: bool) {
    on(window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
}

fn select(window: &WindowHandle<Window>, name: &str) -> Point<Pixels> {
    let start = at(window, name);
    let end = point(start.x + px(35.), start.y);
    motion(window, start, false);
    button(window, start, true);
    motion(window, end, true);
    wait(window);
    end
}

fn selection(window: &WindowHandle<Window>, key: &'static str) -> Value {
    on(window, move |w, cx| json!(w.controls.inputs.save(cx))[key]["selection"].clone())
}

#[test]
fn a_vote_waits_for_a_selection_in_a_native_text_control() {
    let _lint = Lint::new();
    let (hub, _) = open(520.);
    let window = &hub.windows[&1];
    for (turn, name) in [(1, "Note"), (2, "Field")] {
        let field = lint::nodes(window).into_iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
        let end = select(window, name);
        let waiting = on(window, move |w, cx| {
            w.message(Message::Pause(turn), cx);
            let r = w.revision.as_ref().unwrap();
            r.paused_at.is_none() && r.deferred.is_some() && r.waiting == Some("Release the pointer to update.")
        });
        assert!(waiting, "The window voted while selecting text in {name}.");
        // Pause changes the menu bar at the next draw. Read the field
        // and its Cancel button from that same frame.
        let nodes = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
        let cancel = nodes.iter().find(|n| n.name.as_deref() == Some("Cancel")).unwrap();
        assert!(cancel.y + cancel.height <= menu::BAR_HEIGHT);
        let current = nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
        assert_eq!((current.x, current.y, current.width, current.height), (field.x, field.y, field.width, field.height));
        if turn == 1 {
            button(window, end, false);
        } else {
            on(window, |w, cx| w.window_activated(false, cx));
        }
        lint::until_drawn(window, name, |w, _| w.revision.as_ref().is_some_and(|r| r.paused_at.is_some()));
        on(window, move |w, cx| w.message(Message::Decision(turn, Ok(())), cx));
        wait(window);
    }
    assert_eq!(read(window, "Note"), "Review the tide chart");
    window.close();
}

#[test]
fn deactivating_a_field_ends_the_drag_without_changing_the_selection() {
    let _lint = Lint::new();
    let (hub, _) = open(520.);
    let window = &hub.windows[&1];
    let end = select(window, "Field");
    let before = selection(window, "field");
    assert_ne!(before["start"], before["end"]);
    on(window, |w, cx| w.window_activated(false, cx));
    on(window, |w, cx| w.window_activated(true, cx));
    motion(window, point(px(1.), end.y), false);
    assert_eq!(selection(window, "field"), before);
    window.close();
}

fn move_word(window: &WindowHandle<Window>) -> Point<Pixels> {
    let end = select(window, "Note");
    button(window, end, false);
    let range = selection(window, "note");
    assert_ne!(range["start"], range["end"]);
    let start = point(end.x - px(16.), end.y);
    motion(window, start, false);
    button(window, start, true);
    motion(window, end, true);
    end
}

#[test]
fn an_unrelated_release_cannot_drop_a_word_after_deactivation() {
    let _lint = Lint::new();
    let (hub, _) = open(520.);
    let window = &hub.windows[&1];
    let end = move_word(window);
    on(window, |w, cx| w.window_activated(false, cx));
    on(window, |w, cx| w.window_activated(true, cx));
    let blank = at(window, "Count");
    motion(window, blank, false);
    button(window, blank, true);
    button(window, point(end.x + px(200.), end.y), false);
    wait(window);
    assert_eq!(read(window, "Note"), "Review the tide chart");
    window.close();
}

#[test]
fn the_display_takes_the_release_when_the_word_leaves_its_editor() {
    let _lint = Lint::new();
    let (hub, events) = open(520.);
    let window = &hub.windows[&1];
    move_word(window);
    motion(window, at(window, "Count"), true);
    // The headless display declines a native drag. The original
    // window gets a completion, but no mouse-up event.
    on(window, |w, cx| w.message(Message::Pause(4), cx));
    assert!(events.recv_timeout(Duration::from_secs(5)).is_ok_and(|e| matches!(e, HubEvent::Ready { turn: 4, .. })));
    on(window, |w, cx| w.message(Message::Decision(4, Ok(())), cx));
    assert_eq!(read(window, "Note"), "Review the tide chart");
    window.close();
}

#[test]
fn a_release_in_another_window_cannot_leave_a_pending_click() {
    let _lint = Lint::new();
    let (hub, _) = open(520.);
    let window = &hub.windows[&1];
    let add = at(window, "Add");
    motion(window, add, false);
    button(window, add, true);
    on(window, |w, cx| w.window_activated(false, cx));
    on(window, |w, cx| w.window_activated(true, cx));
    let blank = at(window, "Count");
    motion(window, blank, false);
    button(window, blank, true);
    motion(window, add, true);
    button(window, add, false);
    wait(window);
    assert_eq!(read(window, "Count"), "0");
    window.close();
}

#[test]
fn dismissing_a_menu_with_cancel_cannot_let_the_vote_through() {
    let _lint = Lint::new();
    let (hub, events) = open(520.);
    let window = &hub.windows[&1];
    assert!(on(window, |w, cx| {
        let shown = menu::context_menu(cx, Menu::new("Edit").item("Copy", "copy"), point(px(8.), px(64.)), |_, _| ()).is_some();
        w.message(Message::Pause(7), cx);
        shown && w.revision.as_ref().unwrap().deferred.is_some()
    }));
    let cancel = at(window, "Cancel");
    motion(window, cancel, false);
    button(window, cancel, true);
    // Run the scheduled retry at this exact point in the click.
    let ready = on(window, |w, cx| {
        assert!(menu::open_menus(cx).is_empty());
        if let Some(timer) = w.revision.as_mut().unwrap().deferred.take() {
            cx.cancel(timer);
        }
        w.next(cx);
        w.revision.as_ref().unwrap().paused_at.is_some()
    });
    assert!(!ready);
    button(window, cancel, false);
    assert!(events.recv_timeout(Duration::from_secs(3)).is_ok_and(|e| matches!(e, HubEvent::Cancel(7))));
    on(window, |w, cx| w.message(Message::Decision(7, Ok(())), cx));
    window.close();
}

#[test]
fn only_visible_menu_titles_open_directly_during_an_update() {
    let _lint = Lint::new();
    let (hub, _) = open(320.);
    let window = &hub.windows[&1];
    on(window, |w, cx| {
        w.revision = Some(Revision::new(8, true));
        w.revision.as_mut().unwrap().waiting = Some("Release the pointer to update.");
        cx.invalidate();
    });
    let nodes = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes);
    let names: Vec<_> = nodes.into_iter().filter(|n| n.role == "MenuBarItem").filter_map(|n| n.name).collect();
    assert!(names.iter().any(|n| n == "More Menus"), "{names:?}");
    assert!(!names.iter().any(|n| n == "Actions"), "{names:?}");
    assert!(!on(window, |_, cx| menu::open_bar_menu_titled(cx, "Actions")));
    assert!(on(window, |_, cx| menu::open_menu_by_key(cx, "Actions")));
    assert!(on(window, |_, cx| menu::open_menus(cx).len() >= 2));
    on(window, |w, cx| {
        menu::put_away(cx);
        w.message(Message::Decision(8, Ok(())), cx);
    });
    window.close();
}

const LEVELS: &str = r#"app Mixer {
    state gain = 0.5
    state label = "Items"
    view {
        Column(grow:1,gap:8,pad:12) {
            Slider(gain,id:"gain",name:"Gain",from:0,to:1,step:0.01,change:v=>gain=v)
            Field(label,id:"label",name:"Caption",change:t=>label=t)
            Table(id:"ledger",name:"Ledger",rows:10000,columns:2,grow:1,row_height:24,column_width:110,
                heading:c=>Text("Column {c}"),cell:(r,c)=>Text("Cell {r} {c}"))
        }
    }
}"#;

fn lose_press(window: &WindowHandle<Window>, start: Point<Pixels>) {
    motion(window, start, false);
    button(window, start, true);
    wait(window);
    on(window, |w, cx| w.window_activated(false, cx));
    on(window, |w, cx| w.window_activated(true, cx));
}

#[test]
fn dragging_a_caption_cannot_change_a_slider_after_a_lost_release() {
    let _lint = Lint::new();
    let hub = sample(LEVELS);
    let window = &hub.windows[&1];
    let gain = at(window, "Gain");
    lose_press(window, point(gain.x + px(150.), gain.y));
    let before = read(window, "Gain");
    let end = select(window, "Caption");
    button(window, end, false);
    wait(window);
    assert_eq!(read(window, "Gain"), before);
    window.close();
}

#[test]
fn dragging_another_control_cannot_move_an_abandoned_scroll_knob() {
    let _lint = Lint::new();
    let hub = sample(LEVELS);
    let window = &hub.windows[&1];
    let track = lint::nodes(window).into_iter().find(|n| n.role == "ScrollBar" && n.enabled && n.height > n.width).unwrap();
    let thumb = point(px(track.x + track.width / 2.), px(track.y + 6.));
    lose_press(window, thumb);
    let start = at(window, "Caption");
    motion(window, start, false);
    button(window, start, true);
    let to = point(start.x, thumb.y + px(100.));
    motion(window, to, true);
    button(window, to, false);
    wait(window);
    let y = on(window, |w, _| w.controls.offsets()["ledger"].1);
    assert_eq!(y, 0.);
    window.close();
}

#[test]
fn a_window_waits_for_a_held_scroll_arrow() {
    let _lint = Lint::new();
    let hub = sample(LEVELS);
    let window = &hub.windows[&1];
    let arrow = at(window, olo_kit::words::tr("Scroll Down"));
    motion(window, arrow, false);
    button(window, arrow, true);
    on(window, |w, cx| w.message(Message::Pause(10), cx));
    // Scrolling can queue a request for the next slice of the table.
    // The window checks the pointer once that request finishes.
    lint::until_drawn(window, "the vote while holding the scroll arrow", |w, _| w.revision.as_ref().is_some_and(|r| r.waiting.is_some() || r.paused_at.is_some()));
    let waiting = on(window, |w, _| {
        let revision = w.revision.as_ref().unwrap();
        assert!(revision.paused_at.is_none());
        revision.waiting
    });
    assert_eq!(waiting, Some("Release the pointer to update."));
    on(window, |w, cx| w.window_activated(false, cx));
    lint::until_drawn(window, "the vote after deactivation", |w, _| w.revision.as_ref().is_some_and(|r| r.paused_at.is_some()));
    on(window, |w, cx| w.message(Message::Decision(10, Ok(())), cx));
    window.close();
}

#[test]
fn a_slider_replaced_on_press_cannot_hold_a_vote_after_release() {
    let _lint = Lint::new();
    let hub = sample(
        r#"app Mixer {
        state gain = 0.0
        view {
            Column(grow:1,gap:8,pad:12) {
                if gain == 0.0 {
                    Slider(gain,id:"gain",name:"Gain",from:0,to:1,change:v=>gain=v)
                } else {
                    Icon("calendar",id:"gain")
                }
            }
        }
    }"#,
    );
    let window = &hub.windows[&1];
    let mut start = at(window, "Gain");
    start.x += px(120.);
    motion(window, start, false);
    button(window, start, true);
    wait(window);
    assert!(!lint::nodes(window).iter().any(|n| n.role == "Slider"));
    button(window, start, false);
    let ready = on(window, |w, cx| {
        w.message(Message::Pause(11), cx);
        w.revision.as_ref().unwrap().paused_at.is_some()
    });
    assert!(ready, "The removed slider still held the vote.");
    on(window, |w, cx| w.message(Message::Decision(11, Ok(())), cx));
    window.close();
}
