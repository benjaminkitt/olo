//! Mouse, keyboard and agent commands against Mail's two stand-in accounts.
//! Each case starts a private copy of the test program so a window can claim
//! its saved state at startup, as it would after an upgrade.

use super::resident::{child_case, child_program};
use super::*;
use olo_kit::{Modifiers, MouseButton, commands::UiNode};
use std::{sync::mpsc, time::Instant};

const HANG_GUARD: Duration = Duration::from_secs(75);

fn ask<T: Send + 'static>(window: &WindowHandle<Mail>, f: impl FnOnce(&mut Mail, &mut Cx<Mail>) -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    window.update(move |v, cx| {
        let result = f(v, cx);
        cx.after_flush(move |_| {
            let _ = tx.send(result);
        });
    });
    rx.recv_timeout(HANG_GUARD).expect("Mail's window stopped answering")
}

fn rows(window: &WindowHandle<Mail>) -> Vec<UiNode> {
    olo_kit::lint::nodes(window).into_iter().filter(|n| n.role == "Row" && n.selected.is_some()).collect()
}

fn click(window: &WindowHandle<Mail>, x: f32, y: f32, mods: Modifiers) {
    for down in [true, false] {
        ask(window, move |_, cx| cx.headless_button_with(olo_kit::point(olo_kit::px(x), olo_kit::px(y)), MouseButton::Left, down, mods))
            .recv_timeout(HANG_GUARD)
            .expect("the display did not deliver the click");
    }
}

fn key(window: &WindowHandle<Mail>, key: &'static str) {
    ask(window, move |_, cx| cx.headless_key(key)).recv_timeout(HANG_GUARD).expect("the display did not deliver the key");
    ask(window, |_, _| ());
}

fn selected(window: &WindowHandle<Mail>) -> Vec<usize> {
    rows(window).iter().enumerate().filter_map(|(i, n)| (n.selected == Some(true)).then_some(i)).collect()
}

fn in_languages(languages: &[&str]) -> bool {
    const CASE: &str = "OLO_MAIL_WINDOW_LANGUAGE";
    if child_case(CASE).is_some() {
        return true;
    }
    for language in languages {
        let dir = crate::test_dir::new("mail-window-language-");
        let mut cmd = child_program();
        cmd.env("HOME", dir.path())
            .env("TMPDIR", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
            .env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"))
            .env("OLO_LANGUAGE", language)
            .env(CASE, language);
        let out = crate::tests::resident::run_bounded(&mut cmd);
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{language}: {}", String::from_utf8_lossy(&out.stderr));
    }
    false
}

#[test]
fn the_composer_names_the_sender_and_recipient_in_japanese() {
    if !in_languages(&["ja"]) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("mail-composer-store-");
    let store = Store::at(dir.path());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), move |cx| Mail::with_store(cx, store, Settings::default(), true));
    let editor = ask(&window, |v, cx| {
        let mut draft = composer::Opening::new(&olo_mail::demo::accounts(), 0, "crew@example.org");
        draft.subject = "Archive".into();
        composer::Composer::open(draft, 1, v.store.clone(), cx.messenger())
    });
    olo_kit::lint::settle(&editor);
    let nodes = olo_kit::lint::nodes(&editor);
    let names: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).collect();
    for label in ["差出人:", "宛先:", "件名:"] {
        assert!(names.contains(&label), "{names:?}");
    }
    for (name, value) in [("宛先", "crew@example.org"), ("件名", "Archive")] {
        assert!(nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some(name) && n.value.as_deref() == Some(value)), "{name}: {names:?}");
    }
    editor.close();
    window.close();
}

#[test]
fn a_narrow_reply_keeps_its_quoted_sender_and_all_three_actions() {
    if !in_languages(&["fr", "ru"]) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("mail-reply-language-");
    let store = Store::at(dir.path());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), move |cx| Mail::with_store(cx, store, Settings::default(), true));
    let editor = ask(&window, |v, cx| {
        let message = olo_mail::mime::read(b"From: Marie <m@example.org>\r\nSubject: Plan\r\n\r\nDeck A\r\n");
        let draft = composer::Opening::reply(&olo_mail::demo::accounts(), 0, &message, composer::How::Reply, "plan".into(), None, 0, true);
        composer::Composer::open(draft, 1, v.store.clone(), cx.messenger())
    });
    olo_kit::lint::drawn(&editor, |cx| cx.resize_window(olo_kit::size(olo_kit::px(400.), olo_kit::px(360.))));
    olo_kit::lint::settle(&editor);
    let nodes = olo_kit::lint::nodes(&editor);
    let header = if olo_kit::words::current().code == "fr" { "Marie a écrit :" } else { "Сообщение от Marie:" };
    let quote = format!("{header}\n> Deck A");
    assert!(nodes.iter().any(|n| n.role == "TextInput" && n.value.as_deref().is_some_and(|s| s.contains(quote.as_str()))), "{nodes:?}");
    for label in ["Attach File…", "Save Draft", "Send"] {
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr(label))).expect(label);
        assert!(
            button.enabled && !button.offscreen && button.x + button.width <= 400. - olo_kit::metrics::WINDOW_INSET && button.y + button.height <= 360. - olo_kit::metrics::WINDOW_INSET,
            "{button:?}"
        );
    }
    editor.close();
    window.close();
}

