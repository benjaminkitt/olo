//! A secret a person has shown is theirs to read: agents reading the
//! window read bullets, no tip has it, and nothing kept of laid-out text
//! holds it.
use olo_kit::{TextInputEvent, View, WindowCx, WindowHandle, agent, lint, point, px};
use olo_kit_base::commands::UiNode;
use onepassword::{Item, ItemField};

use super::*;
use crate::test_dir::TestDir;

const NAME: &str = "secret_test::what_a_person_has_shown_of_a_secret_is_read_and_kept_nowhere";
const PASSWORD: &str = "xy7-made-up-secret";
/// Longer than its row is wide: cut short with "…".
const PHRASE: &str = "ab3-long-recovery-phrase-that-runs-well-past-the-side-of-the-item-and-of-its-field-in-the-editor-on-any-screen-this-test-opens-end9";
const CARD: &str = "4111 2222 3333 1234";
const OTP: &str = "JBSWY3DPEHPK3PXP";
/// No secret, and as long: its whole is for agents, and in a tip.
const PLAIN: &str = "an-ordinary-value-that-runs-well-past-the-side-of-the-item-and-of-its-field-in-the-editor-on-any-screen-this-test-opens-end9";
const TYPED: &str = "typed-by-hand-77";

/// `f` on the window's looper once it has drawn what changed.
fn drawn<V: View, R: Send + 'static>(window: &WindowHandle<V>, f: impl FnOnce(&mut WindowCx) -> R + Send + 'static) -> R {
    lint::drawn(window, f)
}

/// Waits until the window has a node that `is`, and gives it.
fn node<V: View>(window: &WindowHandle<V>, what: &str, is: impl Fn(&UiNode) -> bool + Clone + Send + 'static) -> UiNode {
    let shown = is.clone();
    lint::until_drawn(window, what, move |_, cx| agent::tree(cx).nodes.iter().any(&shown));
    drawn(window, move |cx| agent::tree(cx).nodes.into_iter().find(is)).unwrap_or_else(|| panic!("{what} went again"))
}

fn named(role: &'static str, name: &'static str) -> impl Fn(&UiNode) -> bool + Clone + Send + 'static {
    move |n| n.role == role && n.name.as_deref() == Some(name)
}

fn middle(n: &UiNode) -> olo_kit::Point<olo_kit::Pixels> {
    point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0))
}

/// Where the window gives any of `secrets` away: to agents, in a tip, or
/// in the text it keeps laid out.
fn given_away<V: View>(window: &WindowHandle<V>, secrets: &[&str]) -> Vec<String> {
    let secrets: Vec<String> = secrets.iter().map(|s| s.to_string()).collect();
    drawn(window, move |cx| {
        let mut found = Vec::new();
        let nodes = agent::tree(cx).nodes;
        let cuts = cx.cut_texts();
        for s in &secrets {
            for n in nodes.iter().filter(|n| [&n.name, &n.value].into_iter().flatten().any(|t| t.contains(s.as_str()))) {
                found.push(format!("agents read {s:?} in the {} {:?}", n.role, n.name.as_deref().unwrap_or_default()));
            }
            if cuts.iter().any(|(_, full)| full.contains(s.as_str())) {
                found.push(format!("a tip has {s:?}"));
            }
            if cx.text_system().keeps_text(s) {
                found.push(format!("the laid-out text kept has {s:?}"));
            }
        }
        found
    })
}

