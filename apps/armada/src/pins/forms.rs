//! What a person has put in the pins' controls, each kept for the pin it was put in: of one
//! host and one project, and from when the pin was made till it is removed. Two projects'
//! pins may have one name, and a pin made again by its name asks something else.

use olo_armada_proto::PinInfo;
use olo_armada_proto::pin_view::controls::Controls;

use super::PinsPane;

/// The pin something here is kept for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PinOf {
    /// Its host and project, by the app's keys for them.
    pub(super) host: String,
    pub(super) tree: String,
    pub(super) name: String,
    /// When it was made ([`PinInfo::created_at`]): set again, it is the same pin; removed and
    /// set again, another.
    pub(super) made: i64,
}

/// A control of a pin's: a field, a check box or a select, by its id.
pub(super) type ControlOf = (PinOf, String);

/// The pin may be folded when Send is pressed. Keep the grids that
/// skipped blank cells while it was open at this width and revision.
#[derive(Default)]
pub(super) struct Drawn {
    pub(super) controls: Controls,
    pub(super) narrow: std::collections::HashSet<Vec<usize>>,
    width: f32,
    revision: (i64, i64, u64),
}

impl Drawn {
    pub(super) fn begin(last: Option<Self>, revision: (i64, i64, u64), width: f32) -> Self {
        let narrow = last.filter(|old| old.width == width && old.revision == revision).map(|old| old.narrow).unwrap_or_default();
        Self { width, revision, narrow, controls: Controls::default() }
    }
}

impl PinsPane {
    pub(super) fn controls_revision(&self, pin: &PinInfo) -> (i64, i64, u64) {
        (pin.updated_at, pin.data_updated_at, self.changes.get(&pin.name).copied().unwrap_or_default())
    }

    /// `pin`, one of the project shown, as what is kept for it is kept.
    pub(super) fn of(&self, pin: &PinInfo) -> PinOf {
        PinOf { host: self.host.clone(), tree: self.tree.clone().unwrap_or_default(), name: pin.name.clone(), made: pin.created_at }
    }

    /// Whether `of` is of the host and the project shown.
    pub(super) fn is_here(&self, of: &PinOf) -> bool {
        of.host == self.host && of.tree == self.tree.as_deref().unwrap_or_default()
    }

    /// Whether `of` is `pin`, one of the project shown.
    pub(super) fn is_of(&self, of: &PinOf, pin: &PinInfo) -> bool {
        of.name == pin.name && of.made == pin.created_at && self.is_here(of)
    }

    pub(super) fn field_action(&self, pin: &PinInfo, id: &str) -> Option<String> {
        let drawn = self.drawn.get(&self.of(pin)).filter(|last| last.revision == self.controls_revision(pin));
        olo_armada_proto::pin_view::field_actions_drawn(
            pin,
            &|section, cell| self.has_folded(pin, section, cell),
            &|row| self.row_block_press(pin, row.iter().copied()).map(|(_, stands, words)| stands && words.is_some()),
            &|path| drawn.is_some_and(|last| last.narrow.contains(path)),
        )
        .remove(id)
        .flatten()
    }

    /// The controls a press of `pin` sends: those it was last drawn with, and those in the
    /// sections folded then, where it has them still. (Taken from the drawing: a count of its
    /// blocks made again can come to more than were drawn, and it left out a field on screen.)
    pub(super) fn controls(&self, pin: &PinInfo) -> Controls {
        let Some(last) = self.drawn.get(&self.of(pin)) else { return Controls::default() };
        let mut controls = last.controls.clone();
        let same = last.revision == self.controls_revision(pin);
        controls.keep_those_of(
            pin,
            &|section, cell| self.has_folded(pin, section, cell),
            &|row| self.row_block_press(pin, row.iter().copied()).map(|(_, stands, words)| stands && words.is_some()),
            &|path| same && last.narrow.contains(path),
        );
        controls
    }

    /// The project's pins are `pins`: what was put in one that is gone goes with it. What was
    /// put in another project's stays: these say nothing of them.
    pub(super) fn forms_kept(&mut self, pins: &[PinInfo]) {
        let (host, tree) = (self.host.clone(), self.tree.clone().unwrap_or_default());
        self.forms_let_go(|of| of.host == host && of.tree == tree && !pins.iter().any(|pin| pin.name == of.name && pin.created_at == of.made));
    }

    /// Host `host`'s projects are those `there` says: what was put in the pins of one that is
    /// gone goes with it, and what was pressed there.
    pub(crate) fn forms_of_projects(&mut self, host: &str, there: impl Fn(&str) -> bool) {
        let gone = |of: &PinOf| of.host == host && !there(&of.tree);
        self.forms_let_go(gone);
        self.locals.retain(|_, own| !gone(&own.of));
    }