#[test]
fn the_composer_offers_mails_commands_and_profile_shortcuts() {
    use olo_kit::{Keystroke, app_menu, menu};

    if !in_languages(&["en"]) {
        return;
    }
    // The headless program hosts Mail's windows. Resolve their keys as Mail does.
    olo_kit::keys::use_command_profile(APP_ID);
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("mail-composer-keys-");
    let store = Store::at(dir.path());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), move |cx| Mail::with_store(cx, store, Settings::default(), true));
    let editor = ask(&window, |v, cx| {
        let draft = composer::Opening::new(&olo_mail::demo::accounts(), 0, "crew@example.org");
        composer::Composer::open(draft, 1, v.store.clone(), cx.messenger())
    });
    olo_kit::lint::settle(&editor);
    // Resolve the keys without sending a message, saving a draft or opening a file panel.
    let (commands, bindings) = olo_kit::lint::drawn(&editor, |cx| {
        let keys = ["ctrl-shift-d", "ctrl-s", "ctrl-shift-a"].map(|key| menu::shortcut_command(cx, &Keystroke::parse(key).unwrap()));
        assert!(menu::open_bar_menu_titled(cx, "Message"));
        let mut menus = menu::open_menus(cx);
        menu::put_away(cx);
        let message = menus.remove(0);
        let bindings = keys.map(|command| {
            let listed =
                message.items.iter().any(|item| matches!(item, menu::MenuItem::Action(a) if Some(a.command.as_ref()) == command.as_deref() && app_menu::in_profile(a.keyed_as.unwrap_or(&a.command))));
            (command, listed)
        });
        (message.entries(APP_ID).entries, bindings)
    });
    let commands = commands.iter().map(|item| item.command.as_str()).collect::<Vec<_>>();
    assert!(commands.starts_with(&["about-app", "app-settings:mail", "keyboard-shortcuts"]), "{commands:?} {bindings:?}");
    assert_eq!(bindings, ["send", "save-draft", "attach"].map(|command| (Some(command.to_owned()), true)));
    editor.close();
    window.close();
}

#[test]
fn the_assistant_cards_name_the_sender_and_keep_the_subject() {
    if !in_languages(&["de"]) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("mail-cards-store-");
    let store = Store::at(dir.path());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1360.0, 740.0), move |cx| {
        let mut mail = Mail::with_store(cx, store, Settings::default(), true);
        mail.settings.assistant = true;
        mail.book = Arc::new(demo_book());
        mail.accounts = olo_mail::demo::accounts();
        mail.turns = assistant::demo_turns(&mail.book);
        mail.loading = false;
        mail.refresh(cx);
        mail
    });
    olo_kit::lint::settle(&window);
    let labels: Vec<_> = olo_kit::lint::nodes(&window).into_iter().filter(|n| n.role == "Label" || n.role == "Button").filter_map(|n| n.name).collect();
    for line in ["Von: ada@example.com", "An: Charles Babbage", "„Your order has shipped“ archivieren", "Weiterleiten"] {
        assert!(labels.iter().any(|name| name == line), "{line}: {labels:?}");
    }
    ask(&window, |mail, cx| {
        mail.turns.clear();
        cx.invalidate();
    });
    olo_kit::lint::settle(&window);
    let empty = olo_kit::lint::nodes(&window);
    for suggestion in ["Was braucht heute meine Aufmerksamkeit?", "Diese Unterhaltung zusammenfassen", "Meine Flugbuchung finden"] {
        assert!(empty.iter().any(|n| n.name.as_deref() == Some(suggestion)), "missing {suggestion:?}");
    }
    window.close();
}

#[test]
fn the_narrow_reader_keeps_reply_all_and_forward_in_the_desktop_language() {
    if !in_languages(&["de", "ja"]) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("mail-reader-menu-");
    let store = Store::at(dir.path());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 407.0, 753.0), move |cx| {
        let mut mail = Mail::with_store(cx, store, Settings::default(), true);
        mail.book = Arc::new(demo_book());
        mail.accounts = olo_mail::demo::accounts();
        mail.loading = false;
        mail.refresh(cx);
        mail.quiet_open = true;
        mail.step(0, cx);
        mail.list_pane.show_rest();
        mail
    });
    olo_kit::lint::settle(&window);
    let more = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("»")).expect("More");
    click(&window, more.x + more.width / 2.0, more.y + more.height / 2.0, Modifiers::default());
    let items = ask(&window, |_, cx| olo_kit::menu::open_menus(cx).iter().flat_map(|menu| menu.entries(APP_ID).entries).collect::<Vec<_>>());
    for (command, label) in [("reply-all", olo_kit::words::tr("Reply All")), ("forward-message", olo_kit::words::tr_keyed("Mail Forward", "Forward"))] {
        assert!(items.iter().any(|item| item.command == command && item.label == label && item.enabled), "{items:?}");
    }
    window.close();
}

#[test]
fn add_account_keeps_its_inset_in_a_horizontal_third() {
    if !in_languages(&["de"]) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("mail-empty-store-");
    let store = Store::at(dir.path());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1254.0, 226.0), move |cx| {
        let mut mail = Mail::with_store(cx, store, Settings::default(), true);
        mail.loading = false;
        mail
    });
    olo_kit::lint::settle(&window);
    let buttons = olo_kit::lint::nodes(&window);
    let add = buttons.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Konto hinzufügen …")).expect("Add Account");
    assert!(add.enabled && !add.offscreen && 226.0 - add.y - add.height >= olo_kit::metrics::WINDOW_INSET, "{add:?}");
    window.close();
}

#[test]
fn the_unread_count_and_its_heading_share_a_baseline() {
    if !in_languages(&["en", "de"]) {
        return;
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("mail-unread-store-");
    let store = Store::at(dir.path());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), move |cx| {
        let mut mail = Mail::with_store(cx, store, Settings::default(), true);
        mail.book = Arc::new(demo_book());
        mail.accounts = olo_mail::demo::accounts();
        mail.loading = false;
        mail.refresh(cx);
        mail
    });
    let unread = olo_kit::words::count(5, "1 unread", "{n} unread");
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        olo_kit::lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        olo_kit::lint::until_drawn(&window, "Mail to take the display scale", move |_, cx| cx.scale_factor() == scale);
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
        let baseline = |label: &str| lines.iter().filter(|(s, ..)| s == label).map(|(_, y, _)| (y * scale).round() as i32).min().unwrap_or_else(|| panic!("missing {label}: {lines:?}"));
        assert_eq!(baseline("5"), baseline(&unread), "at {scale}×");
    }
    window.close();
}