/// (Faults: Show in an item, Show or typing in its editor, a one-time code
/// and the generator's password each put the plain text in the window's
/// tree, where any agent on the screen read it; a long one was in a tip
/// too, and each stayed in the caches of laid-out text after Hide.)
#[test]
fn what_a_person_has_shown_of_a_secret_is_read_and_kept_nowhere() {
    let dir = TestDir::new("pw-secret");
    let home = dir.to_path_buf();
    // (A program of its own, on an agent's screen: Passwords is open there
    // from the start, with nothing of this account's.)
    let ended = lint::own_program_with(NAME, |c| {
        c.env_clear();
        for key in ["HOME", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"] {
            c.env(key, &home);
        }
        c.env("OLO_HEADLESS", "1").env("OLO_SCREEN", "sam").env("OLO_SOCKET", home.join("display"));
        c.env("OLO_PASSWORDS_KEYFILE", home.join("key")).env("OLO_1PASSWORD_SOCKET", home.join("absent"));
        for bus in ["DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS"] {
            c.env(bus, format!("unix:path={}", home.join("absent").display()));
        }
    });
    if ended.is_some() {
        return;
    }
    std::fs::create_dir_all(olo_kit::config_dir()).unwrap();
    std::fs::write(settings_path(), r#"{"local_only":true,"size":[1000,1500]}"#).unwrap();
    std::thread::spawn(main);
    let main = {
        let mut a = APP.wait().lock().unwrap();
        a.open_main();
        a.main.clone().unwrap()
    };
    lint::until_drawn(&main, "what is shared with the screen", |_, _| app().conn == Conn::Ready && !app().loading);

    // A line of the key's own, inside it.
    let key_line: &'static str = agent_key().lines().nth(1).unwrap();
    let now = chrono::Utc::now();
    let concealed = |id: &str, title: &str, value: &str| ItemField::new(id, title, ItemFieldType::Concealed, value);
    let item = Item {
        id: "sample".into(),
        title: "Sample".into(),
        category: ItemCategory::Login,
        vault_id: "v".into(),
        fields: vec![
            ItemField::new("username", "username", ItemFieldType::Text, "sam"),
            concealed("password", "password", PASSWORD),
            concealed("phrase", "phrase", PHRASE),
            ItemField::new("card", "card", ItemFieldType::CreditCardNumber, CARD),
            ItemField::new("key", "key", ItemFieldType::SshKey, agent_key()),
            ItemField::new("otp", "code", ItemFieldType::Totp, OTP),
            ItemField::new("plain", "plain", ItemFieldType::Text, PLAIN),
        ],
        sections: vec![],
        notes: String::new(),
        tags: vec![],
        websites: vec![],
        version: 1,
        files: vec![],
        document: None,
        created_at: now,
        updated_at: now,
    };
    let overview = ItemOverview {
        id: item.id.clone(),
        title: item.title.clone(),
        category: item.category,
        vault_id: item.vault_id.clone(),
        websites: vec![],
        tags: vec![],
        created_at: now,
        updated_at: now,
        state: ItemState::Active,
    };
    {
        let mut a = app();
        a.items = vec![overview];
        a.details.insert(item.id.clone(), item.clone());
        a.selected = Some(item.id.clone());
        a.selected_ids = vec![item.id.clone()];
        a.rev += 1;
        a.changed();
    }

    // The codes there can be while this runs a turn of the clock.
    let codes = || {
        let totp = Totp::parse(OTP).unwrap();
        let code = totp.now().0;
        format!("{} {}", &code[..3], &code[3..])
    };
    let before = codes();
    let mut wrong: Vec<String> = Vec::new();

    // The item: each secret shown as a person shows it, the pointer on its
    // row and Show pressed.
    let secrets = [("password", PASSWORD), ("phrase", PHRASE), ("card", CARD), ("key", key_line)];
    for (row, _) in secrets {
        let hidden = node(&main, row, named("Label", row));
        let at = middle(&hidden);
        drawn(&main, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let show = middle(&node(&main, "Show", named("Button", "Show")));
        drawn(&main, move |cx| cx.headless_click(show));
        node(&main, "Hide", named("Button", "Hide"));
        let shown = node(&main, row, named("Label", row));
        if shown.width <= hidden.width {
            wrong.push(format!("{row}: Show drew nothing longer than its bullets"));
        }
        if shown.value != hidden.value || !shown.value.as_deref().unwrap_or_default().starts_with("••••") {
            wrong.push(format!("{row}: agents read {:?} once shown, {:?} before", shown.value, hidden.value));
        }
    }
    let code = node(&main, "the one-time code", named("Label", "code"));
    if code.value.as_deref() != Some(agent::MASKED) {
        wrong.push(format!("the one-time code reads as {:?}", code.value));
    }
    let all = [PASSWORD, PHRASE, CARD, key_line, &before, &codes()].map(str::to_owned);
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    wrong.extend(given_away(&main, &all).into_iter().map(|w| format!("the item: {w}")));
    // What is no secret is read whole, in a tip where it's cut, and kept
    // laid out (so this looks in the right places).
    let plain = drawn(&main, |cx| (cx.cut_texts().iter().any(|(_, full)| full == PLAIN), cx.text_system().keeps_text(PLAIN)));
    assert_eq!(plain, (true, true), "an ordinary value is in no tip, or not kept");
    assert_eq!(node(&main, "plain", named("Label", "plain")).value.as_deref(), Some(PLAIN));
    assert_eq!(node(&main, "username", named("Label", "username")).value.as_deref(), Some("sam"));
    // Hidden again, nothing of it stays.
    app().revealed.clear();
    app().changed();
    wrong.extend(given_away(&main, &all).into_iter().map(|w| format!("the item, hidden again: {w}")));

    // Its editor: every Show pressed, and a password typed in a new field,
    // which shows from the start.
    app().open_editor(Editor::edit(&item, 0));
    let fields = item.fields.iter().filter(|f| edit::concealed(f.field_type)).count();
    for left in (0..fields).rev() {
        let show = middle(&node(&main, "the editor's Show", named("Button", "Show")));
        drawn(&main, move |cx| cx.headless_click(show));
        lint::until_drawn(&main, "a field shown", move |_, cx| agent::tree(cx).nodes.iter().filter(|n| named("Button", "Show")(n)).count() == left);
    }
    app().add_edit_field(ItemFieldType::Concealed, None);
    let new = middle(&node(&main, "the new field", |n| n.role == "TextInput" && n.name.as_deref() == Some("Password") && n.value.is_none()));
    drawn(&main, move |cx| cx.headless_click(new));
    drawn(&main, |cx| cx.headless_text_input(TextInputEvent::Insert(TYPED.into())));
    lint::until_drawn(&main, "what was typed", |_, _| app().editor.as_ref().is_some_and(|e| e.fields.iter().any(|f| f.value == TYPED)));
    let inputs: Vec<UiNode> = drawn(&main, |cx| agent::tree(cx).nodes).into_iter().filter(|n| n.role == "TextInput").collect();
    for (name, count) in [("Password", 3), ("Card Number", 1), ("SSH Key", 1), ("One-Time Password", 1)] {
        let said: Vec<_> = inputs.iter().filter(|n| n.name.as_deref() == Some(name)).map(|n| n.value.as_deref()).collect();
        if said != vec![Some(agent::MASKED); count] {
            wrong.push(format!("the editor's {name} reads as {said:?}"));
        }
    }
    assert!(inputs.iter().any(|n| n.value.as_deref() == Some("sam")) && inputs.iter().any(|n| n.value.as_deref() == Some(PLAIN)), "the editor's ordinary fields aren't read: {inputs:#?}");
    wrong.extend(given_away(&main, &[PASSWORD, PHRASE, CARD, key_line, OTP, TYPED]).into_iter().map(|w| format!("the editor: {w}")));

    // The generator's password.
    app().open_generator(None);
    let window = app().generator.clone().unwrap();
    let made = drawn(&window, |cx| cx.update_main_view(|g: &mut GeneratorView, _| g.generator.password.clone())).unwrap();
    assert_eq!(made.chars().count(), 20);
    if node(&window, "the generated password", named("Label", "Password")).value.as_deref() != Some(agent::MASKED) {
        wrong.push("the generated password isn't read as bullets".into());
    }
    wrong.extend(given_away(&window, &[&made]).into_iter().map(|w| format!("the generator: {w}")));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A key made for tests.
fn agent_key() -> &'static str {
    crate::agent::RSA_KEY
}
