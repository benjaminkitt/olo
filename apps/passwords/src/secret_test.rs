//! Even when the person shows a secret, agents get bullets for a label
//! and no value for a field. Tips and text caches never hold the secret.
use olo_kit::{TextInputEvent, View, WindowHandle, agent, lint};
use olo_kit_base::commands::UiNode;
use onepassword::ItemField;

use super::*;
use crate::test_app::{drawn, hold, item, middle, named, node, start};

const NAME: &str = "secret_test::what_a_person_has_shown_of_a_secret_is_read_and_kept_nowhere";
const PASSWORD: &str = "xy7-made-up-secret";
/// Longer than its row is wide: cut short with "…".
const PHRASE: &str = "ab3-long-recovery-phrase-that-runs-well-past-the-side-of-the-item-and-of-its-field-in-the-editor-on-any-screen-this-test-opens-end9";
const CARD: &str = "4111 2222 3333 1234";
const OTP: &str = "JBSWY3DPEHPK3PXP";
/// No secret, and as long: its whole is for agents, and in a tip.
const PLAIN: &str = "an-ordinary-value-that-runs-well-past-the-side-of-the-item-and-of-its-field-in-the-editor-on-any-screen-this-test-opens-end9";
const TYPED: &str = "typed-by-hand-77";

/// Where the window gives any of `secrets` away: to agents, in a tip, or
/// in the text it keeps laid out.
pub fn given_away<V: View>(window: &WindowHandle<V>, secrets: &[&str]) -> Vec<String> {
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
    let Some(main) = start(NAME, [1000, 1500]) else { return };

    // A line of the key's own, inside it.
    let key_line: &'static str = agent_key().lines().nth(1).unwrap();
    let concealed = |id: &str, title: &str, value: &str| ItemField::new(id, title, ItemFieldType::Concealed, value);
    let item = item(
        "Sample",
        ItemCategory::Login,
        vec![
            ItemField::new("username", "username", ItemFieldType::Text, "sam"),
            concealed("password", "password", PASSWORD),
            concealed("phrase", "phrase", PHRASE),
            ItemField::new("card", "card", ItemFieldType::CreditCardNumber, CARD),
            ItemField::new("key", "key", ItemFieldType::SshKey, agent_key()),
            ItemField::new("otp", "code", ItemFieldType::Totp, OTP),
            ItemField::new("plain", "plain", ItemFieldType::Text, PLAIN),
        ],
    );
    hold(std::slice::from_ref(&item));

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
        if shown.width != hidden.width {
            wrong.push(format!("{row}: Show changed the width reported to agents from {} to {}", hidden.width, shown.width));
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
    app().open_editor(Editor::edit(&item));
    let fields = item.fields.iter().filter(|f| edit::concealed(f.field_type)).count();
    for left in (0..fields).rev() {
        let show = middle(&node(&main, "the editor's Show", named("Button", "Show")));
        drawn(&main, move |cx| cx.headless_click(show));
        lint::until_drawn(&main, "a field shown", move |_, cx| agent::tree(cx).nodes.iter().filter(|n| named("Button", "Show")(n)).count() == left);
    }
    app().add_edit_field(ItemFieldType::Concealed, None);
    let new = middle(&node(&main, "the new field", |n| n.role == "PasswordInput" && n.name.as_deref() == Some("Password") && n.focused));
    drawn(&main, move |cx| cx.headless_click(new));
    drawn(&main, |cx| cx.headless_text_input(TextInputEvent::Insert(TYPED.into())));
    lint::until_drawn(&main, "what was typed", |_, _| app().editor.as_ref().is_some_and(|e| e.fields.iter().any(|f| f.value == TYPED)));
    let inputs: Vec<UiNode> = drawn(&main, |cx| agent::tree(cx).nodes).into_iter().filter(|n| matches!(n.role.as_str(), "TextInput" | "PasswordInput")).collect();
    for (name, count) in [("Password", 3), ("Card Number", 1), ("SSH Key", 1), ("One-Time Password", 1)] {
        let said: Vec<_> = inputs.iter().filter(|n| n.name.as_deref() == Some(name)).map(|n| (n.role.as_str(), n.value.as_deref())).collect();
        if said != vec![("PasswordInput", None); count] {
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

#[test]
fn the_unlock_password_and_key_passphrase_do_not_report_their_lengths() {
    const TEST: &str = "secret_test::the_unlock_password_and_key_passphrase_do_not_report_their_lengths";
    let Some(main) = crate::test_app::start_under_password(TEST, [1000, 860]) else { return };
    let type_in = |field: &'static str, text: &'static str| {
        let input = || {
            let inputs = crate::test_app::nodes(&main, |n| n.role == "PasswordInput");
            inputs.iter().find(|n| named("PasswordInput", field)(n)).unwrap_or_else(|| panic!("missing {field} in {inputs:?}")).clone()
        };
        lint::settle(&main);
        crate::test_app::click(&main, &input());
        drawn(&main, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
        input().value
    };
    {
        let mut a = app();
        a.new_item(ItemCategory::SshKey);
        let editor = a.editor.as_ref().unwrap().number;
        a.key_work(KeyWork::Opened { editor, field: "private_key".into(), text: "sealed".into(), name: "test key".into(), got: Err(sshkey::Refused::Passphrase { wrong: false }) });
    }
    let passphrase = type_in("Passphrase", "abc");
    app().do_lock();
    let password = type_in("Password", TYPED);
    assert_eq!([passphrase, password], [None, None]);
}

/// A key made for tests.
fn agent_key() -> &'static str {
    crate::agent::RSA_KEY
}