#[test]
fn conversation_selection() {
    const CASE: &str = "OLO_MAIL_SELECTION_TEST";
    let Some(case) = child_case(CASE) else {
        let dir = crate::test_dir::new("mail-rows-");
        let mut failed = Vec::new();
        for name in
            ["clicks", "menu", "menu-many", "partial", "gmail-labels", "move", "escape", "focus", "save", "restore", "joined", "close", "close-failed", "quit-failed", "quit-close", "quit-race"]
        {
            let mut cmd = child_program();
            cmd.env("HOME", dir.path()).env("TMPDIR", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null").env(CASE, name);
            if matches!(name, "quit-failed" | "quit-close" | "quit-race") {
                let store = dir.path().join(format!("{name}-store"));
                std::fs::create_dir_all(&store).unwrap();
                if name == "quit-failed" {
                    std::fs::create_dir_all(store.join("quit")).unwrap();
                }
                cmd.env("OLO_MAIL_STORE", &store);
            } else {
                cmd.env("OLO_MAIL_DEMO", "1");
            }
            if name == "partial" {
                let data = std::env::var_os("OLO_DATA").unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/../../data").into());
                cmd.env("OLO_LANGUAGE", "de").env("OLO_DATA", data);
            }
            if matches!(name, "restore" | "joined") {
                cmd.env("OLO_RESTORE", dir.path().join(name));
            }
            let out = crate::tests::resident::run_bounded(&mut cmd);
            if !out.status.success() || !String::from_utf8_lossy(&out.stdout).contains("1 passed") {
                failed.push(format!("{name}: {}", String::from_utf8_lossy(&out.stderr)));
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
        return;
    };
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    if case == "quit-close" {
        let root = olo_mail::store::root();
        let quit = crate::resident::quit_path(&root);
        let hold = || {
            let (entered_tx, entered) = mpsc::channel();
            let (release_tx, release) = mpsc::channel::<()>();
            crate::set_quit_worker_hook(move || {
                let _ = entered_tx.send(());
                let _ = release.recv_timeout(HANG_GUARD);
            });
            (entered, release_tx)
        };
        // Quit while a send is pending: pending from the moment Quit is
        // asked, before its worker starts. Compose, approve, a forwarded
        // launch and upgrade waits are gated; cancelling reopens them.
        ask(w, |v, cx| {
            v.replying.insert(7);
            assert!(v.command("quit", cx), "Mail took no Quit");
            assert!(v.quitting.is_some() && !v.leaving, "Quit didn't wait for the pending send");
        });
        assert!(crate::resident::quit_pending(), "Quit wasn't published as pending before its worker");
        assert!(crate::upgrade_busy(), "an upgrade didn't wait for the pending Quit");
        ask(w, |v, cx| {
            assert!(!v.command("compose", cx), "Compose was accepted while Quit waited for a send");
            assert!(v.open_composers.is_empty() && v.composers.is_empty(), "Compose made a composer while Quit was pending");
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            assert!(crate::handle_launch(&launched, &[]), "a forwarded launch was refused while Quit waited for a send");
            assert!(launched.borrow().is_none(), "a deferred launch opened a window before Quit settled");
            assert!(crate::has_deferred_launches(), "a launch during pending Quit wasn't deferred");
            v.turns.push(assistant::Turn {
                question: String::new(),
                answer: String::new(),
                threads: Vec::new(),
                proposals: vec![assistant::Proposal {
                    id: 1,
                    thread: "missing".into(),
                    kind: assistant::Kind::Archive,
                    said: String::new(),
                    about: String::new(),
                    state: assistant::State::Waiting,
                    undo: None,
                    retry: false,
                    origin: ("none".into(), None),
                }],
                failed: false,
            });
            v.approve(1, cx);
            assert!(matches!(v.proposal(1).map(|p| p.state.clone()), Some(assistant::State::Waiting)), "approve ran while Quit waited for a send");
        });
        ask(w, |v, cx| {
            v.replying.remove(&7);
            v.message(Msg::QuitCancelled(v.quitting), cx);
            assert!(v.quitting.is_none() && !v.closing, "QuitCancelled didn't clear quitting");
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            crate::flush_deferred_launches(&launched);
            assert!(launched.borrow().is_some(), "the deferred launch wasn't delivered when Quit was cancelled");
        });
        assert!(!crate::resident::quit_pending(), "QuitCancelled left the app pending");
        assert!(!crate::upgrade_busy(), "an upgrade still waited after QuitCancelled");
        let composed = ask(w, |v, cx| {
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            assert!(crate::handle_launch(&launched, &[]), "a forwarded launch was still gated after QuitCancelled");
            assert!(launched.borrow().is_some(), "a forwarded launch after QuitCancelled opened no window");
            v.turns.push(assistant::Turn {
                question: String::new(),
                answer: String::new(),
                threads: Vec::new(),
                proposals: vec![assistant::Proposal {
                    id: 2,
                    thread: "missing".into(),
                    kind: assistant::Kind::Archive,
                    said: String::new(),
                    about: String::new(),
                    state: assistant::State::Waiting,
                    undo: None,
                    retry: false,
                    origin: ("none".into(), None),
                }],
                failed: false,
            });
            v.approve(2, cx);
            assert!(matches!(v.proposal(2).map(|p| p.state.clone()), Some(assistant::State::Failed(_))), "approve stayed gated after QuitCancelled");
            v.command("compose", cx)
        });
        assert!(composed, "Compose stayed gated after QuitCancelled");
        // A failed send while Quit waited cancels it the same way.
        ask(w, |v, cx| {
            v.replying.insert(8);
            assert!(v.command("quit", cx), "Mail took no Quit");
            assert!(v.quitting.is_some() && !v.leaving, "Quit didn't wait for the second send");
        });
        assert!(crate::resident::quit_pending());
        ask(w, |v, cx| {
            v.message(Msg::Proposed(8, Err("the server said no".into())), cx);
            assert!(v.quitting.is_none() && !v.leaving, "a failed send didn't clear Quit");
            assert!(v.notice.as_ref().is_some_and(|(said, _)| said.starts_with("Mail didn’t quit: a reply wasn’t sent")), "a failed send with Quit waiting said nothing");
            assert!(!crate::resident::quit_pending(), "a failed send left the app pending");
            assert!(!crate::upgrade_busy(), "an upgrade still waited after a failed send cancelled Quit");
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            assert!(crate::handle_launch(&launched, &[]), "a forwarded launch was still gated after a failed send");
            assert!(launched.borrow().is_some(), "a forwarded launch after a failed send opened no window");
            v.turns.push(assistant::Turn {
                question: String::new(),
                answer: String::new(),
                threads: Vec::new(),
                proposals: vec![assistant::Proposal {
                    id: 3,
                    thread: "missing".into(),
                    kind: assistant::Kind::Archive,
                    said: String::new(),
                    about: String::new(),
                    state: assistant::State::Waiting,
                    undo: None,
                    retry: false,
                    origin: ("none".into(), None),
                }],
                failed: false,
            });
            v.approve(3, cx);
            assert!(matches!(v.proposal(3).map(|p| p.state.clone()), Some(assistant::State::Failed(_))), "approve stayed gated after a failed send");
        });
        // A Close asked while a send is pending, then Quit; the send
        // finishes and the Quit worker fails. The earlier Close is cleared
        // with the failure: a later release must not close the window.
        std::fs::create_dir_all(&quit).unwrap();
        let (entered, release) = hold();
        ask(w, |v, cx| {
            v.replying.insert(7);
            assert!(v.command("close", cx), "Mail took no Close");
            assert!(v.closing, "Close didn't wait for the send");
        });
        ask(w, |v, cx| {
            assert!(v.command("quit", cx), "Mail took no Quit");
            assert!(v.quitting.is_some() && v.closing, "Quit didn't wait beside the earlier Close");
        });
        w.messenger().send(Msg::Proposed(7, Ok(String::new())));
        entered.recv_timeout(HANG_GUARD).expect("the quit worker never started after the send finished");
        ask(w, |v, cx| {
            assert!(v.leaving && v.closing, "the Quit worker didn't start while the earlier Close was still marked");
            assert!(!v.command("compose", cx), "Compose was accepted while the Quit worker was pending");
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            assert!(crate::handle_launch(&launched, &[]), "a forwarded launch was refused while the Quit worker was pending");
            assert!(launched.borrow().is_none(), "a deferred launch opened a window while the Quit worker was pending");
            assert!(crate::has_deferred_launches(), "a launch during the pending Quit worker wasn't deferred");
        });
        release.send(()).unwrap();
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let (leaving, quitting, closing, said) = ask(w, |v, _| (v.leaving, v.quitting.is_some(), v.closing, v.notice.as_ref().map(|(said, _)| said.clone())));
            if !leaving {
                assert!(!quitting, "Mail still says it is quitting after the service couldn't be told");
                assert!(!closing, "the earlier Close survived the failed Quit worker");
                assert!(said.as_deref().is_some_and(|s| s.starts_with("Mail didn’t quit: the service couldn’t be told (")), "Mail didn't say why it stayed: {said:?}");
                break;
            }
            assert!(Instant::now() < deadline, "Mail's Quit worker never finished");
        }
        ask(w, |_, _| {
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            crate::flush_deferred_launches(&launched);
            assert!(launched.borrow().is_some(), "the deferred launch wasn't delivered when the Quit worker failed");
        });
        w.messenger().send(Msg::Released);
        ask(w, |v, _| {
            assert!(!v.closing, "a later release left Mail closing after the failed Quit");
        });
        assert!(w.is_open(), "a later release closed Mail's window after the failed Quit");
        // Next a Quit whose worker reports an error: Close while it runs is
        // ignored, and the error is shown in the window that stays open.
        let (entered, release) = hold();
        assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
        entered.recv_timeout(HANG_GUARD).expect("the quit worker never started");
        ask(w, |v, cx| {
            assert!(v.leaving && v.quitting.is_some() && !v.closing, "Quit didn't start leaving");
            assert!(v.command("close", cx), "Mail took no Close");
            assert!(!v.closing, "Close started while Mail was quitting to tell the service");
            assert!(!v.command("compose", cx), "Compose was accepted while Mail was quitting to tell the service");
            assert!(v.open_composers.is_empty() && v.composers.is_empty(), "Compose made a composer while Quit was pending");
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            assert!(crate::handle_launch(&launched, &[]), "a forwarded launch was refused while Mail was quitting to tell the service");
            assert!(launched.borrow().is_none(), "a deferred launch opened a window while Quit was pending");
            assert!(crate::has_deferred_launches(), "a launch during the pending Quit wasn't deferred");
        });
        assert!(w.is_open(), "Close closed the window while the Quit worker ran");
        release.send(()).unwrap();
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let (leaving, quitting, said) = ask(w, |v, _| (v.leaving, v.quitting.is_some(), v.notice.as_ref().map(|(said, _)| said.clone())));
            if !leaving {
                assert!(!quitting, "Mail still says it is quitting after the service couldn't be told");
                assert!(said.as_deref().is_some_and(|s| s.starts_with("Mail didn’t quit: the service couldn’t be told (")), "Mail didn't say why it stayed: {said:?}");
                break;
            }
            assert!(Instant::now() < deadline, "Mail's Quit worker never finished");
        }
        ask(w, |_, _| {
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            crate::flush_deferred_launches(&launched);
            assert!(launched.borrow().is_some(), "a deferred launch wasn't delivered when the final Quit worker failed");
        });
        assert!(w.is_open(), "the window closed after the Quit worker failed");
        // Then a Quit that succeeds: Close is ignored until the result ends
        // Mail, and the service being told ends Mail (quits the app).
        std::fs::remove_dir(&quit).unwrap();
        let (entered, release) = hold();
        assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
        entered.recv_timeout(HANG_GUARD).expect("the second quit worker never started");
        ask(w, |v, cx| {
            assert!(v.leaving && !v.closing, "the second Quit didn't start leaving");
            assert!(v.command("close", cx), "Mail took no Close");
            assert!(!v.closing, "Close started while Mail was quitting to tell the service");
        });
        assert!(w.is_open(), "Close closed the window while the second Quit worker ran");
        release.send(()).unwrap();
        let deadline = Instant::now() + HANG_GUARD;
        while !crate::quit_requested_for_tests() {
            assert!(Instant::now() < deadline, "Mail never asked to quit after the service was told");
            std::thread::sleep(Duration::from_millis(5));
        }
        return;
    }
    if case == "quit-race" {
        let root = olo_mail::store::root();
        let quit = crate::resident::quit_path(&root);
        std::fs::create_dir_all(&quit).unwrap();
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        crate::resident::set_quit_before_result_hook(move || {
            let _ = entered_tx.send(());
            let _ = release.recv_timeout(HANG_GUARD);
        });
        assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
        entered.recv_timeout(HANG_GUARD).expect("the Quit worker never reached its before-result point");
        // The worker has cleared its pending flag but its error has not
        // reached the window: a second Quit command arrives in that gap.
        ask(w, |v, cx| {
            assert!(v.leaving && v.quitting.is_some(), "the failed Quit worker's window didn't show leaving");
            assert!(v.command("quit", cx), "Mail took the second Quit command");
        });
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let (leaving, quitting) = ask(w, |v, _| (v.leaving, v.quitting.is_some()));
            if !leaving && !quitting {
                break;
            }
            assert!(Instant::now() < deadline, "the failed Quit result never reached Mail");
        }
        ask(w, |v, cx| {
            assert!(!v.leaving && v.quitting.is_none() && !v.closing, "the window stayed leaving/quitting/closing after the failed Quit");
            assert!(!crate::resident::quit_pending(), "QUIT_PENDING stayed stuck after a Quit in the failed worker's result window");
            assert!(!crate::upgrade_busy(), "upgrade waits stayed blocked after the failed Quit");
            assert!(v.command("compose", cx), "Compose stayed blocked after the failed Quit");
            v.replying.insert(9);
            assert!(v.command("close", cx), "Mail took no Close after the failed Quit");
            assert!(v.closing, "Close stayed ignored after the failed Quit");
            v.replying.remove(&9);
            v.message(Msg::Stay, cx);
            assert!(!v.closing);
            let launched: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
            assert!(crate::handle_launch(&launched, &[]), "a forwarded launch stayed blocked after the failed Quit");
            assert!(launched.borrow().is_some(), "a forwarded launch after the failed Quit opened no window");
            v.turns.push(assistant::Turn {
                question: String::new(),
                answer: String::new(),
                threads: Vec::new(),
                proposals: vec![assistant::Proposal {
                    id: 4,
                    thread: "missing".into(),
                    kind: assistant::Kind::Archive,
                    said: String::new(),
                    about: String::new(),
                    state: assistant::State::Waiting,
                    undo: None,
                    retry: false,
                    origin: ("none".into(), None),
                }],
                failed: false,
            });
            v.approve(4, cx);
            assert!(matches!(v.proposal(4).map(|p| p.state.clone()), Some(assistant::State::Failed(_))), "approve stayed blocked after the failed Quit");
        });
        // A subsequent Quit still works (now the marker can be written).
        std::fs::remove_dir(&quit).unwrap();
        assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no subsequent Quit");
        let deadline = Instant::now() + HANG_GUARD;
        while !crate::quit_requested_for_tests() {
            assert!(Instant::now() < deadline, "a subsequent Quit after the failed one never ended Mail");
            std::thread::sleep(Duration::from_millis(5));
        }
        return;
    }
    if case == "quit-failed" {
        let taken = ask(w, |v, cx| v.command("quit", cx));
        assert!(taken, "Mail took no Quit");
        let deadline = Instant::now() + HANG_GUARD;
        loop {
            let (leaving, said, quitting) = ask(w, |v, _| (v.leaving, v.notice.as_ref().map(|(said, _)| said.clone()), v.quitting.is_some()));
            if !leaving {
                assert!(!quitting, "Mail still says it is quitting after the service couldn't be told");
                assert!(said.as_deref().is_some_and(|s| s.starts_with("Mail didn’t quit: the service couldn’t be told (")), "Mail didn't say why it stayed: {said:?}");
                break;
            }
            assert!(Instant::now() < deadline, "Mail's Quit worker never finished");
        }
        assert!(!olo_kit::is_quitting(), "Mail quit though the service couldn't be told");
        assert_eq!(olo_kit::window_count(), 1, "Mail's window closed though the service couldn't be told");
        window.close();
        return;
    }
    assert!(demo());
    let until = Instant::now() + HANG_GUARD;
    while !ask(w, |v, _| !v.loading && v.rows.len() >= 5) {
        assert!(Instant::now() < until, "the inbox never loaded");
    }
    let items = rows(w);
    let on = |i: usize, mods| click(w, items[i].x + 48.0, items[i].y + 20.0, mods);
    match case.as_str() {
        "gmail-labels" => {
            let review = || {
                ["INBOX", "[Gmail]/Sent Mail", "[Gmail]/All Mail"].map(|folder| {
                    let mail = DEMO.get().unwrap().imap.messages_of(olo_mail::demo::GMAIL, folder);
                    let mut ids: Vec<_> = mail.iter().map(|m| olo_mail::mime::read(m.raw.as_bytes()).id).filter(|id| id.starts_with("review-")).collect();
                    ids.sort();
                    ids
                })
            };
            fn travel() -> Vec<String> {
                let mail = DEMO.get().unwrap().imap.messages_of(olo_mail::demo::GMAIL, "Travel");
                let mut ids: Vec<_> = mail.iter().map(|m| olo_mail::mime::read(m.raw.as_bytes()).id).collect();
                ids.sort();
                ids
            }
            let before = review();
            assert_eq!(before.each_ref().map(Vec::len), [2, 1, 3]);
            let unrelated = travel();
            assert!(!unrelated.is_empty());
            let expected = ask(w, |v, cx| {
                // Another client adds one label after the last sync. Take the
                // action in the same window turn, before any sync reply can arrive.
                let server = &DEMO.get().unwrap().imap;
                let inbox = server.messages_of(olo_mail::demo::GMAIL, "INBOX");
                let item = inbox.iter().find(|m| olo_mail::mime::read(m.raw.as_bytes()).id == "review-3@engine.example").unwrap();
                let flags: Vec<&str> = item.flags.iter().map(String::as_str).collect();
                server.put_of(olo_mail::demo::GMAIL, "Travel", item.at, &item.raw, &flags);
                let expected = travel();
                // Mail's last view still has one label the server no longer has.
                let book = Arc::make_mut(&mut v.book);
                let letter = book.letters.iter().position(|l| l.s.id == "review-3@engine.example").unwrap();
                let project = book.accounts[book.letters[letter].account].folders.iter().position(|f| f.name == "Projects").unwrap();
                book.move_letter(letter, None, Some(project));
                let thread = v.book.threads.iter().find(|t| t.subject == "Design review on Thursday").unwrap();
                v.act(&[thread.key.clone()], Action::Trash, cx).unwrap();
                expected
            });
            assert_eq!(expected.len(), unrelated.len() + 1);
            olo_kit::lint::until_drawn(w, "the review to reach Trash", |v, _| v.pending.is_empty());
            assert!(review().iter().all(Vec::is_empty));
            assert_eq!(travel(), unrelated, "Trash must leave the other messages alone");
            ask(w, |v, cx| {
                // A partial COPYUID names only one of the two Inbox
                // messages. The next Redo must still be available.
                let before = v.moved_to.len();
                v.moved_to.retain(|_, (_, _, _, mid)| mid != "review-1@engine.example");
                assert_eq!(v.moved_to.len() + 1, before);
                assert!(v.moved_to.values().any(|(_, _, _, mid)| mid == "review-3@engine.example"));
                v.undo(false, cx);
                // Inspect the view before another sync can replace it.
                let letter = v.book.letters.iter().find(|l| l.s.id == "review-3@engine.example").unwrap();
                assert!(!letter.copies.iter().any(|c| v.book.accounts[letter.account].folders[c.folder].name == "Projects"), "Undo showed a label another client removed");
            });
            olo_kit::lint::until_drawn(w, "Mail to put the review back", |v, _| v.pending.is_empty());
            assert_eq!(review(), before, "each message should regain its own labels");
            assert_eq!(travel(), expected, "Undo lost the label added since the last sync");
            assert!(!DEMO.get().unwrap().imap.messages_of(olo_mail::demo::GMAIL, "Projects").iter().any(|m| m.raw.contains("review-3@engine.example")));
            // Queue both changes before the window sees either reply. A
            // fresh Trash step must save the additional membership too.
            let later = ask(w, |v, cx| {
                let server = &DEMO.get().unwrap().imap;
                let inbox = server.messages_of(olo_mail::demo::GMAIL, "INBOX");
                let item = inbox.iter().find(|m| olo_mail::mime::read(m.raw.as_bytes()).id == "review-1@engine.example").unwrap();
                server.put_of(olo_mail::demo::GMAIL, "Travel", item.at, &item.raw, &[]);
                let later = travel();
                v.undo(true, cx);
                let moving = v.pending.len();
                assert!(moving > 0, "Redo queued no move");
                v.undo(false, cx);
                assert!(v.pending.len() > moving, "Undo did not queue before the reply");
                later
            });
            olo_kit::lint::until_drawn(w, "the queued Redo and Undo to finish", |v, _| v.pending.is_empty());
            assert_eq!(review(), before);
            assert_eq!(travel(), later, "Redo reused an earlier snapshot");
            // Queued Undo ran before the window learned the new Trash UID.
            // The next round must follow the moved messages, not that old UID.
            ask(w, |v, cx| v.undo(true, cx));
            olo_kit::lint::until_drawn(w, "the next Redo to reach Trash", |v, _| v.pending.is_empty());
            assert!(review().iter().all(Vec::is_empty));
            ask(w, |v, cx| v.undo(false, cx));
            olo_kit::lint::until_drawn(w, "the next Undo to restore the messages", |v, _| v.pending.is_empty());
            assert_eq!(review(), before, "Undo followed a stale Trash UID");
            assert_eq!(travel(), later);
        }
        "partial" => {
            let (status, failed) = ask(w, |v, cx| {
                let id = v.accounts[0].id();
                let reach = v.reaches[&id].clone();
                v.notice = None;
                v.standing.clear();
                let synced = olo_mail::sync::Synced { partial: vec![("Travel".into(), "access denied".into())], ..Default::default() };
                v.message(Msg::Told(id, reach, Told::Synced(synced)), cx);
                v.status()
            });
            assert!(failed && status.contains("Travel") && status.contains("access denied"), "Mail hid a mailbox error behind {status}");
            ask(w, |v, cx| {
                v.turns.push(assistant::Turn {
                    question: String::new(),
                    answer: String::new(),
                    threads: Vec::new(),
                    failed: false,
                    proposals: vec![assistant::Proposal {
                        id: 5,
                        thread: "review".into(),
                        kind: assistant::Kind::Trash,
                        said: String::new(),
                        about: String::new(),
                        state: assistant::State::Doing,
                        undo: None,
                        retry: false,
                        origin: ("demo".into(), None),
                    }],
                });
                v.undoing.push((5, vec![87, 88], None));
                let reason = "NO [OVERQUOTA] no room for a copy";
                let done = Done { unrestored_labels: Some(reason.into()), ..Done::default() };
                v.message(Msg::Done(87, Ok(done)), cx);
                v.message(Msg::Done(88, Ok(Done::default())), cx);
                let proposal = v.proposal(5).unwrap();
                let assistant::State::Failed(message) = &proposal.state else { panic!("Undo claimed all labels were restored") };
                assert_eq!(message, "Die Nachrichten wurden verschoben, aber Mail konnte nicht alle Gmail-Labels wiederherstellen.\n\nNO [OVERQUOTA] no room for a copy");
                assert!(!proposal.retry);
            });
        }
        "menu" | "menu-many" => {
            let many = case == "menu-many";
            on(0, Modifiers::default());
            if many {
                on(1, Modifiers { shift: true, ..Default::default() });
            }
            let before = ask(w, |v, _| v.chosen().unwrap());
            let at = olo_kit::point(olo_kit::px(items[0].x + 48.0), olo_kit::px(items[0].y + 20.0));
            for down in [true, false] {
                ask(w, move |_, cx| cx.headless_button(at, MouseButton::Right, down)).recv_timeout(HANG_GUARD).unwrap();
            }
            let next = ask(w, |v, cx| {
                let key = v.book.threads[v.rows[3]].key.clone();
                v.look(Some(key.clone()), cx);
                key
            });
            assert!(olo_kit::lint::drawn(w, |cx| olo_kit::menu::choose_shown(cx, "archive")), "no Archive in the conversation menu");
            let visible = ask(w, |v, _| v.rows.iter().map(|&i| v.book.threads[i].key.clone()).collect::<Vec<_>>());
            assert!(visible.contains(&next) && before.iter().all(|key| !visible.contains(key)), "Archive followed the changed selection");
        }
        "clicks" => {
            on(0, Modifiers::default());
            on(2, Modifiers { shift: true, ..Default::default() });
            assert_eq!(selected(w), [0, 1, 2]);
            on(1, Modifiers { control: true, ..Default::default() });
            assert_eq!(selected(w), [0, 2]);
            assert!(rows(w).iter().all(|n| n.checked.is_none()));
            key(w, "ctrl-down");
            key(w, "x");
            assert_eq!(selected(w), [0]);
        }
        "move" => {
            let (accepted, jobs) = ask(w, |v, cx| {
                v.focus.focus(cx);
                v.command("select-all", cx);
                assert!(v.chosen_threads().iter().any(|t| t.account != v.chosen_threads()[0].account));
                let before = v.jobs;
                (v.command("move:Receipts", cx), v.jobs - before)
            });
            assert_eq!((accepted, jobs), (false, 0), "a folder in one account cannot take another account’s mail");
        }
        "escape" => {
            let (i, unread) = ask(w, |v, _| v.rows.iter().enumerate().skip(1).map(|(i, &t)| (i, v.book.threads[t].unread)).find(|(_, count)| *count > 0).unwrap());
            for _ in 0..i {
                key(w, "ctrl-down");
            }
            key(w, "escape");
            assert_eq!(ask(w, move |v, _| v.book.threads[v.rows[i]].unread), unread);
            assert!(selected(w).is_empty());
        }
        "focus" => {
            on(0, Modifiers::default());
            let letter = loop {
                if let Some(n) = olo_kit::lint::nodes(w).into_iter().find(|n| n.role == "Document") {
                    break n;
                }
                assert!(Instant::now() < until, "the reader never showed the letter");
            };
            click(w, letter.x + 2.0, letter.y + 4.0, Modifiers::default());
            assert!(ask(w, |v, cx| v.command("select-all", cx)));
            assert_eq!(ask(w, |v, _| v.chosen_threads().len()), 1, "Select All in the letter selected conversations");
            assert!(ask(w, |v, _| reader::selected_text(v).is_some()));
            on(0, Modifiers::default());
            key(w, "ctrl-a");
            assert!(ask(w, |v, _| v.chosen_threads().len() == v.rows.len()));
        }
        "save" => {
            let third = items[2].value.clone().unwrap();
            assert!(ask(w, move |v, cx| v.command(&format!("choose:{third}"), cx)));
            key(w, "ctrl-down");
            let state = ask(w, |v, cx| v.save_state(cx).unwrap());
            std::fs::write(std::env::temp_dir().join("restore"), &state).unwrap();

            // Before the older mail arrived, these replies had separate
            // rows. The inbox now groups them under their first message.
            let mut saved: Saved = serde_json::from_str(&state).unwrap();
            saved.chosen = ask(w, |v, _| {
                let thread = v.rows.iter().map(|&i| &v.book.threads[i]).find(|t| t.letters.len() >= 3).unwrap();
                thread.letters[1..3].iter().map(|&li| v.book.letters[li].key.clone()).collect()
            });
            saved.cursor = saved.chosen.last().cloned();
            saved.anchor = saved.chosen.first().cloned();
            std::fs::write(std::env::temp_dir().join("joined"), serde_json::to_vec(&saved).unwrap()).unwrap();
        }
        "joined" => {
            let targets = ask(w, |v, _| v.chosen().unwrap());
            let highlighted: Vec<_> = items.iter().filter(|r| r.selected == Some(true)).map(|r| r.value.clone().unwrap()).collect();
            assert_eq!(targets, highlighted, "a command would act on mail outside the highlight");
            assert_eq!(targets.len(), 1, "one conversation must get one action");
        }
        // Mail ▸ Close (⌘W) closes the window and Mail runs on, listed in
        // Deskbar; only Quit ends it, and its mail with it (issue #89:
        // Close quit Mail, and the service stopped until Mail opened).
        "close" => {
            // (Not `ask`: the window is gone before it would answer.) The
            // window ends as the task that closes it does; `done` goes
            // once that task is over (run after it, or dropped with its
            // looper).
            let (took_tx, took) = mpsc::channel();
            let (done_tx, done) = mpsc::channel::<()>();
            w.update(move |v, cx| {
                let _ = took_tx.send(v.command("close", cx));
                cx.looper().defer(move |_| drop(done_tx));
            });
            assert_eq!(took.recv_timeout(HANG_GUARD), Ok(true), "Mail took no Close");
            assert_ne!(done.recv_timeout(HANG_GUARD), Err(mpsc::RecvTimeoutError::Timeout), "Mail's window stopped answering");
            assert_eq!(olo_kit::window_count(), 0, "Close left Mail's window open");
            assert!(!olo_kit::is_quitting(), "Close quit Mail");
            return;
        }
        // Close while a reply is going out waits for it; when it fails,
        // the window stays, its card saying why (it closed with the card
        // unseen: the lead's review of #89). The reply is marked as going
        // out as Send marks it, and its end comes as its worker sends it.
        "close-failed" => {
            let waiting = ask(w, |v, cx| {
                v.replying.insert(7);
                assert!(v.command("close", cx), "Mail took no Close");
                v.notice.as_ref().map(|(said, _)| said.clone())
            });
            assert_eq!(waiting.as_deref(), Some("Mail closes its window once the message being sent has gone."));
            w.messenger().send(Msg::Proposed(7, Err("the server said no".into())));
            let (closing, said) = ask(w, |v, _| (v.closing, v.notice.as_ref().map(|(said, _)| said.clone())));
            assert!(!closing, "Mail still closes once anything else is done");
            assert_eq!(said.as_deref(), Some("Mail didn’t close: a reply wasn’t sent (its card says why)."));
            assert_eq!(olo_kit::window_count(), 1, "the window closed with the failed reply unseen");
            return;
        }
        "restore" => {
            assert_eq!(ask(w, |v, _| v.choice.cursor.clone()), items[3].value, "the keyboard row changed on reload");
            assert_eq!(selected(w), [0, 2]);
            key(w, "shift-down");
            assert_eq!(selected(w), [2, 3, 4], "the range lost its anchor or keyboard row");
        }
        _ => unreachable!(),
    }
    window.close();
}

