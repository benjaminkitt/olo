//! The item's pane and its editor, as the window's size and what is typed
//! change them.
use olo_kit::{Modifiers, MouseButton, TextInputEvent, WindowHandle, agent, lint, point, px, size};
use olo_kit_base::commands::UiNode;
use onepassword::ItemField;

use super::*;
use crate::test_app::{button, click, click_everywhere, drawn, everywhere, hold, item, middle, named, node, nodes, press, start, start_own};

type Main = WindowHandle<view::MainView>;

/// Typed where the keyboard is, and drawn.
fn type_in(main: &Main, text: &'static str) {
    drawn(main, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
}

/// Gives the keyboard to the first of the editor's fields that `is`, and
/// says which it is.
fn keyboard_in(is: impl Fn(&edit::EditField) -> bool) -> usize {
    let mut a = app();
    let i = a.editor.as_ref().unwrap().fields.iter().position(is).unwrap();
    a.focus_field = Some(i);
    a.changed();
    i
}

/// (Fault: Show stayed off while a password was typed, so it couldn't be
/// read before it was saved; it came on when something else drew the pane
/// again.)
#[test]
fn a_secrets_show_is_on_from_its_first_character_and_off_once_it_is_cleared() {
    const NAME: &str = "panes_test::a_secrets_show_is_on_from_its_first_character_and_off_once_it_is_cleared";
    let Some(main) = start(NAME, [1000, 1100]) else { return };
    let mut wrong = Vec::new();
    // A new login's password and a new card's verification number, which
    // start hidden, and a password added to an item, which starts shown.
    for (what, category, added, button) in [
        ("a login's password", ItemCategory::Login, false, "Show"),
        ("a card's verification number", ItemCategory::CreditCard, false, "Show"),
        ("an added password", ItemCategory::Login, true, "Hide"),
    ] {
        app().open_editor(Editor::new_item(category, "v".into(), None));
        if added {
            app().add_edit_field(ItemFieldType::Concealed, None);
        }
        let i = keyboard_in(|f| f.kind == ItemFieldType::Concealed && f.reveal == added);
        let buttons = || nodes(&main, named("Button", button));
        let (count, empty) = (buttons().len(), buttons()[0].enabled);
        type_in(&main, "x");
        let one = buttons()[0].enabled;
        // (Its Show turned to Hide, or back, with the pane not told: it
        // reads so only if the pane is made again, which a second character
        // is no reason for.)
        let turn = || {
            let mut a = app();
            let f = &mut a.editor.as_mut().unwrap().fields[i];
            f.reveal = !f.reveal;
        };
        turn();
        type_in(&main, "y");
        let kept = buttons().len() == count;
        turn();
        press(&main, "ctrl-a");
        press(&main, "backspace");
        let cleared = buttons()[0].enabled;
        if (empty, one, cleared, kept) != (false, true, false, true) {
            wrong.push(format!("{what}: {button} is on: {empty} empty, {one} with a character, {cleared} cleared; the pane left alone by a second character: {kept}"));
        }
        app().cancel_editor();
    }
    // An SSH key pasted: what it is, under its field.
    app().open_editor(Editor::new_item(ItemCategory::SshKey, "v".into(), None));
    keyboard_in(|f| f.kind == ItemFieldType::SshKey);
    type_in(&main, crate::agent::RSA_KEY);
    if nodes(&main, named("Label", "key")).is_empty() {
        wrong.push("nothing under a pasted SSH key says what it is".into());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn resize(main: &Main, width: f32) {
    drawn(main, move |cx| cx.resize_window(size(px(width), px(560.0))));
    lint::until_drawn(main, "the window's new width", move |_, cx| cx.viewport_size().width == px(width));
}

/// Whether the item's pane is in front, where one pane shows at a time.
fn in_front(main: &Main) -> bool {
    !nodes(main, named("Button", "Back to the Items")).is_empty()
}

fn login(title: &str) -> onepassword::Item {
    item(title, ItemCategory::Login, vec![ItemField::new("username", "username", ItemFieldType::Text, "sam")])
}

/// The row of the item titled `title`.
fn row(main: &Main, title: &'static str) -> UiNode {
    node(main, "the item's row", move |n: &UiNode| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with(title)))
}

/// (Faults: the item already selected, pressed or opened with Return after
/// Back or once the window was made narrow, stayed behind the list, so
/// nothing in a vault of one item could be read; an editor opened behind
/// the list too, and New Item seemed to do nothing.)
#[test]
fn a_narrow_window_brings_the_item_already_selected_and_an_editor_in_front() {
    const NAME: &str = "panes_test::a_narrow_window_brings_the_item_already_selected_and_an_editor_in_front";
    let Some(main) = start(NAME, [420, 560]) else { return };
    hold(&[login("Sample")]);
    let row = || row(&main, "Sample");
    let back = || {
        click(&main, &node(&main, "Back", named("Button", "Back to the Items")));
        assert!(!in_front(&main), "Back left the item in front");
    };
    let mut wrong = Vec::new();
    let mut opens = |what: &str| {
        let opened = in_front(&main);
        if opened {
            back();
        } else {
            wrong.push(format!("{what}: the item stays behind the list"));
        }
    };
    click(&main, &row());
    opens("the vault's only item, selected as the window opened, pressed");
    click(&main, &row());
    opens("pressed after Back");
    press(&main, "enter");
    opens("Return after Back");
    // Beside the list, a press of its row changes nothing; the window made
    // narrow shows the list, as it opens.
    resize(&main, 1000.0);
    click(&main, &row());
    assert!(!in_front(&main) && !nodes(&main, named("Heading", "Sample")).is_empty(), "the item isn't beside the list");
    resize(&main, 420.0);
    assert!(!in_front(&main), "the narrowed window doesn't start at the list");
    click(&main, &row());
    opens("pressed once the window was narrow");

    let editing = || !nodes(&main, named("TextInput", "Title")).is_empty();
    app().open_editor(Editor::new_item(ItemCategory::Login, "v".into(), None));
    if !editing() {
        wrong.push("a new item's editor opens behind the list".into());
    }
    resize(&main, 1000.0);
    resize(&main, 420.0);
    if !editing() {
        wrong.push("the editor goes behind the list as the window narrows".into());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Back at the list with something typed, New Item asks; Keep Editing
    // goes on with it.
    back();
    app().editor.as_mut().unwrap().title = "Other".into();
    app().ask_discard(Then::New(ItemCategory::Login));
    click_everywhere(named("Button", "Keep Editing"));
    until_editing(&main);
}

/// Any menu open is put away.
fn close_menus() {
    let menu = |cx: &mut olo_kit::WindowCx| agent::tree(cx).nodes.iter().any(|n| n.role == "MenuItem").then(|| cx.close_window());
    olo_interface::ask_windows(lint::DRAWN_GUARD, menu);
}

fn until_editing(main: &Main) {
    lint::until_drawn(main, "the editor in front", |_, cx| agent::tree(cx).nodes.iter().any(named("TextInput", "Title")));
}

/// (Faults: a row pressed and dragged off, or let go once another item was
/// in its place or a menu was up, opened the item all the same; an arrow,
/// or a ⌘-click that left one row selected, took the list away; a new
/// item cancelled from the list showed the item selected before it.)
#[test]
fn a_narrow_window_goes_to_an_item_for_a_whole_click_and_back_where_its_editor_was_opened() {
    const NAME: &str = "panes_test::a_narrow_window_goes_to_an_item_for_a_whole_click_and_back_where_its_editor_was_opened";
    let Some(main) = start(NAME, [420, 560]) else { return };
    let both = [login("Sample"), login("Zebra")];
    let (left, right, plain) = (MouseButton::Left, MouseButton::Right, Modifiers::default());
    let mut wrong = Vec::new();
    let mut check = |what: &str, right: bool| {
        if !right {
            wrong.push(what.to_owned());
        }
    };
    let selected = || app().selected.clone().unwrap_or_default();
    let list = || {
        app().editor = None;
        hold(&both);
        if in_front(&main) {
            click(&main, &node(&main, "Back", named("Button", "Back to the Items")));
        }
        middle(&row(&main, "Sample"))
    };

    // (Onto no other row, which a band would select too.)
    let at = list();
    hold(&both[..1]);
    button(&main, at, left, true, plain);
    let below = point(at.x, at.y + px(300.0));
    drawn(&main, move |cx| cx.headless_move(below, Some(MouseButton::Left), Modifiers::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
    button(&main, below, left, false, plain);
    check("a row pressed, dragged off and let go opens its item", !in_front(&main));

    let at = list();
    button(&main, at, left, true, plain);
    hold(&both[1..]);
    row(&main, "Zebra");
    button(&main, at, left, false, plain);
    check("a row let go once another item is in its place opens that one", !in_front(&main));

    let at = list();
    button(&main, at, left, true, plain);
    button(&main, at, right, true, plain);
    button(&main, at, right, false, plain);
    button(&main, at, left, false, plain);
    check("a row let go with its menu up opens its item", !in_front(&main));
    close_menus();

    list();
    press(&main, "down");
    check("Down doesn't select the next item, in the list", selected() == "Zebra" && !in_front(&main));
    let command = Modifiers { platform: true, ..plain };
    let at = list();
    for (at, down) in [(middle(&row(&main, "Zebra")), true), (middle(&row(&main, "Zebra")), false), (at, true), (at, false)] {
        button(&main, at, left, down, command);
    }
    check("a ⌘-click that leaves one item selected isn't in the list", selected() == "Zebra" && !in_front(&main));

    // Cancel goes back to the list from a new item begun there, and to the
    // item from its own editor.
    let new = || {
        app().open_editor(Editor::new_item(ItemCategory::Login, "v".into(), None));
        until_editing(&main);
    };
    list();
    new();
    press(&main, "escape");
    check("a new item cancelled doesn't go back to the list", !in_front(&main));
    press(&main, "down");
    check("the keyboard isn't in the list gone back to", selected() == "Zebra");
    let at = list();
    button(&main, at, left, true, plain);
    button(&main, at, left, false, plain);
    check("a click doesn't open the item", in_front(&main));
    app().open_editor(Editor::edit(&both[0]));
    until_editing(&main);
    app().cancel_editor();
    check("an item's editor cancelled doesn't go back to the item", in_front(&main));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// (Fault: with an item's changes open behind the list, Edit in its row's
/// menu read the item again over them; so did Edit over a new item's, and a
/// login a browser saved meanwhile closed that. None of them asked. A
/// right-click on another row asked twice, with a menu up beside it.)
#[test]
fn what_is_typed_in_an_editor_is_never_dropped_unasked() {
    const NAME: &str = "panes_test::what_is_typed_in_an_editor_is_never_dropped_unasked";
    let Some(main) = start_own(NAME, [420, 560]) else { return };
    hold(&[login("Sample"), login("Zebra")]);
    let mut wrong = Vec::new();
    let mut check = |what: &str, right: bool| {
        if !right {
            wrong.push(what.to_owned());
        }
    };
    let back = || click(&main, &node(&main, "Back", named("Button", "Back to the Items")));
    let menu_of = |title: &'static str| {
        let at = middle(&row(&main, title));
        button(&main, at, MouseButton::Right, true, Modifiers::default());
        button(&main, at, MouseButton::Right, false, Modifiers::default());
    };
    let items = |on: bool| move |n: &UiNode| n.role == "MenuItem" && n.enabled == on;
    let questions = || everywhere(named("Button", "Discard")).len();
    let title = || app().editor.as_ref().map(|e| e.title.clone());
    let type_title = |title: &str| {
        app().editor.as_mut().unwrap().title = title.into();
        app().rebuild_form();
    };

    // The item's own changes: its Edit goes on with them, and nothing else
    // in its menu can take the item from under them.
    click(&main, &row(&main, "Sample"));
    app().command("edit");
    until_editing(&main);
    type_title("Changed");
    back();
    menu_of("Sample");
    let on: Vec<_> = everywhere(items(true)).into_iter().filter_map(|n| n.name).collect();
    check(&format!("on in the menu of the item being changed: {on:?}"), on == ["Edit"]);
    click_everywhere(named("MenuItem", "Edit"));
    until_editing(&main);
    check("Edit in its menu drops the item's changes", title().as_deref() == Some("Changed"));

    // Another row's menu: asked once, before any menu.
    type_title("Changed");
    back();
    menu_of("Zebra");
    check(&format!("a right-click on another row asks {} times", questions()), questions() == 1);
    check("a menu is up beside the question", everywhere(items(true)).is_empty());
    assert!(wrong.is_empty(), "{wrong:#?}");
    click_everywhere(named("Button", "Keep Editing"));
    until_editing(&main);
    assert_eq!(title().as_deref(), Some("Changed"));

    // Another row clicked: asked once, and Discard goes on to it.
    back();
    click(&main, &row(&main, "Zebra"));
    assert_eq!(questions(), 1, "a click on another row asks once");
    click_everywhere(named("Button", "Discard"));
    lint::until_drawn(&main, "the item clicked, in front", |_, cx| agent::tree(cx).nodes.iter().any(named("Heading", "Zebra")));
    assert_eq!(title(), None);

    // A new item's: Edit asks first, and a login saved from elsewhere
    // leaves it as it is, and the item selected.
    app().command("new:Login");
    until_editing(&main);
    type_title("New");
    app().apply_reply(Reply::Saved { item: Box::new(login("Browser")), created: true, state: ItemState::Active, editor: None, tag: None });
    assert_eq!(title().as_deref(), Some("New"), "a login saved from elsewhere closes a new item's editor");
    app().command("edit");
    assert_eq!((questions(), title().as_deref()), (1, Some("New")), "Edit drops a new item's changes");
    click_everywhere(named("Button", "Discard"));
    lint::until_drawn(&main, "the editor of the item selected", |_, _| app().editor.as_ref().is_some_and(|e| e.item_id() == Some("Zebra")));
}

/// (Fault: a click on the item being saved, still the row selected while the
/// person was on their way to another, Return on it, or Edit, changed nothing:
/// the Save's answer took them to the other one.)
#[test]
fn the_row_of_the_item_being_saved_takes_the_person_back_to_it() {
    const NAME: &str = "panes_test::the_row_of_the_item_being_saved_takes_the_person_back_to_it";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let both = [login("Sample"), login("Zebra")];
    for (narrow, back) in [(false, "a click"), (false, "Edit"), (true, "a click"), (true, "Return")] {
        app().close_editor();
        hold(&both);
        resize(&main, if narrow { 420.0 } else { 1000.0 });
        let (tx, _asked) = std::sync::mpsc::channel();
        let editor = {
            let mut a = app();
            a.store.hold(tx);
            a.edit_selected();
            a.editor.as_mut().unwrap().change(|e| e.notes = "typed".into());
            a.save_editor();
            a.rebuild_form();
            a.editor.as_ref().unwrap().number
        };
        until_editing(&main);
        if narrow {
            click(&main, &node(&main, "Back", named("Button", "Back to the Items")));
        }
        click(&main, &row(&main, "Zebra"));
        assert!(app().going.is_some(), "the click on another item waits for no Save");
        match back {
            "Return" => press(&main, "enter"),
            "Edit" => app().command("edit"),
            _ => click(&main, &row(&main, "Sample")),
        }
        let mut saved = both[0].clone();
        saved.notes = "typed".into();
        app().apply_reply(Reply::Saved { item: Box::new(saved), created: false, state: ItemState::Active, editor: Some(editor), tag: None });
        assert_eq!(app().selected.as_deref(), Some("Sample"), "{back} on its row (narrow: {narrow})");
    }
}

/// (Fault: a public key's line was as long as the pane without its scroll
/// bar; with the bar there its last characters were "…", at 1×, 1.5× and
/// 2×.)
#[test]
fn a_public_key_is_whole_beside_the_scroll_bar_and_without_it() {
    const NAME: &str = "panes_test::a_public_key_is_whole_beside_the_scroll_bar_and_without_it";
    let Some(main) = start(NAME, [800, 300]) else { return };
    hold(&[item("Sample", ItemCategory::SshKey, vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, crate::agent::LOCKED_KEY)])]);
    let mut wrong = Vec::new();
    for scale in [1.0, 1.5, 2.0] {
        drawn(&main, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&main, "the scale", move |_, cx| cx.scale_factor() == scale);
        for (height, bars) in [(300.0, 2), (900.0, 1)] {
            drawn(&main, move |cx| cx.resize_window(size(px(800.0), px(height))));
            // (The list always has its bar; the item's comes and goes.)
            lint::until_drawn(&main, "the item's scroll bar, or none", move |_, cx| {
                cx.viewport_size().height == px(height) && agent::tree(cx).nodes.iter().filter(|n| n.role == "ScrollBar").count() == bars
            });
            let key = node(&main, "the public key", named("Label", "public key")).value.unwrap();
            assert!(key.starts_with("ssh-ed25519 ") && key.len() == 80, "{key}");
            let whole = key.clone();
            let cut: Vec<String> = drawn(&main, move |cx| cx.cut_texts().into_iter().map(|(_, full)| full.to_string()).filter(|full| whole.contains(full.as_str())).collect());
            if !cut.is_empty() {
                wrong.push(format!("{scale}×, {height} points tall: cut short: {cut:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// (Fault: the buttons under a secret's field shared the value's width equally,
/// whatever their labels need: an SSH key's Show ended past its − and the
/// window's edge, in English too.)
#[test]
fn the_buttons_under_a_secret_fit_their_labels_and_end_with_its_field() {
    const NAME: &str = "panes_test::the_buttons_under_a_secret_fit_their_labels_and_end_with_its_field";
    let Some(main) = start(NAME, [1000, 560]) else { return };
    let mut wrong = Vec::new();
    // How many buttons are in each row, and whether they start under the value
    // or, for want of room, under the label.
    let (key, password) = ((ItemCategory::SshKey, vec!["New", "Import…", "Show"]), (ItemCategory::Password, vec!["New", "Show"]));
    let (value, label) = (true, false);
    for (language, width, (category, buttons), from, rows) in [
        ("en", 420.0, &key, value, vec![3]),
        ("en", MIN_WIDTH, &key, label, vec![3]),
        ("de", 420.0, &key, label, vec![3]),
        ("de", MIN_WIDTH, &key, label, vec![3]),
        ("ru", MIN_WIDTH, &key, label, vec![2, 1]),
        ("en", MIN_WIDTH, &password, value, vec![2]),
        ("fr", MIN_WIDTH, &password, label, vec![2]),
    ] {
        olo_kit::words::set(language);
        resize(&main, width);
        app().open_editor(Editor::new_item(*category, "v".into(), None));
        app().editor.as_mut().unwrap().fields[0].value = "typed".into();
        let show = |shown: bool| {
            let mut a = app();
            a.editor.as_mut().unwrap().fields[0].reveal = shown;
            a.rebuild_form();
        };
        let drawn_at = |show: &'static str| {
            let labels: Vec<&'static str> = buttons.iter().map(|&b| if b == "Show" { show } else { b }).collect();
            let all = nodes(&main, |n| matches!(n.role.as_str(), "Button" | "TextInput" | "PasswordInput"));
            let of = |name: &'static str| all.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr(name))).cloned().unwrap_or_else(|| panic!("no {name}"));
            let remove = of("−");
            let mut line: Vec<f32> = all.iter().filter(|n| matches!(n.role.as_str(), "TextInput" | "PasswordInput") && (n.y - remove.y).abs() < 12.0).map(|n| n.x).collect();
            line.sort_by(f32::total_cmp);
            // (A field's text starts as far in from its edge as the label's
            // does from the form's, which Add Field… starts at.)
            let form = of("Add Field…").x;
            let edges = (form, line[1] - (line[0] - form), remove.x + remove.width);
            (edges, labels.iter().map(|&b| (b, of(b))).collect::<Vec<_>>())
        };
        let ((form, value_x, end), at) = drawn_at("Show");
        let mut found: Vec<Vec<&UiNode>> = Vec::new();
        for (_, n) in &at {
            match found.last_mut() {
                Some(row) if row[0].y == n.y => row.push(n),
                _ => found.push(vec![n]),
            }
        }
        let counts: Vec<usize> = found.iter().map(Vec::len).collect();
        let start = if from == value { value_x } else { form };
        let aligned = found.iter().all(|row| row[0].x == start && row.windows(2).all(|w| w[1].x == w[0].x + w[0].width + 6.0)) && found[0].last().is_some_and(|n| n.x + n.width == end);
        let apart = found.windows(2).all(|w| w[1][0].y == w[0][0].y + w[0][0].height + 6.0);
        show(true);
        let (_, hidden) = drawn_at("Hide");
        let needs = |label: &'static str| {
            let button = olo_kit::widgets::Button::new(label).min_width(0.0);
            // (An SSH key's New opens a menu, and has its mark.)
            if label == "New" && *category == ItemCategory::SshKey { button.menu() } else { button }.natural_width()
        };
        let fit = at.iter().chain(&hidden).all(|(label, n)| n.width >= needs(label));
        let still = at.iter().zip(&hidden).all(|((_, a), (_, b))| (a.x, a.y, a.width) == (b.x, b.y, b.width));
        if (&counts, aligned, apart, fit, still) != (&rows, true, true, true, true) {
            let places: Vec<_> = at.iter().map(|(label, n)| format!("{label} {}+{} at {}", n.x, n.width, n.y)).collect();
            wrong.push(format!(
                "{language}, {category:?}, {width} wide: rows of {counts:?}, from {start} to {end}: {aligned}; 6 apart: {apart}; room for their labels: {fit}; still when shown: {still}; {places:?}"
            ));
        }
        app().cancel_editor();
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