    fn forms_let_go(&mut self, gone: impl Fn(&PinOf) -> bool) {
        self.fields.retain(|(of, _), _| !gone(of));
        self.checks.retain(|(of, _), _| !gone(of));
        self.choices.retain(|(of, _), _| !gone(of));
        self.seen.retain(|(of, _), _| !gone(of));
        self.tables.retain(|(of, _), _| !gone(of));
        self.drawn.retain(|of, _| !gone(of));
        self.enter_hint.take_if(|(of, _)| gone(of));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use olo_armada_proto::{PinInfo, Request, ResponseData, ServerPush};
    use olo_kit::{View as _, WindowHandle, WindowOptions};
    use olo_kit_base::commands::UiNode;
    use serde_json::Value;

    use super::super::tests::{Gate, WAIT, ask, board_host, click_node, conn_to, host_dir, named, on_pins, pin, pins_host, pins_host_saying, until_nodes};
    use crate::{ArmadaApp, MainTab, Msg};

    /// Pin "plan" of project `tree`, titled `title`: `blocks` over its Send, set at `stamp`.
    fn plan(tree: &str, title: &str, blocks: &[Value], stamp: i64) -> PinInfo {
        let mut blocks = blocks.to_vec();
        blocks.push(serde_json::json!({ "type": "button", "label": "Send", "action": "send" }));
        PinInfo { tree_id: tree.into(), ..pin("plan", title, false, serde_json::json!({ "type": "column", "children": blocks }), Value::Null, stamp) }
    }

    fn field(id: &str) -> Value {
        serde_json::json!({ "type": "field", "id": id, "label": id })
    }

    fn urgent() -> Value {
        serde_json::json!({ "type": "checkbox", "id": "urgent", "label": "Urgent" })
    }

    fn place(starts: &str) -> Value {
        serde_json::json!({ "type": "select", "id": "place", "label": "Where", "options": ["Staging", "Production"], "value": starts })
    }

    fn open(app: impl FnOnce(&mut olo_kit::Cx<ArmadaApp>) -> ArmadaApp + Send + 'static) -> WindowHandle<ArmadaApp> {
        olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), app)
    }

    /// Project `pinned`'s chosen, whose one pin it is.
    fn show(window: &WindowHandle<ArmadaApp>, pinned: PinInfo) {
        let title = pinned.title.clone();
        ask(window, move |app, cx| {
            app.set_active_tree(Some(pinned.tree_id.clone()), cx);
            app.pins_came(vec![pinned], cx);
            cx.invalidate();
        });
        until_nodes(window, &title, |nodes| !named(nodes, "Group", &title).is_empty() || nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.starts_with(&title))));
    }

    /// The words in field `id`, once it is drawn.
    fn words(window: &WindowHandle<ArmadaApp>, id: &str) -> String {
        let nodes = until_nodes(window, id, |nodes| !named(nodes, "TextInput", id).is_empty());
        named(&nodes, "TextInput", id)[0].value.clone().unwrap_or_default()
    }

    /// `text` typed in field `id`, as a person does.
    fn write(window: &WindowHandle<ArmadaApp>, id: &str, text: &'static str) {
        let nodes = until_nodes(window, id, |nodes| !named(nodes, "TextInput", id).is_empty());
        click_node(window, named(&nodes, "TextInput", id)[0]);
        until_nodes(window, "the field with the keyboard", |nodes| named(nodes, "TextInput", id).first().is_some_and(|n| n.focused));
        ask(window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(text.into())));
        until_nodes(window, text, |nodes| named(nodes, "TextInput", id).first().is_some_and(|n| n.value.as_deref() == Some(text)));
    }

    fn is_urgent(window: &WindowHandle<ArmadaApp>) -> bool {
        let nodes = until_nodes(window, "Urgent", |nodes| !named(nodes, "CheckBox", "Urgent").is_empty());
        named(&nodes, "CheckBox", "Urgent")[0].checked == Some(true)
    }

    fn tick_urgent(window: &WindowHandle<ArmadaApp>) {
        let nodes = until_nodes(window, "Urgent", |nodes| !named(nodes, "CheckBox", "Urgent").is_empty());
        click_node(window, named(&nodes, "CheckBox", "Urgent")[0]);
        until_nodes(window, "Urgent on", |nodes| named(nodes, "CheckBox", "Urgent").first().is_some_and(|n| n.checked == Some(true)));
    }

    fn click_send(window: &WindowHandle<ArmadaApp>) {
        let on = |nodes: &[UiNode]| named(nodes, "Button", "Send").first().is_some_and(|n| n.enabled);
        let nodes = until_nodes(window, "Send on", on);
        click_node(window, named(&nodes, "Button", "Send")[0]);
    }

    /// Send clicked: the project the host is told it is of, and the values it gets.
    fn send(window: &WindowHandle<ArmadaApp>, asked: &mpsc::Receiver<Request>) -> (String, Value) {
        click_send(window);
        sent(asked)
    }

    /// The next press the host is told of: its project, and the values it gets.
    fn sent(asked: &mpsc::Receiver<Request>) -> (String, Value) {
        loop {
            if let Request::PinAction { tree_id, values, .. } = asked.recv_timeout(WAIT).expect("the host is told of the press") {
                break (tree_id, values);
            }
        }
    }

    /// The pin set again as `pinned`, and Send, clicked just before, heard before the window
    /// draws it.
    fn send_as_it_comes(window: &WindowHandle<ArmadaApp>, pinned: PinInfo) {
        ask(window, move |app, cx| {
            app.pins_came(vec![pinned], cx);
            let pin = app.pins_pane.of(&app.pins[0]);
            app.message(Msg::Pins(super::super::PinsMsg::Press { pin, action: "send".into(), row: None, button: "send".into() }), cx);
            cx.invalidate();
        });
    }

    /// Whether `n` is a pin's select of places. (The window has pop-up fields of its own.)
    fn is_place(n: &UiNode) -> bool {
        n.role == "ComboBox" && matches!(n.value.as_deref(), Some("Staging" | "Production" | "Canary"))
    }

    /// Waits till a select of places shows `option`.
    fn shows_place(window: &WindowHandle<ArmadaApp>, option: &str) -> UiNode {
        let shows = |n: &UiNode| is_place(n) && n.value.as_deref() == Some(option);
        until_nodes(window, option, |nodes| nodes.iter().any(shows)).into_iter().find(shows).unwrap()
    }

    /// The option at `nth` of its menu, `option`, chosen in the select that shows `was`.
    fn choose_place(window: &WindowHandle<ArmadaApp>, was: &str, nth: &'static str, option: &str) {
        click_node(window, &shows_place(window, was));
        until_nodes(window, "the select's menu", |_| ask(window, |_, cx| olo_kit::menu::shown(cx).is_some()));
        assert!(crate::projects::test_host::choose(window, nth), "{option} can't be chosen");
        shows_place(window, option);
    }

    /// Every press answered.
    fn answered(window: &WindowHandle<ArmadaApp>) {
        until_nodes(window, "the press answered", |_| ask(window, |app, _| !app.pins_pane.locals.values().any(|own| own.asking)));
    }

    /// What a person puts in a pin's controls is that pin's of that project: another
    /// project's pin of the same name, with controls of the same ids, starts as its own view
    /// says and sends its own words, and nothing of the first's, whose draft is there as they
    /// come back. Faults caught: words written for one project's agent shown in another's pin
    /// and sent to its agent, with those of fields the second pin never had.
    #[test]
    fn what_is_put_in_a_pin_is_not_in_another_projects_of_its_name() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-projects");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let first = |stamp| plan("t", "Plan A", &[field("note"), field("only"), urgent(), place("Production")], stamp);
        let start = first(1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "note", "draft for A");
        write(&window, "only", "of A alone");
        tick_urgent(&window);

        let second = plan("u", "Plan B", &[field("note"), urgent(), place("Staging")], 1);
        show(&window, second.clone());
        assert_eq!((words(&window, "note"), is_urgent(&window)), (String::new(), false), "A's draft is in B's pin");
        assert_eq!(send(&window, &asked), ("u".to_owned(), serde_json::json!({ "note": "", "urgent": false, "place": "Staging" })));
        answered(&window);
        write(&window, "note", "draft for B");

        show(&window, first(2));
        assert_eq!((words(&window, "note"), words(&window, "only"), is_urgent(&window)), ("draft for A".to_owned(), "of A alone".to_owned(), true), "A's draft is gone");
        assert_eq!(send(&window, &asked), ("t".to_owned(), serde_json::json!({ "note": "draft for A", "only": "of A alone", "urgent": true, "place": "Production" })));
        answered(&window);
        show(&window, second);
        assert_eq!(words(&window, "note"), "draft for B", "A's press took B's draft");
        window.close();
    }

    /// The same of two hosts whose projects have one id: each host's draft is its own, and
    /// there as the person comes back to it. A host given another address is another machine:
    /// its pins start clean. Fault caught: words written for one machine's agent sent to
    /// another's.
    #[test]
    fn what_is_put_in_a_pin_is_not_in_another_hosts_of_its_project_and_name() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-hosts");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let host = |id: &str, address: &str| serde_json::from_value::<crate::config::HostEntry>(serde_json::json!({ "id": id, "label": id, "address": address })).unwrap();
        let of = |title: &str, stamp| plan("t", title, &[field("note"), urgent()], stamp);
        let (alpha, start, first) = (host("alpha", "local"), of("Plan Alpha", 1), conn.clone());
        let window = open(move |cx| {
            let mut app = board_host(cx, Vec::new(), Vec::new(), first);
            app.connected_host_id = Some(alpha.id.clone());
            app.connected_host = Some(alpha);
            app.pins_came(vec![start], cx);
            app
        });
        let connect = |to: crate::config::HostEntry, pinned: PinInfo| {
            let conn = conn.clone();
            let shown = pinned.clone();
            ask(&window, move |app, cx| {
                app.leave_host(cx);
                app.connected_host_id = Some(to.id.clone());
                app.connected_host = Some(to);
                app.conn = Some(conn);
                app.pins_pane.link += 1;
                app.comments_reconnected();
                app.status = Some(olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_COMMENTS, ..crate::projects::test_host::status(true) });
                app.tab = MainTab::Pins;
            });
            show(&window, shown);
        };
        write(&window, "note", "for Alpha");
        tick_urgent(&window);
        connect(host("beta", "local"), of("Plan Beta", 1));
        assert_eq!((words(&window, "note"), is_urgent(&window)), (String::new(), false), "Alpha's draft is on Beta");
        assert_eq!(send(&window, &asked).1, serde_json::json!({ "note": "", "urgent": false }));
        answered(&window);
        connect(host("alpha", "local"), of("Plan Alpha", 2));
        assert_eq!((words(&window, "note"), is_urgent(&window)), ("for Alpha".to_owned(), true), "Alpha's draft is gone");
        connect(host("alpha", "elsewhere.example"), of("Plan Elsewhere", 1));
        assert_eq!((words(&window, "note"), is_urgent(&window)), (String::new(), false), "the draft followed the host's entry to another machine");
        window.close();
    }

    #[test]
    fn a_successful_press_keeps_words_typed_while_its_reply_was_pending() {
        static ANSWER: Gate = Gate::new();
        fn holds(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            if matches!(request, Request::PinAction { .. }) {
                ANSWER.wait();
            }
            None
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-edit");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, holds);
        let conn = conn_to(&sock);
        let start = plan("t", "Plan", &[field("subject"), field("note")], 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "subject", "First request");
        click_send(&window);
        until_nodes(&window, "the first request on its way", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Sending…")));
        write(&window, "note", "For the next request");
        ANSWER.open();
        assert_eq!(sent(&asked).1, serde_json::json!({"subject":"First request", "note":""}));
        answered(&window);
        assert_eq!(words(&window, "subject"), "");
        assert_eq!(words(&window, "note"), "For the next request");
        window.close();
    }

    /// A press answered after the person went to another project is of the pin it was made
    /// in: that pin's fields are emptied and no other's, and the pin shown is not held by it.
    /// Faults caught: words being written to one agent emptied by the answer to a press for
    /// another, and its buttons off while that press was on its way.
    #[test]
    fn a_press_answered_in_another_project_empties_its_own_pins_fields() {
        static ANSWER: Gate = Gate::new();
        fn holds(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            if matches!(request, Request::PinAction { .. }) {
                ANSWER.wait();
            }
            None
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-answer");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host_saying(&sock, Vec::new(), 0, holds);
        let conn = conn_to(&sock);
        let of = |tree: &str, title: &str, stamp| plan(tree, title, &[field("note")], stamp);
        let start = of("t", "Plan A", 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "note", "for A");
        click_send(&window);
        until_nodes(&window, "A's press on its way", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Sending…")));
        show(&window, of("u", "Plan B", 1));
        let nodes = until_nodes(&window, "B's Send", |nodes| !named(nodes, "Button", "Send").is_empty());
        assert!(named(&nodes, "Button", "Send")[0].enabled, "A's press holds B's button");
        write(&window, "note", "for B");
        ANSWER.open();
        answered(&window);
        assert_eq!(words(&window, "note"), "for B", "the answer to A's press took B's words");
        show(&window, of("t", "Plan A", 1));
        assert_eq!(words(&window, "note"), "", "A's words were sent, and are in its field still");
        window.close();
    }

    /// A press sends the controls its pin has now. Fault caught: words put in a field that
    /// its agent took out of the pin since, which the person no longer sees, sent with the
    /// next press.
    #[test]
    fn a_press_sends_nothing_of_a_control_its_pin_no_longer_has() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-gone");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let start = plan("t", "Plan", &[field("token"), urgent(), place("Production"), field("note")], 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "token", "not for sending");
        tick_urgent(&window);
        write(&window, "note", "ship it");
        ask(&window, |app, cx| {
            app.pins_came(vec![plan("t", "Plan", &[field("note")], 2)], cx);
            cx.invalidate();
        });
        until_nodes(&window, "the pin without them", |nodes| named(nodes, "TextInput", "token").is_empty());
        assert_eq!(send(&window, &asked).1, serde_json::json!({ "note": "ship it" }));
        window.close();
    }

    /// The same of a grid's field whose pin was set without the grid, its rows still in its
    /// data, and Send clicked before the window drew it again. While the grid is there, its
    /// field goes with Send. Fault caught: the words of a field that the pin's view has no
    /// more sent, found in the data nothing shows.
    #[test]
    fn a_press_sends_nothing_of_a_grid_its_pin_no_longer_has() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-grid");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let of = |blocks: &[Value], stamp: i64| PinInfo { data: serde_json::json!({ "rows": [["Ship it", field("note")]] }), ..plan("t", "Plan", blocks, stamp) };
        let start = of(&[serde_json::json!({ "type": "grid", "columns": ["What", "Note"], "rows": "{{rows}}" })], 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "note", "ship it");
        assert_eq!(send(&window, &asked).1, serde_json::json!({ "note": "ship it" }), "a grid's field is not sent");
        answered(&window);
        write(&window, "note", "not for sending");
        send_as_it_comes(&window, of(&[], olo_armada_proto::now_ms() + 60_000));
        assert_eq!(sent(&asked).1, serde_json::json!({}), "the grid is gone, and its field's words were sent");
        window.close();
    }

    /// A press sends the option a person chose in a select, wherever the pin set again has it
    /// among its options, and never another. One the pin no longer has is not sent. Once the
    /// window draws the pin again, the select shows what it starts as, and that is sent.
    /// Faults caught, where Send was clicked before the window drew the new options: a deploy
    /// sent to Production, which its agent had just taken out of the list. Where it was
    /// clicked after: sent with no place while the select showed one, or with the option that
    /// had come to stand in the chosen one's place.
    #[test]
    fn a_press_sends_the_option_chosen_and_none_put_in_its_place() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-options");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let later = olo_armada_proto::now_ms() + 60_000;
        // (Titled by when it was set, so that a test sees it drawn.)
        let of = |places: &[&str], at: i64| {
            let place = serde_json::json!({ "type": "select", "id": "place", "label": "Where", "options": "{{places}}", "value": "Staging" });
            PinInfo { data: serde_json::json!({ "places": places }), ..plan("t", &format!("Plan {at}"), &[place], later + at) }
        };
        let both = ["Staging", "Production"];
        let start = of(&both, 0);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        // The select, by the option it shows, in the pin set at `at`.
        let shown = |at: i64| {
            let title = format!("Plan {at}");
            let nodes = until_nodes(&window, &title, |nodes| nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.starts_with(&title))) && nodes.iter().any(is_place));
            nodes.into_iter().find(is_place).unwrap()
        };
        choose_place(&window, "Staging", "1", "Production");

        let mut at = 0;
        // What is sent by a Send clicked before the pin with `places` is drawn, what its
        // select shows once it is, and what is sent then.
        let mut sent_with = |places: &[&str]| {
            let set = |pinned: PinInfo| {
                answered(&window);
                ask(&window, move |app, cx| {
                    app.pins_came(vec![pinned], cx);
                    cx.invalidate();
                });
            };
            set(of(&both, at + 1));
            shown(at + 1);
            send_as_it_comes(&window, of(places, at + 2));
            let before = sent(&asked).1;
            answered(&window);
            at += 2;
            let shows = shown(at).value.unwrap_or_default();
            (before, shows, send(&window, &asked).1)
        };
        let place = |place: &str| serde_json::json!({ "place": place });
        assert_eq!(
            [sent_with(&["Staging"]), sent_with(&["Canary", "Staging"]), sent_with(&["Production", "Staging"])],
            [
                (serde_json::json!({}), "Staging".to_owned(), place("Staging")),
                (serde_json::json!({}), "Staging".to_owned(), place("Staging")),
                (place("Production"), "Production".to_owned(), place("Production")),
            ],
            "Staging alone, after Canary, and after Production"
        );
        window.close();
    }

    /// Of two selects with one id, the one the person chose in is sent, though the other has
    /// no such option and shows its own. Fault caught: Send giving the agent an option the
    /// person never chose, from the select drawn last.
    #[test]
    fn a_press_sends_the_choice_of_two_selects_with_one_id() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-two-selects");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let canary = serde_json::json!({ "type": "select", "id": "place", "label": "Or", "options": ["Canary"] });
        let start = plan("t", "Plan", &[place("Staging"), canary], 1);
        let window = open(move |cx| on_pins(Vec::new(), Some(conn), cx));
        // Send on the first preview. A second draw already remembers Staging.
        ask(&window, move |app, cx| {
            app.pins_came(vec![start.clone()], cx);
            let _ = app.preview_pin_box(cx, &start, 480.0);
            let pin = app.pins_pane.of(&start);
            app.message(Msg::Pins(super::super::PinsMsg::Press { pin, action: "send".into(), row: None, button: "send".into() }), cx);
            cx.invalidate();
        });
        assert_eq!(sent(&asked).1, serde_json::json!({ "place": "Staging" }));
        answered(&window);
        choose_place(&window, "Staging", "1", "Production");
        assert_eq!(send(&window, &asked).1, serde_json::json!({ "place": "Production" }));
        window.close();
    }

    /// A field set to keep its words as the person clicks Send keeps them. Fault caught: the
    /// words a person is to go on from taken by the answer to the press, by what the field
    /// was set to before.
    #[test]
    fn a_field_set_to_keep_its_words_as_they_are_sent_keeps_them() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-keep");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let start = plan("t", "Plan", &[field("note")], 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "note", "ship it");
        let kept = serde_json::json!({ "type": "field", "id": "note", "label": "note", "keep": true });
        send_as_it_comes(&window, plan("t", "Plan", &[kept], 2));
        assert_eq!(sent(&asked).1, serde_json::json!({ "note": "ship it" }));
        answered(&window);
        assert_eq!(words(&window, "note"), "ship it", "the field keeps its words, and was emptied");
        window.close();
    }

    /// A draft lasts as long as its pin: through the pin set again, and through a listing
    /// whose pins the host couldn't read; not in a pin made again by the name of one removed,
    /// whether the app was told of the removal or only of the new pin. Fault caught: words
    /// written for a pin its agent removed waiting in the next one of its name.
    #[test]
    fn a_draft_goes_with_its_pin_and_not_to_the_next_of_its_name() {
        let _lint = olo_kit::lint::Lint::new();
        let pinned = |made: i64, stamp: i64| PinInfo { created_at: made, ..plan("t", &format!("Plan {made}"), &[field("note"), urgent()], stamp) };
        let start = pinned(1, 1);
        let window = open(move |cx| on_pins(vec![start], None, cx));
        let come = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            });
        };
        write(&window, "note", "for the first");
        tick_urgent(&window);
        come(vec![pinned(1, 2)]);
        assert_eq!((words(&window, "note"), is_urgent(&window)), ("for the first".to_owned(), true), "the pin set again lost what was put in it");
        ask(&window, |app, cx| app.pins_replaced(Vec::new(), cx));
        come(vec![pinned(1, 2)]);
        assert_eq!((words(&window, "note"), is_urgent(&window)), ("for the first".to_owned(), true), "a listing that failed took what was put in the pin");
        come(Vec::new());
        come(vec![pinned(1, 3)]);
        assert_eq!((words(&window, "note"), is_urgent(&window)), (String::new(), false), "the removed pin's draft is in the next one");
        write(&window, "note", "for the second");
        tick_urgent(&window);
        come(vec![pinned(4, 4)]);
        assert_eq!((words(&window, "note"), is_urgent(&window)), (String::new(), false), "the draft of the pin it replaced is in the new one");
        window.close();
    }

    /// The host's word that project `tree`'s pins are `pins`, as its connection brings it.
    fn told(window: &WindowHandle<ArmadaApp>, tree: &str, pins: Vec<PinInfo>) {
        let push = ServerPush::PinsUpdated { tree_id: tree.into(), pins, bands: Vec::new() };
        ask(window, move |app, cx| app.message(Msg::Push(Box::new(push)), cx));
    }

    /// Project `tree` chosen, before its host has listed it again.
    fn back_in(window: &WindowHandle<ArmadaApp>, tree: &'static str) {
        ask(window, move |app, cx| {
            app.set_active_tree(Some(tree.into()), cx);
            cx.invalidate();
        });
    }

    /// A pin removed and made again by its name while another project is shown is the new one
    /// as the person comes back, before the project is listed again: its field is empty, and
    /// Send sends that. Fault caught: the pins as they were left shown till the listing came,
    /// so that Send gave the new pin's agent what was written for the first's.
    #[test]
    fn a_pin_made_again_while_another_project_was_shown_starts_clean() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-told");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let start = plan("t", "Plan", &[field("note")], 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "note", "for the first");
        show(&window, plan("u", "Plan B", &[field("other")], 1));
        told(&window, "t", vec![PinInfo { created_at: 5, owner: "b-2".into(), ..plan("t", "Plan", &[field("note")], 5) }]);
        back_in(&window, "t");
        assert_eq!(words(&window, "note"), "", "the first's draft is in the pin made since");
        assert_eq!(send(&window, &asked), ("t".to_owned(), serde_json::json!({ "note": "" })));
        window.close();
    }

    /// Pins kept from a connection since lost are shown with their buttons off, and a press
    /// of one goes nowhere, till the host says which it has: then they work, with what was
    /// put in them. Fault caught: words sent to whatever pin has the name now, the removal of
    /// the one they were written for told to nobody.
    #[test]
    fn pins_from_a_lost_connection_are_not_pressed_till_their_host_says_them() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-unsure");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let (conn, next) = (conn_to(&sock), conn_to(&sock));
        let pinned = plan("t", "Plan", &[field("note")], 1);
        let start = pinned.clone();
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        write(&window, "note", "ship it");
        show(&window, plan("u", "Plan B", &[field("other")], 1));
        ask(&window, move |app, _| app.conn = Some(next));
        back_in(&window, "t");
        assert_eq!(words(&window, "note"), "ship it", "the draft is there meanwhile");
        let nodes = until_nodes(&window, "Send", |nodes| !named(nodes, "Button", "Send").is_empty());
        assert!(!named(&nodes, "Button", "Send")[0].enabled, "Send is on before the host has said its pins");
        ask(&window, |app, cx| {
            let pin = app.pins_pane.of(&app.pins[0]);
            app.message(Msg::Pins(super::super::PinsMsg::Press { pin, action: "send".into(), row: None, button: "send".into() }), cx);
            assert!(app.pins_pane.locals.is_empty(), "pressed before the host has said its pins");
        });
        told(&window, "t", vec![pinned]);
        assert_eq!(send(&window, &asked), ("t".to_owned(), serde_json::json!({ "note": "ship it" })));
        window.close();
    }

    /// The window on project t of host a (b is its other host), "ship it" written in the note
    /// of its one pin, "plan". `lists`: what the hosts answer as t's pins are asked for.
    fn on_a_host(dir: &std::path::Path, lists: impl Fn() -> crate::projects::test_host::Answer + Clone + Send + Sync + 'static) -> WindowHandle<ArmadaApp> {
        use crate::projects::test_host::{project, serve, status};
        let host = |id: &str| -> crate::config::HostEntry {
            let (sock, lists) = (dir.join(format!("{id}.sock")), lists.clone());
            let status = olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_LEVEL, ..status(true) };
            let trees = vec![project("t", "Site", 0), project("u", "Shop", 0)];
            _ = serve(&sock, move |request| {
                Ok(match request {
                    Request::Hello { .. } => ResponseData::Hello { status: status.clone(), profile: Default::default(), trees: trees.clone(), presence: Vec::new(), queued_notifications: Vec::new() },
                    Request::DaemonStatus => ResponseData::DaemonStatus(status.clone()),
                    Request::TreeList => ResponseData::Trees(trees.clone()),
                    Request::AgentList { .. } => ResponseData::Agents(Vec::new()),
                    Request::PinList { tree_id } if tree_id == "t" => return lists(),
                    Request::PinList { .. } => ResponseData::Pins(Vec::new()),
                    _ => ResponseData::Ok,
                })
            });
            serde_json::from_value(serde_json::json!({ "id": id, "label": id, "address": "local", "socket_path": sock })).unwrap()
        };
        let hosts = vec![host("a"), host("b")];
        let config = crate::config::ClientConfig { active_host_id: Some("a".into()), hosts, ..Default::default() };
        let window = open(move |cx| ArmadaApp::with_config(None, config, cx));
        comes_to(&window, "a", "t");
        ask(&window, |app, cx| app.message(Msg::SelectTab(MainTab::Pins.index()), cx));
        write(&window, "note", "ship it");
        window
    }

    /// Project t's one pin, as [`on_a_host`]'s hosts have it.
    fn one_plan() -> ResponseData {
        ResponseData::Pins(vec![plan("t", "Plan", &[field("note")], 1)])
    }

    /// [`on_a_host`], whose hosts can't list t's pins while `fails`, and haven't.
    fn on_a_host_that_fails(dir: &std::path::Path, fails: &Arc<AtomicBool>) -> WindowHandle<ArmadaApp> {
        let failing = fails.clone();
        let window = on_a_host(dir, move || if failing.load(Ordering::SeqCst) { Err(("daemon_error".into(), "the pins can’t be read".into())) } else { Ok(one_plan()) });
        fails.store(true, Ordering::SeqCst);
        ask(&window, |app, cx| app.refresh_project(cx));
        until_nodes(&window, "the listing that failed", |nodes| named(nodes, "TextInput", "note").is_empty());
        window
    }

    /// Waits till the window shows project `tree` of `host`.
    fn comes_to(window: &WindowHandle<ArmadaApp>, host: &'static str, tree: &'static str) {
        until_nodes(window, host, |_| ask(window, move |app, _| !app.connecting && app.connected_host_id.as_deref() == Some(host) && app.active_tree.as_deref() == Some(tree)));
    }

    /// Waits till Back goes to the pins left for the project shown. The window counts a project
    /// as gone to once it has drawn it; till then, Back goes to the place before those pins.
    fn back_leads_to_the_pins(window: &WindowHandle<ArmadaApp>) {
        until_nodes(window, "Back to the pins", |nodes| !named(nodes, "Button", "Back · a · Agent Pins").is_empty());
    }

    /// What was written in a pin is there still where its host couldn't list its pins, the
    /// person went to another project and Back, and the pins are listed again. Fault caught:
    /// the project left kept as one with no pins, whose return took every draft in it.
    #[test]
    fn a_draft_outlasts_a_failed_listing_and_going_back_to_its_project() {
        let _lint = olo_kit::lint::Lint::new();
        let (dir, fails) = (host_dir("pin-form-failed-project"), Arc::new(AtomicBool::new(false)));
        let window = on_a_host_that_fails(&dir, &fails);
        ask(&window, |app, cx| app.message(Msg::SelectTree(1), cx));
        comes_to(&window, "a", "u");
        back_leads_to_the_pins(&window);
        fails.store(false, Ordering::SeqCst);
        ask(&window, |app, cx| app.message(Msg::Go(-1), cx));
        comes_to(&window, "a", "t");
        assert_eq!(words(&window, "note"), "ship it", "a listing that failed took the draft");
        window.close();
    }

    /// The same of going to another host and coming back to this one.
    #[test]
    fn a_draft_outlasts_a_failed_listing_and_coming_back_to_its_host() {
        let _lint = olo_kit::lint::Lint::new();
        let (dir, fails) = (host_dir("pin-form-failed-host"), Arc::new(AtomicBool::new(false)));
        let window = on_a_host_that_fails(&dir, &fails);
        ask(&window, |app, cx| app.message(Msg::SelectHost(1), cx));
        comes_to(&window, "b", "t");
        fails.store(false, Ordering::SeqCst);
        ask(&window, |app, cx| app.message(Msg::SelectHost(0), cx));
        comes_to(&window, "a", "t");
        ask(&window, |app, cx| {
            app.refresh_project(cx);
            app.message(Msg::SelectTab(MainTab::Pins.index()), cx);
        });
        assert_eq!(words(&window, "note"), "ship it", "a listing that failed took the draft");
        window.close();
    }

    /// A pin made again while its project is read for the person's going Back to it is the new
    /// one as they arrive, whatever the listing read before that says. Fault caught: the
    /// removed pin back, with what was written for it, over the pin its Send would reach.
    #[test]
    fn a_pin_made_again_while_its_project_is_read_is_the_new_one_on_arriving() {
        static HELD: AtomicBool = AtomicBool::new(false);
        static ANSWER: Gate = Gate::new();
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-visit");
        let window = on_a_host(&dir, || {
            if HELD.load(Ordering::SeqCst) {
                ANSWER.wait();
            }
            Ok(one_plan())
        });
        ask(&window, |app, cx| app.message(Msg::SelectTree(1), cx));
        comes_to(&window, "a", "u");
        back_leads_to_the_pins(&window);
        // (Connected again, the window holds no listing of t: it is read as it is gone to.)
        HELD.store(true, Ordering::SeqCst);
        let was = ask(&window, |app, cx| {
            let was = app.connections.generation("a").unwrap();
            app.message(Msg::HostLost("a".into(), was, String::new()), cx);
            was
        });
        until_nodes(&window, "a connected again", |_| ask(&window, move |app, _| app.connections.route("a").is_some() && app.connections.generation("a") != Some(was)));
        comes_to(&window, "a", "u");
        ask(&window, |app, cx| {
            app.message(Msg::Go(-1), cx);
            let made = PinInfo { created_at: 5, owner: "b-2".into(), ..plan("t", "Plan", &[field("note")], 5) };
            let push = ServerPush::PinsUpdated { tree_id: "t".into(), pins: vec![made], bands: Vec::new() };
            let generation = app.connections.generation("a").unwrap();
            app.message(Msg::HostPush("a".into(), generation, Box::new(push)), cx);
        });
        ANSWER.open();
        comes_to(&window, "a", "t");
        assert_eq!((words(&window, "note"), ask(&window, |app, _| app.pins[0].created_at)), (String::new(), 5), "the pin that was removed is back");
        window.close();
    }

    /// A pin made again after its project was asked for, and before the answer, is the new
    /// one still, with what the person wrote in it, where they went to another project and
    /// back before that answer came. Fault caught: the late answer, older than the pin, put
    /// the removed pin back and dropped the new one's draft, which no later listing returned.
    #[test]
    fn a_listing_asked_before_leaving_a_project_takes_no_draft_on_coming_back() {
        static HELD: AtomicBool = AtomicBool::new(false);
        static MADE: AtomicBool = AtomicBool::new(false);
        static ANSWER: Gate = Gate::new();
        let made = |title: &str| PinInfo { created_at: 5, owner: "b-2".into(), ..plan("t", title, &[field("note")], 5) };
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-late");
        let window = on_a_host(&dir, move || {
            if HELD.swap(false, Ordering::SeqCst) {
                ANSWER.wait();
                return Ok(one_plan());
            }
            Ok(if MADE.load(Ordering::SeqCst) { ResponseData::Pins(vec![made("Plan, listed since")]) } else { one_plan() })
        });
        HELD.store(true, Ordering::SeqCst);
        ask(&window, |app, cx| app.refresh_project(cx));
        until_nodes(&window, "the listing asked", |_| !HELD.load(Ordering::SeqCst));
        MADE.store(true, Ordering::SeqCst);
        told(&window, "t", vec![made("Plan, made again")]);
        until_nodes(&window, "the new pin's field", |nodes| named(nodes, "TextInput", "note").first().is_some_and(|n| n.value.as_deref().unwrap_or_default().is_empty()));
        write(&window, "note", "for the new one");
        ask(&window, |app, cx| {
            app.message(Msg::SelectTree(1), cx);
            app.message(Msg::SelectTree(0), cx);
        });
        ANSWER.open();
        until_nodes(&window, "the listing asked on coming back", |_| ask(&window, |app, _| app.pins.first().is_some_and(|pin| pin.title == "Plan, listed since")));
        assert_eq!(words(&window, "note"), "for the new one", "a late listing took the new pin's draft");
        window.close();
    }

    /// Pin "plan": Send, and `children` in its section `more`. (What is in More is counted
    /// after three blocks: the column, Send and More itself.)
    fn in_more(children: Vec<Value>, stamp: i64) -> PinInfo {
        let send = serde_json::json!({ "type": "button", "label": "Send", "action": "send" });
        let more = serde_json::json!({ "type": "section", "id": "more", "title": "More", "children": children });
        pin("plan", "Plan", false, serde_json::json!({ "type": "column", "children": [send, more] }), Value::Null, stamp)
    }

    /// `text` in the pin's field `note`, wherever in a long pin that is, once it is drawn.
    fn set_note(window: &WindowHandle<ArmadaApp>, text: &'static str) {
        until_nodes(window, "the field", |nodes| !named(nodes, "TextInput", "note").is_empty());
        ask(window, move |app, cx| {
            let note = (app.pins_pane.of(&app.pins[0]), "note".to_owned());
            app.pins_pane.fields[&note].update(cx, |field, cx| field.set_text(text, cx));
        });
    }

    /// The pin's section `more` folded, or opened.
    fn fold_more(window: &WindowHandle<ArmadaApp>, folded: bool) {
        ask(window, move |app, cx| app.pins_message(super::super::PinsMsg::FoldSection("plan".into(), "more".into(), folded), cx));
    }

    /// The pin set again as `pinned`, its section `more` open.
    fn set_open(window: &WindowHandle<ArmadaApp>, pinned: PinInfo) {
        answered(window);
        ask(window, move |app, cx| {
            app.pins_came(vec![pinned], cx);
            cx.invalidate();
        });
        fold_more(window, false);
    }

    /// Every field a pin is drawn with goes with its Send, and none that it isn't. A pin is
    /// drawn to 400 blocks, and how many a grid is depends on the window: folded where it is
    /// narrow, it leaves out its blank cells, so a field that a wide one has no room for is
    /// there. Folded with its section, the field's words go still. Fault caught: what a
    /// person typed on screen left out of the press, silently, by a count made another way.
    #[test]
    fn a_press_sends_the_fields_a_long_pin_is_drawn_with() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-long");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        // (Eight columns of 50 rows: 400 cells, 50 of them with nothing in them where `blank`.)
        let long = |blank: bool, stamp: i64| -> PinInfo {
            let columns: Vec<Value> = (1..=8).map(|c| serde_json::json!({ "title": format!("C{c}") })).collect();
            let row = |r: usize| -> Vec<Value> { (1..=8).map(|c| serde_json::json!({ "text": if blank && c == 8 { String::new() } else { format!("{r}.{c}") } })).collect() };
            let rows: Vec<Vec<Value>> = (1..=50).map(row).collect();
            in_more(vec![serde_json::json!({ "type": "grid", "columns": columns, "rows": rows }), field("note")], stamp)
        };
        let start = long(true, 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        set_note(&window, "ship it");
        assert_eq!(send(&window, &asked).1, serde_json::json!({ "note": "ship it" }), "drawn, and not sent");

        let later = olo_armada_proto::now_ms() + 60_000;
        set_open(&window, long(true, later));
        set_note(&window, "and tell me");
        fold_more(&window, true);
        until_nodes(&window, "the section folded", |nodes| named(nodes, "TextInput", "note").is_empty());
        assert_eq!(send(&window, &asked).1, serde_json::json!({ "note": "and tell me" }), "folded with its section, not sent");

        set_open(&window, long(true, later + 60_000));
        set_note(&window, "not for sending");
        set_open(&window, long(false, later + 120_000));
        until_nodes(&window, "the pin without room for its field", |nodes| named(nodes, "TextInput", "note").is_empty());
        assert_eq!(send(&window, &asked).1, serde_json::json!({}), "not drawn any more, and sent");

        // A wide grid keeps even empty cells. At the wider size those
        // cells put the field past the end, even with More folded.
        let grid = |points: f32, stamp| {
            let mut pin = long(true, stamp);
            pin.wide = true;
            for column in pin.view["children"][1]["children"][0]["columns"].as_array_mut().unwrap() {
                column["width"] = serde_json::json!(points);
            }
            pin
        };
        set_open(&window, grid(140.0, later + 180_000));
        set_note(&window, "only on a narrow grid");
        fold_more(&window, true);
        until_nodes(&window, "More folded", |nodes| named(nodes, "TextInput", "note").is_empty());
        crate::projects::test_host::drawn_sized(&window, 1800.0, 760.0, |_| true);
        let resized = send(&window, &asked).1;
        answered(&window);
        crate::projects::test_host::drawn_sized(&window, 1060.0, 760.0, |_| true);
        set_open(&window, grid(140.0, later + 240_000));
        set_note(&window, "before a change of columns");
        send_as_it_comes(&window, grid(32.0, later + 300_000));
        assert_eq!([resized, sent(&asked).1], [serde_json::json!({}), serde_json::json!({})], "an earlier layout sent a hidden field");
        window.close();
    }

    fn lines(n: usize) -> Vec<Value> {
        vec![serde_json::json!({ "type": "text", "text": "A line" }); n]
    }

    /// The values sent by Send once More is folded, and drawn so.
    fn sent_folded(window: &WindowHandle<ArmadaApp>, asked: &mpsc::Receiver<Request>) -> Value {
        fold_more(window, true);
        until_nodes(window, "More folded", |nodes| !nodes.iter().any(|n| matches!(n.name.as_deref(), Some("A line" | "note"))));
        send(window, asked).1
    }

    /// Pin "plan" with a select of `places` in its section More.
    fn places_in_more(places: &[&str], stamp: i64) -> PinInfo {
        in_more(vec![serde_json::json!({ "type": "select", "id": "place", "label": "Where", "options": places, "value": "Staging" })], stamp)
    }

    /// The window on [`places_in_more`] of Production and Staging, Production chosen.
    fn on_production(sock: &std::path::Path) -> WindowHandle<ArmadaApp> {
        let conn = conn_to(sock);
        let window = open(move |cx| on_pins(vec![places_in_more(&["Production", "Staging"], 1)], Some(conn), cx));
        choose_place(&window, "Staging", "0", "Production");
        window
    }

    /// The pin set again with `places`, and drawn so.
    fn set_places(window: &WindowHandle<ArmadaApp>, places: &[&str], stamp: i64) {
        let pinned = places_in_more(places, stamp);
        ask(window, move |app, cx| {
            app.pins_came(vec![pinned], cx);
            cx.invalidate();
        });
        olo_kit::lint::drawn(window, |_| ());
    }

    /// More folded, and drawn so.
    fn fold_places(window: &WindowHandle<ArmadaApp>) {
        fold_more(window, true);
        until_nodes(window, "More folded", |nodes| !nodes.iter().any(is_place));
    }

    /// The place Send sends, once that is answered.
    fn sends_place(window: &WindowHandle<ArmadaApp>, asked: &mpsc::Receiver<Request>) -> Option<String> {
        let values = send(window, asked).1;
        answered(window);
        values["place"].as_str().map(str::to_owned)
    }

    /// The place sent by a Send clicked before the window draws the pin set again with
    /// `places`. It is drawn so once this returns.
    fn sends_place_as_it_comes(window: &WindowHandle<ArmadaApp>, asked: &mpsc::Receiver<Request>, places: &[&str], stamp: i64) -> Option<String> {
        send_as_it_comes(window, places_in_more(places, stamp));
        let values = sent(asked).1;
        answered(window);
        olo_kit::lint::drawn(window, |_| ());
        values["place"].as_str().map(str::to_owned)
    }

    /// The option a select shows in place of the person's choice, which its pin took out, is
    /// sent once its section is folded too, as long as the pin has it. The choice is sent
    /// again once the person has seen it back. Fault caught: a deploy sent with no place, by
    /// folding the section that showed one.
    #[test]
    fn a_press_sends_the_option_last_seen_in_a_select_folded_since() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-seen");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let window = on_production(&sock);
        set_places(&window, &["Staging"], 2);
        shows_place(&window, "Staging");
        let open = sends_place(&window, &asked);
        fold_places(&window);
        let folded = sends_place(&window, &asked);
        let gone = (sends_place_as_it_comes(&window, &asked, &["Canary"], 3), sends_place(&window, &asked));
        let both = (sends_place_as_it_comes(&window, &asked, &["Production", "Staging"], 4), sends_place(&window, &asked));
        fold_more(&window, false);
        shows_place(&window, "Production");
        fold_places(&window);
        let back = sends_place(&window, &asked);
        let place = |place: &str| Some(place.to_owned());
        assert_eq!((open, folded), (place("Staging"), place("Staging")), "Staging shown, then folded away");
        assert_eq!(gone, (None, None), "Staging taken out too, before it is drawn and after");
        assert_eq!(both, (place("Staging"), place("Staging")), "Production back unseen, before it is drawn and after");
        assert_eq!(back, place("Production"), "Production seen again");
        window.close();
    }

    /// The person's choice taken out of a select that is folded away is not sent, and nor is
    /// the option the select would show if it were opened: they haven't seen it. Fault caught:
    /// a deploy sent to a place the person never saw chosen.
    #[test]
    fn a_press_sends_no_option_unseen_in_a_folded_select() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-unseen");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let window = on_production(&sock);
        fold_places(&window);
        let gone = (sends_place_as_it_comes(&window, &asked, &["Staging"], 2), sends_place(&window, &asked));
        let back = (sends_place_as_it_comes(&window, &asked, &["Staging", "Production"], 3), sends_place(&window, &asked));
        set_places(&window, &["Staging"], 4);
        fold_more(&window, false);
        shows_place(&window, "Staging");
        let opened = sends_place(&window, &asked);
        let place = |place: &str| Some(place.to_owned());
        assert_eq!(gone, (None, None), "Production taken out, before it is drawn and after");
        assert_eq!(back, (place("Production"), place("Production")), "Production back");
        assert_eq!(opened, place("Staging"), "Staging seen in its place");
        window.close();
    }

    /// A field after a folded section stays the pin's as the section around both is folded:
    /// the one within is one block, as it was drawn, however much it holds. Fault caught: a
    /// note the person wrote left out of the press, silently, as they folded the section it
    /// is in.
    #[test]
    fn a_press_sends_a_field_that_stands_after_a_section_folded_in_a_folded_one() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-nested");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let log = serde_json::json!({ "type": "section", "id": "log", "title": "Log", "collapsed": true, "children": lines(396) });
        let start = in_more(vec![log, field("note")], 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        set_note(&window, "ship it");
        assert_eq!(sent_folded(&window, &asked), serde_json::json!({ "note": "ship it" }), "drawn, folded with its section, and not sent");

        // Eleven folded sections use the same grid. Cells beyond the
        // draw limit of one section cannot use up the next one's budget.
        let mut children: Vec<Value> = (0..11)
            .map(|n| {
                serde_json::json!({
                    "type": "section", "id": format!("log{n}"), "title": "Log", "collapsed": true,
                    "children": [{ "type": "grid", "columns": ["A","B","C","D","E","F","G","H"], "rows": "{{rows}}" }]
                })
            })
            .collect();
        children.extend([
            field("note"),
            serde_json::json!({"type": "select", "id": "from", "options": "{{places}}", "value": "Staging"}),
            serde_json::json!({"type": "select", "id": "to", "options": "{{places}}", "value": "Production"}),
        ]);
        let mut pin = in_more(children, olo_armada_proto::now_ms() + 60_000);
        pin.data = serde_json::json!({"rows":vec![vec![vec!["x"; 8]; 8]; 50], "places":["Staging","Production"]});
        set_open(&window, pin);
        set_note(&window, "both choices");
        assert_eq!(sent_folded(&window, &asked), serde_json::json!({"note":"both choices", "from":"Staging", "to":"Production"}));
        window.close();
    }

    /// A field in a folded section that would not be drawn, were the section opened, is not
    /// sent. Each button is a block, as it is drawn; a row of them pressed, whose words stand
    /// in their place, is one block. Faults caught: words written while the pin was shorter
    /// sent, though opening the section shows their field no more; and those of a field
    /// drawn after a pressed row not sent.
    #[test]
    fn a_press_counts_the_buttons_in_a_folded_section_as_they_are_drawn() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-form-buttons");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let button = |action: &str| serde_json::json!({ "type": "button", "label": action, "action": action, "pressed": "Under way" });
        // (The field is block 400, the last drawn; then 401.)
        let after_a_button = |n: usize| [lines(n), vec![button("check"), field("note")]].concat();
        let start = in_more(after_a_button(395), 1);
        let window = open(move |cx| on_pins(vec![start], Some(conn), cx));
        set_note(&window, "not for sending");
        set_open(&window, in_more(after_a_button(396), 2));
        until_nodes(&window, "the pin without room for its field", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("A line")) && named(nodes, "TextInput", "note").is_empty());
        assert_eq!(sent_folded(&window, &asked), serde_json::json!({}), "not drawn, open or folded, and sent");

        // (Block 400 again: the row's button isn't drawn.)
        let (stamp, row) = (olo_armada_proto::now_ms() + 60_000, serde_json::json!({ "type": "row", "children": [button("ship")] }));
        let press = olo_armada_proto::PinPress { id: "p1".into(), action: "ship".into(), at: stamp + 1, ..Default::default() };
        set_open(&window, PinInfo { presses: vec![press], ..in_more([vec![row], lines(395), vec![field("note")]].concat(), stamp) });
        set_note(&window, "ship it");
        assert_eq!(sent_folded(&window, &asked), serde_json::json!({ "note": "ship it" }), "drawn after the pressed row, and not sent");

        // An unpressed row still has a button. Its field is block 401
        // even if Send arrives before the next draw.
        set_open(&window, in_more(vec![field("note")], stamp + 2));
        set_note(&window, "unsent");
        let plain = serde_json::json!({ "type": "row", "children": [{ "type": "button", "label": "Test", "action": "test" }] });
        send_as_it_comes(&window, in_more([vec![plain], lines(395), vec![field("note")]].concat(), stamp + 3));
        let before_draw = sent(&asked).1;

        // A nested row still belongs to the pressed outer row. Its
        // inner button stays in view and counts towards the limit.
        let row = serde_json::json!({"type":"row", "children":[button("outer"), {"type":"row", "children":[{"type":"row", "children":[button("inner")]}]}]});
        let mut pin = in_more([vec![row], lines(392), vec![field("note")]].concat(), stamp + 4);
        pin.presses = ["outer", "inner"].map(|name| olo_armada_proto::PinPress { id: name.into(), action: name.into(), at: stamp + 5, ..Default::default() }).into();
        set_open(&window, pin);
        let drawn = until_nodes(&window, "the nested row", |nodes| !named(nodes, "Button", "outer").is_empty());
        let after_fold = sent_folded(&window, &asked);
        assert_eq!((before_draw, named(&drawn, "Button", "inner").len(), after_fold), (serde_json::json!({}), 1, serde_json::json!({})));
        window.close();
    }
}