/// Windowed QuitResult(Ok) is decided on the app looper with launch
/// intake: a launch already accepted just before the successful result
/// (its queue step held across the result) is queued and then seen, so
/// Mail survives, reconciles the service and delivers it instead of
/// ending and losing the acknowledged launch.
#[test]
fn a_launch_accepted_across_windowed_quit_result_is_not_lost() {
    const CASE: &str = "OLO_MAIL_WINDOWED_QUIT_RACE_TEST";
    let Some(runtime) = child_case(CASE) else {
        let dir = crate::test_dir::with_limit("mail-windowed-race-", 70);
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let mut cmd = child_program();
        cmd.env("HOME", dir.path())
            .env("TMPDIR", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
            .env("OLO_MAIL_STORE", &store)
            .env(CASE, dir.path());
        let out = crate::tests::resident::run_bounded(&mut cmd);
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "a launch accepted across a windowed QuitResult was lost: {}", String::from_utf8_lossy(&out.stderr));
        return;
    };
    let _ = runtime;
    let _lint = olo_kit::lint::Lint::new();
    let (app_tx, app_rx) = mpsc::channel::<Box<dyn std::any::Any + Send>>();
    crate::set_test_app_looper(app_tx);
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    // A message being sent gave the pending Quit its notice.
    let quit_notice = olo_kit::words::tr("Mail quits once the message being sent has gone.");
    w.messenger().send(Msg::Say(quit_notice.to_string()));
    assert!(ask(w, move |v, _| v.notice.as_ref().is_some_and(|(said, _)| said == quit_notice)));
    // A Quit is pending (as when its worker is about to succeed).
    let quit = crate::resident::request_quit();
    ask(w, move |v, _| {
        v.quitting = Some(quit);
        v.leaving = true;
    });
    assert!(crate::resident::quit_pending());
    // The launcher's launch is already accepted (kit calls Launch::take on
    // the app looper before the app handler queues it); hold its queue
    // step across the window's successful QuitResult.
    let launch = olo_kit::instance::Launch::new(vec!["--show".into(), "x".into()], None);
    assert!(launch.take(), "the launcher's launch wasn't acknowledged");
    w.messenger().send(Msg::QuitResult(quit, Ok(())));
    // (Its looper handles the messenger send before this update.)
    ask(w, |_, _| ());
    assert!(!crate::quit_requested_for_tests(), "the windowed QuitResult ended Mail before the app looper handled the accepted launch");
    let slot: std::rc::Rc<std::cell::RefCell<Option<WindowHandle<Mail>>>> = std::rc::Rc::new(std::cell::RefCell::new(Some(window.clone())));
    // The held launch step finishes on the app looper: queued as deferred.
    crate::handle_app_message(Box::new(launch), &slot);
    assert!(crate::has_deferred_launches(), "the accepted launch wasn't deferred");
    // Then the windowed successful result is handled on the app looper.
    let result = app_rx.recv_timeout(HANG_GUARD).expect("the windowed QuitResult never reached the app looper");
    crate::handle_app_message(result, &slot);
    assert!(!crate::quit_requested_for_tests(), "Mail ended and lost an accepted deferred launch");
    assert!(!crate::has_deferred_launches(), "the deferred launch wasn't consumed");
    assert!(slot.borrow().is_some(), "the surviving Mail lost its window");
    assert!(w.is_open(), "Mail's window closed after the superseded Quit");
    ask(w, |v, _| {
        assert!(!v.leaving && v.quitting.is_none() && !v.closing, "the view stayed quitting after the superseded Quit");
        assert!(v.notice.is_none(), "a stale quit notice stayed after QuitSuperseded: {:?}", v.notice);
    });
    window.close();
}
