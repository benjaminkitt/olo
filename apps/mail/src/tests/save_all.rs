//! Quit with several composers changed: one question, each saved as a
//! draft, and a draft that can't be kept said by the composer's name. A
//! composer sending or saving when asked is waited for, and one act runs
//! at a time. Each case runs Mail in a program of its own with a store of
//! its own.

use super::*;
use olo_kit::widgets::SaveAllQuestion;
use std::{process::Command, sync::mpsc, time::Instant};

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

/// Every name and value a window shows, as agents read it.
fn shown<V: olo_kit::View>(window: &WindowHandle<V>) -> Vec<String> {
    olo_kit::lint::settle(window);
    olo_kit::lint::nodes(window).into_iter().flat_map(|n| [n.name.map(|s| s.to_string()), n.value.map(|s| s.to_string())]).flatten().collect()
}

fn shows<V: olo_kit::View>(window: &WindowHandle<V>, text: &str) -> bool {
    shown(window).iter().any(|line| line.contains(text))
}

/// Presses the question's button named `name` as a person would.
fn press<V: olo_kit::View>(question: &WindowHandle<V>, name: &str) {
    olo_kit::lint::settle(question);
    let nodes = olo_kit::lint::nodes(question);
    let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no button named {name} in {:?}", shown(question)));
    let at = olo_kit::point(olo_kit::px(button.x + button.width / 2.0), olo_kit::px(button.y + button.height / 2.0));
    for down in [None, Some(true), Some(false)] {
        let (tx, rx) = mpsc::channel();
        question.with(move |cx| {
            let _ = tx.send(match down {
                None => cx.headless_move(at, None, Default::default()),
                Some(down) => cx.headless_button(at, olo_kit::MouseButton::Left, down),
            });
        });
        rx.recv_timeout(HANG_GUARD).expect("the question answers").recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the display to take the input");
    }
    olo_kit::lint::nodes(question);
}

/// Types `keystroke` in the question as a person would, and waits till
/// its window has taken it.
fn type_in(question: &WindowHandle<SaveAllQuestion>, keystroke: &'static str) {
    let (tx, rx) = mpsc::channel();
    question.with(move |cx| {
        let _ = tx.send(cx.headless_key(keystroke));
    });
    rx.recv_timeout(HANG_GUARD).expect("the question answers").recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the display to take the key");
    olo_kit::lint::settle(question);
}

/// How many times `window` was asked to come forward.
fn activations<V: olo_kit::View>(window: &WindowHandle<V>) -> u64 {
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        let _ = tx.send(cx.headless_activations());
    });
    rx.recv_timeout(HANG_GUARD).expect("the window answers").recv_timeout(HANG_GUARD).expect("the display answers")
}

/// Mail's composers, in the order they opened.
fn composers(window: &WindowHandle<Mail>) -> Vec<WindowHandle<composer::Composer>> {
    ask(window, |v, _| v.composers.iter().filter(|(_, c)| c.is_open()).map(|(_, c)| c.clone()).collect())
}

/// Whether `composer` is still open: one closed since drops what it was
/// asked to do, at once.
fn still_open(composer: &WindowHandle<composer::Composer>) -> bool {
    let (tx, rx) = mpsc::channel();
    composer.update(move |_, _| {
        let _ = tx.send(());
    });
    rx.recv_timeout(HANG_GUARD).is_ok()
}

/// Holds the next send or draft save as it starts on its worker: the
/// first receiver hears it has started, and it goes on when the second's
/// sender says so.
fn hold_work() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered) = mpsc::channel();
    let (release_tx, release) = mpsc::channel::<()>();
    composer::set_work_hook(move || {
        let _ = entered_tx.send(());
        let _ = release.recv_timeout(HANG_GUARD);
    });
    (entered, release_tx)
}

/// Runs `test` again for each of `cases` in a Mail of its own, with a
/// store of its own, in English. In that program: the case it runs.
fn own_mail(test: &str, cases: &[&str]) -> Option<String> {
    const CASE: &str = "OLO_MAIL_SAVE_ALL_CASE";
    let test = format!("tests::save_all::{test}");
    let args = ["--exact", test.as_str(), "--nocapture"];
    // (Only the Mail this program started for the case: CASE holds its
    // parent's id and the case, and it was given those arguments alone.
    // One that inherited CASE, or runs other tests too, starts a Mail of
    // its own for each case like any other.)
    let given = std::env::var(CASE).unwrap_or_default();
    if let Some((parent, case)) = given.split_once(' ')
        && parent == std::os::unix::process::parent_id().to_string()
        && std::env::args().skip(1).eq(args)
    {
        return Some(case.to_owned());
    }
    let dir = crate::test_dir::new("mail-save-all-");
    let mut failed = Vec::new();
    for name in cases {
        let store = dir.path().join(format!("{name}-store"));
        std::fs::create_dir_all(store.join("drafts")).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(args)
            .env_clear()
            .env("HOME", dir.path())
            .env("TMPDIR", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
            .env("OLO_MAIL_STORE", &store)
            .env("OLO_LANGUAGE", "en")
            .env(CASE, format!("{} {name}", std::process::id()));
        let out = crate::tests::resident::run_bounded(&mut cmd);
        if !out.status.success() || !String::from_utf8_lossy(&out.stdout).contains("1 passed") {
            failed.push(format!("{name}: {}", String::from_utf8_lossy(&out.stderr)));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    None
}

/// A case of these tests runs in a Mail of its own, with its own store,
/// home and temporary folder and in English, whatever the test program
/// inherited of the variable that names a case. Before, an inherited
/// value, an empty one too, ran the case in the program that inherited
/// it: in its language (here German, where no button says “Don’t Save”),
/// with its store and its temporary folder.
#[test]
fn a_case_runs_in_a_mail_of_its_own_whatever_was_inherited() {
    let dir = crate::test_dir::new("mail-inherited-");
    let store = dir.path().join("store");
    std::fs::create_dir_all(store.join("drafts")).unwrap();
    for inherited in ["", "close"] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "tests::save_all::close_asks_again_when_an_attachment_lands_during_its_question", "--nocapture"])
            .env_clear()
            .env("HOME", dir.path())
            .env("TMPDIR", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
            .env("OLO_MAIL_STORE", &store)
            .env("OLO_LANGUAGE", "de")
            .env("OLO_MAIL_SAVE_ALL_CASE", inherited);
        let out = crate::tests::resident::run_bounded(&mut cmd);
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "with {inherited:?} inherited, the case didn't run in a Mail of its own:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Two composers with changes, by their subjects, from a stand-in
/// account that isn't set up here: each draft is kept on this computer
/// alone, and nothing is sent to a server.
fn two_composers(window: &WindowHandle<Mail>) {
    ask(window, |v, cx| {
        v.accounts = olo_mail::demo::accounts();
        for subject in ["Harbour plans", "Lighthouse visit"] {
            let mut opening = composer::Opening::new(&v.accounts, 0, "crew@example.org");
            opening.subject = subject.into();
            opening.text = "Meet at the pier at nine.".into();
            opening.unsaved = Some(String::new());
            v.open_composer(opening, cx);
        }
    });
}

#[test]
fn a_reply_starts_above_the_quote_and_clicks_below_the_first_line_edit_the_message() {
    let Some(_) = own_mail("a_reply_starts_above_the_quote_and_clicks_below_the_first_line_edit_the_message", &["reply"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let quote = ask(&window, |v, cx| {
        v.accounts = olo_mail::demo::accounts();
        let note = olo_mail::mime::read(b"From: Jo <jo@example.org>\r\nSubject: Dinner\r\n\r\nAt seven?\r\n");
        let reply = composer::Opening::reply(&v.accounts, 0, &note, composer::How::ReplyAll, "dinner".into(), None, 0, false);
        let quote = reply.text.clone();
        v.open_composer(reply, cx);
        quote
    });
    let reply = composers(&window).pop().unwrap();
    let field = || olo_kit::lint::nodes(&reply).into_iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("Message")).unwrap();
    olo_kit::lint::settle(&reply);
    let type_letter = |letter: &'static str| {
        let keystroke = olo_kit::Keystroke { key: letter.into(), key_char: Some(letter.into()), ..Default::default() };
        olo_kit::lint::drawn(&reply, move |cx| cx.headless_key_event(olo_kit::KeyDownEvent { keystroke, is_held: false })).recv_timeout(HANG_GUARD).unwrap();
        olo_kit::lint::drawn(&reply, |_| ());
    };
    type_letter("a");
    let body = field();
    let below = olo_kit::point(olo_kit::px(body.x + 15.), olo_kit::px(body.y + body.height + 45.));
    olo_kit::lint::drawn(&reply, move |cx| cx.headless_move(below, None, Default::default())).recv_timeout(HANG_GUARD).unwrap();
    for down in [true, false] {
        olo_kit::lint::drawn(&reply, move |cx| cx.headless_button(below, olo_kit::MouseButton::Left, down)).recv_timeout(HANG_GUARD).unwrap();
    }
    type_letter("b");
    assert_eq!(field().value.unwrap(), format!("a{quote}b"), "the message field at {body:?}");
}

#[test]
fn saving_immediately_after_attach_keeps_the_file() {
    let Some(_) = own_mail("saving_immediately_after_attach_keeps_the_file", &["attach"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let files = crate::test_dir::new("draft-attachment-");
    let path = files.path().join("Tide tables.pdf");
    std::fs::write(&path, b"%PDF-1.7").unwrap();
    let original = ask(&window, |v, cx| {
        v.accounts = olo_mail::demo::accounts();
        let note = olo_mail::mime::read(b"From: Jo <jo@example.org>\r\nSubject: Dinner\r\n\r\nAt seven?\r\n");
        let original = olo_mail::store::OnServer { account: v.accounts[0].id(), folder: "INBOX".into(), uid: 4, validity: 1, key: "dinner".into(), reach: None };
        let opening = composer::Opening::reply(&v.accounts, 0, &note, composer::How::Reply, original.key.clone(), Some(original.clone()), 0, false);
        v.open_composer(opening, cx);
        original
    });
    let first = composers(&window).remove(0);
    let attachment = path.clone();
    first.update(move |c, cx| {
        // Save before the size lookup can report back to the window.
        olo_kit::View::message(c, composer::Said::Attach(vec![attachment]), cx);
        assert!(olo_kit::View::command(c, "save-draft", cx));
    });
    let deadline = Instant::now() + HANG_GUARD;
    while !shows(&first, "Saved on this computer only") {
        assert!(Instant::now() < deadline, "the draft was never saved");
    }
    let drafts = olo_mail::store::Store::at(olo_mail::store::root()).drafts();
    assert_eq!(drafts[0].attachments, [path]);
    let reopened = composer::Opening::draft(&olo_mail::demo::accounts(), &drafts[0]);
    assert_eq!(reopened.answers, Some(original));
}

#[test]
fn saving_an_open_draft_leaves_another_windows_changes_intact() {
    let Some(_) = own_mail("saving_an_open_draft_leaves_another_windows_changes_intact", &["conflict"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let store = olo_mail::store::Store::at(olo_mail::store::root());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let original =
        olo_mail::store::Draft { id: "trip@example.org".into(), account: olo_mail::demo::accounts()[0].id(), text: "Meet at the pier.".into(), rev: olo_mail::store::new_rev(), ..Default::default() };
    store.save_draft(&original).unwrap();
    let open = original.clone();
    ask(&window, move |v, cx| {
        v.accounts = olo_mail::demo::accounts();
        v.open_composer(composer::Opening::draft(&v.accounts, &open), cx);
    });
    let composer = composers(&window).remove(0);
    let (started, resume) = hold_work();
    composer.update(|c, cx| {
        c.type_in_message(" Bring a coat.", cx);
        assert!(olo_kit::View::command(c, "save-draft", cx));
    });
    started.recv_timeout(HANG_GUARD).unwrap();
    let other = olo_mail::store::Draft { text: "Meet at the station.".into(), rev: olo_mail::store::new_rev(), ..original };
    store.save_draft(&other).unwrap();
    resume.send(()).unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    while !olo_kit::lint::nodes(&composer).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Save Draft") && n.enabled) {
        assert!(Instant::now() < deadline, "Save Draft never finished");
    }
    assert_eq!(store.drafts(), [other]);
    assert!(shows(&composer, "Bring a coat."));
    assert!(shows(&composer, "couldn’t be saved"));
}

#[test]
fn draft_delete_and_undo_leave_a_newer_copy_alone() {
    let Some(case) = own_mail("draft_delete_and_undo_leave_a_newer_copy_alone", &["delete", "undo", "both"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let store = olo_mail::store::Store::at(olo_mail::store::root());
    let original = Draft { id: "trip@example.org".into(), text: "Meet at the pier.".into(), rev: olo_mail::store::new_rev(), ..Default::default() };
    let mut expected = original.clone();
    if case != "both" {
        expected.text = "Meet at the station.".into();
        expected.rev = olo_mail::store::new_rev();
    }
    store.save_draft(&expected).unwrap();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    ask(&window, move |v, cx| {
        let draft = Box::new(original);
        if case != "undo" {
            v.perform(&What::Draft { draft: draft.clone(), on: false }, cx).unwrap();
        }
        if case != "delete" {
            v.perform(&What::Draft { draft, on: true }, cx).unwrap();
        }
    });
    let deadline = Instant::now() + HANG_GUARD;
    while !ask(&window, |v, _| v.draft_jobs.is_empty()) {
        assert!(Instant::now() < deadline, "Mail never finished changing the draft");
    }
    assert_eq!(store.drafts(), [expected]);
}

#[test]
fn a_draft_saved_before_account_ids_can_still_be_read_and_trashed() {
    let Some(_) = own_mail("a_draft_saved_before_account_ids_can_still_be_read_and_trashed", &["legacy"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let store = Store::at(olo_mail::store::root());
    let account = olo_mail::demo::accounts().remove(0);
    let old = Draft { id: "trip@example.org".into(), account: account.address.clone(), text: "Bring the spare key.".into(), ..Default::default() };
    store.save_draft(&old).unwrap();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    olo_kit::lint::until_drawn(&window, "Mail’s first read", |v, _| !v.loading);
    let key = ask(&window, move |v, cx| {
        v.accounts = vec![account.clone()];
        let mut kept = vec![olo_mail::store::Kept { account, folders: vec![], reach: None }];
        olo_mail::store::add_local_drafts(&mut kept, &v.drafts);
        v.book = Arc::new(Book::new(kept, &[], now()));
        let key = v.book.letters[0].key.clone();
        v.read_whole(&key, cx);
        key
    });
    olo_kit::lint::until_drawn(&window, "Mail to finish reading the draft", |v, _| v.reading.asked.is_empty());
    let read = ask(&window, |v, _| v.reading.bodies.values().any(|r| r.mail.text.contains("Bring the spare key.")));
    assert!(read, "Mail listed the draft but did not show its text");
    ask(&window, move |v, cx| v.act(&[key], Action::Trash, cx)).unwrap();
    olo_kit::lint::until_drawn(&window, "Mail to finish moving the draft", |v, _| v.draft_jobs.is_empty());
    assert!(store.drafts().is_empty());
}

#[test]
fn a_reply_restored_after_upgrade_keeps_both_copies_when_the_account_is_gone() {
    let Some(case) = own_mail("a_reply_restored_after_upgrade_keeps_both_copies_when_the_account_is_gone", &["upgrade", "legacy"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let store = olo_mail::store::Store::at(olo_mail::store::root());
    let base = olo_mail::store::new_rev();
    let server = olo_mail::store::OnServer { account: "gmail:jo@example.org".into(), folder: "Drafts".into(), uid: 4, validity: 1, ..Default::default() };
    let unsaved = Draft {
        id: "trip@example.org".into(),
        account: server.account.clone(),
        text: "Bring the spare key.".into(),
        rev: olo_mail::store::new_rev(),
        server: Some(server.clone()),
        left: vec![olo_mail::store::OnServer { uid: 3, ..server }],
        uploaded: base,
        ..Default::default()
    };
    let newer = Draft { text: "Meet at the station.".into(), rev: olo_mail::store::new_rev(), ..unsaved.clone() };
    store.save_draft(&newer).unwrap();
    let mut state = serde_json::json!({"composers": [unsaved.id], "drafts": [unsaved]});
    if case == "upgrade" {
        state["bases"] = serde_json::json!({"trip@example.org": base});
    }
    crate::resident::keep(state.to_string());
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let deadline = Instant::now() + HANG_GUARD;
    while ask(&window, |v, _| v.loading) {
        assert!(Instant::now() < deadline, "Mail never finished restoring drafts");
    }
    assert_eq!(store.drafts(), [newer.clone()]);
    let reply = composers(&window).pop().expect("the unsaved message should be open");
    assert!(shows(&reply, "Bring the spare key."));
    reply.update(|c, cx| assert!(c.command("save-draft", cx)));
    while !shows(&reply, "Saved on this computer only") {
        assert!(Instant::now() < deadline && !shows(&reply, "couldn’t be saved"), "the restored message could not be saved separately");
    }
    let saved = store.drafts();
    assert_eq!(saved.len(), 2);
    assert!(saved.contains(&newer));
    let copy = saved.iter().find(|d| d.id != newer.id).unwrap();
    assert_eq!(copy.account, newer.account);
    assert!(copy.server.is_none() && copy.left.is_empty() && copy.uploaded == 0);
    reply.update(|c, cx| assert!(c.command("close", cx)));
    olo_kit::lint::until_drawn(&window, "both drafts to be listed after closing the composer", |v, _| v.open_composers.is_empty() && v.drafts.len() == 2);
    let ids = [newer.id, copy.id.clone()];
    ask(&window, move |v, cx| {
        for id in ids {
            v.open_draft(&id, cx)
        }
    });
    let reopened = composers(&window);
    assert_eq!(reopened.len(), 2);
    assert!(shows(&reopened[0], "Meet at the station."));
    assert!(shows(&reopened[1], "Bring the spare key."));
    assert_eq!(store.drafts(), saved);
}

#[test]
fn cancelling_log_out_while_mail_words_the_question_opens_no_window() {
    use crate::save_all::tests_seam;
    use olo_kit::SessionEndEvent::{Cancelled, Ending};

    let Some(_) = own_mail("cancelling_log_out_while_mail_words_the_question_opens_no_window", &["cancel"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let questions = tests_seam::hear();
    let (ready, started) = mpsc::channel();
    let (resume, pause) = mpsc::channel();
    let (posted, finished) = mpsc::channel();
    *tests_seam::WORDING.lock().unwrap() = Some((ready, pause, posted));
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    two_composers(&window);
    ask(&window, |v, cx| v.session_event(Ending { serial: 8, why: olo_kit::SessionEnd::LogOut }, cx));
    started.recv_timeout(HANG_GUARD).expect("Mail never started its question");
    ask(&window, |v, cx| v.session_event(Cancelled { serial: 8 }, cx));
    resume.send(()).unwrap();
    finished.recv_timeout(HANG_GUARD).expect("Mail never received the worded question");
    assert_eq!(composers(&window).len(), 2);
    assert!(questions.try_recv().is_err(), "Mail showed a question after Log Out was cancelled");
}

/// Quit with two composers changed asks once, each row going to
/// Drafts. Save All keeps both drafts (on this computer alone, with no
/// account to upload to) and Mail goes on to quit. Before, each composer
/// asked its own question at once. With the drafts folder read-only,
/// each row fails in the composer's own words, with no path of Mail's
/// store, and Mail stays. ⌘Q pressed again in the question is Mail's
/// Quit, which brings the question forward and leaves it up: before,
/// Mail quit at once and lost both messages, and then a second Quit
/// brought nothing forward.
#[test]
fn quit_saves_every_composer_as_a_draft_after_one_question() {
    use super::resident::{child_case, child_program};
    const CASE: &str = "OLO_MAIL_SAVE_ALL_TEST";
    let Some(case) = child_case(CASE) else {
        let dir = crate::test_dir::new("mail-save-all-");
        let mut failed = Vec::new();
        for name in ["saved", "failed"] {
            let store = dir.path().join(format!("{name}-store"));
            std::fs::create_dir_all(store.join("drafts")).unwrap();
            if name == "failed" {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(store.join("drafts"), std::fs::Permissions::from_mode(0o500)).unwrap();
                // (An account that writes into a read-only folder anyway,
                // root, can't see a draft refused this way.)
                if std::fs::write(store.join("drafts/probe"), "").is_ok() {
                    eprintln!("the failed case is left out: this account writes into a read-only folder");
                    continue;
                }
            }
            let mut cmd = child_program();
            cmd.env("HOME", dir.path())
                .env("TMPDIR", dir.path())
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
                .env("OLO_MAIL_STORE", &store)
                .env("OLO_LANGUAGE", "en")
                .env(CASE, name);
            let out = crate::tests::resident::run_bounded(&mut cmd);
            if !out.status.success() || !String::from_utf8_lossy(&out.stdout).contains("1 passed") {
                failed.push(format!("{name}: {}", String::from_utf8_lossy(&out.stderr)));
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
        return;
    };
    let _lint = olo_kit::lint::Lint::new();
    let questions = crate::save_all::tests_seam::hear();
    let (app_tx, app_rx) = mpsc::channel();
    crate::set_test_app_looper(app_tx);
    crate::serve_quit_shortcut();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    two_composers(w);
    assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
    let question = questions.recv_timeout(HANG_GUARD).expect("Mail asked no question");
    assert!(shows(&question, "Save 2 messages as drafts before quitting?"), "{:?}", shown(&question));
    assert!(shows(&question, "Harbour plans") && shows(&question, "Lighthouse visit") && shows(&question, "Drafts"), "{:?}", shown(&question));
    let raised = activations(&question);
    type_in(&question, "ctrl-q");
    let slot = std::rc::Rc::new(std::cell::RefCell::new(Some(window.clone())));
    loop {
        let posted = app_rx.recv_timeout(HANG_GUARD).expect("⌘Q in the question reached nothing of Mail's");
        let shortcut = posted.is::<crate::QuitShortcut>();
        crate::handle_app_message(posted, &slot);
        if shortcut {
            break;
        }
    }
    let (quitting, leaving) = ask(w, |v, _| (v.quitting.is_some(), v.leaving));
    assert!(quitting && !leaving && shows(&question, "Save All"), "⌘Q in the question didn’t leave it up");
    assert!(activations(&question) > raised, "the second Quit didn’t bring the question forward");
    press(&question, "Save All");
    let store = olo_mail::store::root();
    let deadline = Instant::now() + HANG_GUARD;
    match case.as_str() {
        "saved" => {
            while !ask(w, |v, _| v.leaving) && !crate::quit_requested_for_tests() {
                assert!(Instant::now() < deadline, "Mail didn’t go on to quit after the drafts were saved");
            }
            let mut subjects: Vec<String> = olo_mail::store::Store::at(&store).drafts().into_iter().map(|d| d.subject).collect();
            subjects.sort();
            assert_eq!(subjects, ["Harbour plans", "Lighthouse visit"], "the drafts weren’t kept");
        }
        "failed" => {
            let said = "You don’t have permission to change “Harbour plans”.";
            while !shows(&question, said) {
                assert!(Instant::now() < deadline, "the report didn’t say why: {:?}", shown(&question));
            }
            let words = shown(&question).join("\n");
            assert!(!words.contains(&store.display().to_string()), "the report shows Mail's own folder: {words}");
            press(&question, "OK");
            let (quitting, leaving, composers) = ask(w, |v, _| (v.quitting.is_some(), v.leaving, v.composers.iter().filter(|(_, c)| c.is_open()).count()));
            assert!(!quitting && !leaving, "Mail still quits after its drafts couldn’t be kept");
            assert_eq!(composers, 2, "a composer whose draft wasn’t kept closed");
        }
        _ => unreachable!(),
    }
}

/// A composer sending its message or saving its draft when Quit asks is
/// never listed, and the act waits for it. A send that fails then ends
/// the act as Cancel would: the question closes, the other two composers
/// stay with their changes, that composer comes forward to say why, and
/// Mail stays. Before, the question stayed up as if nothing had happened.
/// It says nothing of closing once sent while the question is up. A save
/// that goes through is waited for before Don’t Save closes the rest;
/// what was typed into it meanwhile is saved too, and Mail quits. Before,
/// Don’t Save closed the other two at once. A sole composer saving when
/// Quit asks, typed into before its save is done, is saved again and
/// closes, and Mail quits. Before, Quit found it changed since it was
/// counted, and ended with Mail open.
#[test]
fn a_send_or_save_under_way_is_waited_for() {
    let Some(case) = own_mail("a_send_or_save_under_way_is_waited_for", &["send-fails", "saved-meanwhile", "sole-saving-edited"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let questions = crate::save_all::tests_seam::hear();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    ask(w, |v, cx| {
        v.accounts = olo_mail::demo::accounts();
        let mut opening = composer::Opening::new(&v.accounts, 0, "crew@example.org");
        opening.subject = "Ferry times".into();
        opening.text = "The first ferry leaves at seven.".into();
        opening.unsaved = Some(String::new());
        v.open_composer(opening, cx);
    });
    let sole = case == "sole-saving-edited";
    if !sole {
        two_composers(w);
    }
    let all = composers(w);
    assert_eq!(all.len(), if sole { 1 } else { 3 });
    let (entered, release) = hold_work();
    let command = if case == "send-fails" { "send" } else { "save-draft" };
    all[0].update(move |c, cx| assert!(olo_kit::View::command(c, command, cx), "the composer took no {command}"));
    entered.recv_timeout(HANG_GUARD).expect("the composer's work never started");
    assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
    let store = olo_mail::store::Store::at(olo_mail::store::root());
    let deadline = Instant::now() + HANG_GUARD;
    if sole {
        // (Counted already: Mail told it to count as it took the Quit.)
        all[0].update(|c, cx| c.type_in_message(" Bring a coat.", cx));
        release.send(()).unwrap();
        while !ask(w, |v, _| v.leaving) && !crate::quit_requested_for_tests() {
            assert!(Instant::now() < deadline, "Mail didn’t quit once the composer was saved");
        }
        let drafts = store.drafts();
        assert_eq!(drafts.iter().map(|d| d.text.as_str()).collect::<Vec<_>>(), ["The first ferry leaves at seven. Bring a coat."], "what was typed during the save wasn’t saved");
        return;
    }
    let question = questions.recv_timeout(HANG_GUARD).expect("Mail asked no question");
    assert!(shows(&question, "Save 2 messages as drafts before quitting?"), "the busy composer was listed: {:?}", shown(&question));
    match case.as_str() {
        "send-fails" => {
            assert!(!shows(&all[0], "It closes once it’s sent."), "the composer said it closes once sent while the question was up");
            let raised = activations(&all[0]);
            release.send(()).unwrap();
            while question.is_open() {
                assert!(Instant::now() < deadline, "the question stayed up after the send failed");
            }
            let (quitting, leaving) = ask(w, |v, _| (v.quitting.is_some(), v.leaving));
            assert!(!quitting && !leaving && !crate::resident::quit_pending(), "Mail still quits after the send failed");
            assert!(all.iter().all(still_open), "a composer closed");
            assert!(store.drafts().is_empty(), "a draft was saved after the act ended");
            assert!(activations(&all[0]) > raised, "the composer whose send failed didn’t come forward");
        }
        "saved-meanwhile" => {
            all[0].update(|c, cx| c.type_in_message(" Bring a coat.", cx));
            press(&question, "Don’t Save");
            // (Mail has taken the answer: what it asked of the composers
            // reached them first.)
            ask(w, |_, _| ());
            assert!(all.iter().all(still_open), "Don’t Save closed a composer before the save under way was done");
            release.send(()).unwrap();
            while !ask(w, |v, _| v.leaving) && !crate::quit_requested_for_tests() {
                assert!(Instant::now() < deadline, "Mail didn’t quit once the save was done");
            }
            let drafts = store.drafts();
            assert_eq!(drafts.iter().map(|d| d.subject.as_str()).collect::<Vec<_>>(), ["Ferry times"], "Don’t Save kept a draft");
            assert_eq!(drafts[0].text, "The first ferry leaves at seven. Bring a coat.", "what was typed during the save wasn’t saved");
        }
        _ => unreachable!(),
    }
}

/// Send or Save Draft pressed in a composer after Log Out's Don’t Save
/// withdraws Mail's agreement as it is pressed (`send`, `save-draft`):
/// the composer's window is held until Mail answers, so it can't draw
/// first. Before, the withdrawal waited for the composer's next draw,
/// and a send that failed before then left the agreement standing.
#[test]
fn a_composer_sent_or_saved_after_dont_save_withdraws_at_once() {
    use olo_kit::SessionEndAnswer::{Agreed, Asking, Withdrew};
    let Some(case) = own_mail("a_composer_sent_or_saved_after_dont_save_withdraws_at_once", &["send", "save-draft"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let questions = crate::save_all::tests_seam::hear();
    let answers = crate::save_all::tests_seam::hear_answers();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    two_composers(w);
    let all = composers(w);
    assert_eq!(all.len(), 2);
    ask(w, |v, cx| v.session_event(olo_kit::SessionEndEvent::Ending { serial: 3, why: olo_kit::SessionEnd::LogOut }, cx));
    let question = questions.recv_timeout(HANG_GUARD).expect("Mail asked no question");
    assert!(shows(&question, "Save 2 messages as drafts before logging out?"), "{:?}", shown(&question));
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Asking));
    press(&question, "Don’t Save");
    assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed), "Mail didn't agree after Don’t Save");
    let command = if case == "send" { "send" } else { "save-draft" };
    let (tx, rx) = mpsc::channel();
    all[0].update(move |c, cx| {
        assert!(olo_kit::View::command(c, command, cx), "the composer took no {command}");
        let _ = tx.send(answers.recv_timeout(HANG_GUARD));
    });
    // (Sent within its hang guard, or the closure dropped unrun.)
    let answer = rx.recv().expect("the composer stopped answering");
    assert_eq!(answer, Ok(Withdrew), "{command} after Don’t Save left Mail's agreement standing until the composer drew");
}

/// A composer's Close asks again when the message changed while its
/// question was up, a slow attachment landing meanwhile: Don’t Save
/// then keeps the window open with the attachment, and asks about the
/// message as it is now. Before, Don’t Save closed the composer, and
/// the attachment that came after the question went with it, unasked.
#[test]
fn close_asks_again_when_an_attachment_lands_during_its_question() {
    let Some(_) = own_mail("close_asks_again_when_an_attachment_lands_during_its_question", &["close"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    two_composers(&window);
    let composer = composers(&window).remove(0);
    let question_up = |composer: &WindowHandle<composer::Composer>| {
        let (tx, rx) = mpsc::channel();
        composer.update(move |c, cx| {
            let _ = tx.send(c.question_up(cx));
        });
        rx.recv_timeout(HANG_GUARD).expect("the composer stopped answering")
    };
    composer.update(|c, cx| {
        assert!(olo_kit::View::command(c, "close", cx), "the composer took no Close");
    });
    let question = question_up(&composer).expect("Close asked nothing");
    let attachments = crate::test_dir::new("mail-attachment-");
    let attachment = attachments.path().join("Tide tables.pdf");
    std::fs::write(&attachment, b"%PDF-1.7").unwrap();
    composer.messenger().send(composer::Said::Attach(vec![attachment]));
    press(&question, "Don’t Save");
    // (The question is a window on the composer's own looper, so its
    // handle can't say it has gone: the composer says which it has.)
    let deadline = Instant::now() + HANG_GUARD;
    let again = loop {
        assert!(still_open(&composer), "Don’t Save closed the composer with an attachment added after it asked");
        match question_up(&composer) {
            Some(again) if again.id() != question.id() => break again,
            _ => {
                assert!(Instant::now() < deadline, "Close didn't ask again about the message as it is now");
                std::thread::yield_now();
            }
        }
    };
    assert!(shows(&again, "Don’t Save"), "{:?}", shown(&again));
}

/// Quit while Close All's question is up brings that question forward
/// and does nothing more: Mail isn't left quitting once Close All is
/// done. Before, Mail stayed marked as quitting with its window open,
/// and refused to compose.
#[test]
fn quit_during_close_all_brings_its_question_forward() {
    let Some(_) = own_mail("quit_during_close_all_brings_its_question_forward", &["close-all"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let questions = crate::save_all::tests_seam::hear();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    two_composers(w);
    let ids: Vec<olo_kit::WindowId> = composers(w).iter().map(|c| c.id()).collect();
    w.messenger().send(Msg::CloseAll(ids));
    let question = questions.recv_timeout(HANG_GUARD).expect("Mail asked no question");
    assert!(shows(&question, "Save 2 messages as drafts before closing?"), "{:?}", shown(&question));
    let raised = activations(&question);
    assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
    let (quitting, pending) = ask(w, |v, _| (v.quitting.is_some(), crate::resident::quit_pending()));
    assert!(!quitting && !pending, "Quit started beside Close All's question");
    assert!(activations(&question) > raised, "Quit didn’t bring Close All's question forward");
    press(&question, "Don’t Save");
    let deadline = Instant::now() + HANG_GUARD;
    while !composers(w).is_empty() {
        assert!(Instant::now() < deadline, "Close All didn’t close the composers");
    }
    let (quitting, leaving) = ask(w, |v, _| (v.quitting.is_some(), v.leaving));
    assert!(!quitting && !leaving && w.is_open(), "Mail was left quitting after Close All");
}

/// Close All with only a composer that is sending waits for the send,
/// and the composer says it closes once it's sent. When it has gone,
/// Close All has ended: a Quit after it quits Mail. Before, the composer
/// said nothing while Close All waited, and Close All never ended once
/// it had closed, so the Quit after it waited for ever.
#[test]
fn close_all_waits_for_a_sending_composer_then_ends() {
    let Some(_) = own_mail("close_all_waits_for_a_sending_composer_then_ends", &["sent"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    ask(w, |v, cx| {
        v.accounts = olo_mail::demo::accounts();
        let mut opening = composer::Opening::new(&v.accounts, 0, "crew@example.org");
        opening.subject = "Ferry times".into();
        opening.text = "The first ferry leaves at seven.".into();
        opening.unsaved = Some(String::new());
        v.open_composer(opening, cx);
    });
    let all = composers(w);
    let (entered, release) = hold_work();
    all[0].update(|c, cx| assert!(olo_kit::View::command(c, "send", cx), "the composer took no send"));
    entered.recv_timeout(HANG_GUARD).expect("the send never started");
    w.messenger().send(Msg::CloseAll(vec![all[0].id()]));
    let deadline = Instant::now() + HANG_GUARD;
    while !shows(&all[0], "It closes once it’s sent.") {
        assert!(Instant::now() < deadline, "the composer didn’t say it closes once sent: {:?}", shown(&all[0]));
    }
    // (As the server takes the message.)
    all[0].messenger().send(composer::Said::Sent(Ok(None)));
    release.send(()).unwrap();
    // (The stand-in's own send has ended too, as a real one would have.)
    while !composers(w).is_empty() || composer::SENDING.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        assert!(Instant::now() < deadline, "the composer didn’t close once sent");
    }
    assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
    while !ask(w, |v, _| v.leaving) && !crate::quit_requested_for_tests() {
        assert!(Instant::now() < deadline, "Mail didn’t quit: Close All never ended");
    }
}

/// A reply going out as Mail quits or closes with two composers changed
/// that fails gives up the act: the question about the composers goes,
/// both stay open, Mail stays and says why, and the next Quit
/// asks again. Before, the act and its question stayed up for a quit
/// already cancelled, and a second Quit brought that question forward and
/// cancelled itself.
#[test]
fn a_failed_reply_gives_up_the_act_and_its_question() {
    let Some(case) = own_mail("a_failed_reply_gives_up_the_act_and_its_question", &["quit", "close"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let questions = crate::save_all::tests_seam::hear();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    two_composers(w);
    let quitting = case == "quit";
    assert!(
        ask(w, move |v, cx| {
            v.replying.insert(7);
            v.command(if quitting { "quit" } else { "close" }, cx)
        }),
        "Mail took no {case}"
    );
    let question = questions.recv_timeout(HANG_GUARD).expect("Mail asked no question");
    w.messenger().send(Msg::Proposed(7, Err("the server said no".into())));
    let (act_on, left, said) = ask(w, |v, _| (v.save_all.act_on(), v.quitting.is_some() || v.closing || v.leaving, v.notice.as_ref().map(|(said, _)| said.clone())));
    assert!(!act_on, "the act went on after the reply failed");
    assert!(!left, "Mail still leaves after the reply failed");
    let why = if quitting { "Mail didn’t quit: a reply wasn’t sent (its card says why)." } else { "Mail didn’t close: a reply wasn’t sent (its card says why)." };
    assert_eq!(said.as_deref(), Some(why));
    let deadline = Instant::now() + HANG_GUARD;
    while question.is_open() {
        assert!(Instant::now() < deadline, "the question stayed up after the reply failed");
    }
    let open = composers(w);
    assert_eq!(open.len(), 2, "a composer closed");
    assert!(open.iter().all(still_open));
    assert!(ask(w, |v, cx| v.command("quit", cx)), "Mail took no Quit");
    let again = questions.recv_timeout(HANG_GUARD).expect("the next Quit asked nothing");
    assert!(shows(&again, "Save 2 messages as drafts before quitting?"), "{:?}", shown(&again));
    press(&again, "Cancel");
}

/// A conversation from an account set up here, and an assistant's reply
/// to it waiting on its card (number 7).
fn with_reply(window: &WindowHandle<Mail>) {
    // (After Mail's first read of its store, which would put its own
    // conversations in place of these.)
    olo_kit::lint::until_drawn(window, "Mail's first read of its store", |v, _| !v.loading);
    ask(window, |v, _| {
        let account = Account { provider: Provider::Imap, address: "kim@example.invalid".into() };
        let reach = "mail.example.invalid:993:Tls:kim:0000000000000001";
        let folder = olo_mail::Folder { name: "INBOX".into(), validity: 1, role: Role::Inbox, ..Default::default() };
        let letter = olo_mail::Summary { uid: 1, id: "garden@example.invalid".into(), subject: "Garden".into(), ..Default::default() };
        let kept = olo_mail::store::Kept { account, folders: vec![(folder, vec![letter])], reach: Some(reach.into()) };
        v.loading = false;
        v.book = Arc::new(Book::new(vec![kept], &[], now()));
        v.accounts = vec![v.book.accounts[0].account.clone()];
        v.reaches.insert(v.accounts[0].id(), Some(reach.into()));
        let r = assistant::Replying {
            text: "Thursday suits me.".into(),
            all: false,
            letter: v.book.letters[0].key.clone(),
            account: v.accounts[0].id(),
            folder: "INBOX".into(),
            validity: 1,
            uid: 1,
            to: Vec::new(),
            cc: Vec::new(),
            subject: "Re: Garden".into(),
            from_named: "kim@example.invalid".into(),
            reach: Some(reach.into()),
        };
        let card = assistant::Proposal {
            id: 7,
            thread: v.book.threads[0].key.clone(),
            origin: assistant::origin(&v.book, 0),
            kind: assistant::Kind::Reply(Box::new(r)),
            state: assistant::State::Waiting,
            about: String::new(),
            said: String::new(),
            retry: false,
            undo: None,
        };
        v.turns.push(assistant::Turn { proposals: vec![card], ..Default::default() });
    });
}

#[test]
fn an_interrupted_reply_never_promises_it_was_not_sent() {
    let Some(_) = own_mail("an_interrupted_reply_never_promises_it_was_not_sent", &["uncertain"]) else { return };
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    with_reply(&window);
    let reply = crate::save_all::tests_seam::hold_reply();
    ask(&window, |v, cx| v.approve(7, cx));
    reply.started.recv_timeout(HANG_GUARD).unwrap();
    ask(&window, |v, cx| v.quit(cx));
    reply.result.send(Err(format!("{}: check Sent", olo_mail::smtp::MAYBE_SENT))).unwrap();
    reply.told.recv_timeout(HANG_GUARD).unwrap();
    let (retry, card, notice) = ask(&window, |v, _| {
        let p = v.proposal(7).unwrap();
        (p.retry, p.state.clone(), v.notice.as_ref().map(|(said, _)| said.clone()))
    });
    drop(reply.end);
    assert!(!retry);
    let assistant::State::Failed(card) = card else { panic!("Mail never reported the interrupted send") };
    assert!(card.contains("may have been sent") && !card.contains("wasn’t sent"), "{card}");
    assert!(!notice.is_some_and(|n| n.contains("wasn’t sent")));
}

/// Log Out while an approved reply is being sent: Mail answers nothing
/// until the reply has gone, and then agrees as it is told the reply went
/// (`sent`); a reply that fails refuses (`failed`), also while a
/// composer's question is up (`failed-asking`). A composer opened while
/// Mail waits to agree is asked about (`composer-opened`), and a reply
/// approved after Mail agreed withdraws the agreement, and its failure
/// before Mail is asked again refuses (`approved-after-agreeing`), as
/// it does when a composer withdrew it first (`composer-then-reply`).
/// Before, Mail agreed at once and the session ended part way through
/// the send; then the reply's end came before its worker let go and Mail
/// never agreed; a failure with the question up was agreed past; the
/// composer and the reply approved late were never asked about; and a
/// reply that failed between Mail's turns was forgotten, Mail agreeing
/// when asked again, and only a reply's own withdrawal was remembered.
#[test]
fn log_out_waits_for_a_reply_being_sent() {
    use olo_kit::SessionEndAnswer::{Agreed, Asking, Refused, Withdrew};
    let Some(case) = own_mail("log_out_waits_for_a_reply_being_sent", &["sent", "failed", "failed-asking", "composer-opened", "approved-after-agreeing", "composer-then-reply"]) else { return };
    let answers = crate::save_all::tests_seam::hear_answers();
    let window = olo_kit::open_window(WindowOptions::new("Mail", 1180.0, 740.0), Mail::new);
    let w = &window;
    with_reply(w);
    let log_out = |w: &WindowHandle<Mail>| ask(w, |v, cx| v.session_event(olo_kit::SessionEndEvent::Ending { serial: 3, why: olo_kit::SessionEnd::LogOut }, cx));
    let composer = |w: &WindowHandle<Mail>| {
        ask(w, |v, cx| {
            let mut opening = composer::Opening::new(&v.accounts, 0, "crew@example.org");
            opening.subject = "Harbour plans".into();
            opening.text = "Meet at the pier at nine.".into();
            opening.unsaved = Some(String::new());
            v.open_composer(opening, cx);
        })
    };
    let reply = crate::save_all::tests_seam::hold_reply();
    if case == "composer-then-reply" {
        log_out(w);
        assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed), "Mail didn't agree with nothing to wait for");
        // A blank composer opened withdraws the agreement; the reply
        // approved after it has nothing more to withdraw, and fails.
        ask(w, |v, cx| v.open_composer(composer::Opening::new(&v.accounts, 0, ""), cx));
        assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Withdrew), "a composer opened after Mail agreed left the agreement standing");
        ask(w, |v, cx| v.approve(7, cx));
        reply.started.recv_timeout(HANG_GUARD).expect("the reply was never sent");
        reply.result.send(Err("the server said no".to_owned())).unwrap();
        reply.told.recv_timeout(HANG_GUARD).expect("the reply's worker never told Mail");
        ask(w, |_, _| ());
        assert!(answers.try_recv().is_err(), "Mail answered an act that wasn't asking it");
        log_out(w);
        assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Refused), "Mail agreed to log out though a reply approved after it withdrew failed");
        drop(reply.end);
        return;
    }
    if case == "approved-after-agreeing" {
        log_out(w);
        assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Agreed), "Mail didn't agree with nothing to wait for");
        ask(w, |v, cx| v.approve(7, cx));
        assert_eq!(answers.try_recv(), Ok(Withdrew), "a reply approved after Mail agreed left the agreement standing");
        // It fails before Log Out asks Mail again: asked, Mail refuses.
        reply.started.recv_timeout(HANG_GUARD).expect("the reply was never sent");
        reply.result.send(Err("the server said no".to_owned())).unwrap();
        reply.told.recv_timeout(HANG_GUARD).expect("the reply's worker never told Mail");
        ask(w, |_, _| ());
        assert!(answers.try_recv().is_err(), "Mail answered an act that wasn't asking it");
        log_out(w);
        assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Refused), "Mail agreed to log out though the reply it withdrew for failed");
        drop(reply.end);
        return;
    }
    ask(w, |v, cx| v.approve(7, cx));
    reply.started.recv_timeout(HANG_GUARD).expect("the reply was never sent");
    if case == "failed-asking" {
        composer(w);
    }
    log_out(w);
    if case == "failed-asking" {
        assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Asking), "the composer's question never came");
    }
    // (Anything Mail answered by now came before the reply's end.)
    ask(w, |_, _| ());
    assert!(answers.try_recv().is_err(), "Mail answered while its reply was being sent");
    if case == "composer-opened" {
        composer(w);
        assert_eq!(answers.recv_timeout(HANG_GUARD), Ok(Asking), "a composer opened while Mail waited to agree was never asked about");
        return;
    }
    let (result, answer) = if case == "sent" { (Ok("Sent".to_owned()), Agreed) } else { (Err("the server said no".to_owned()), Refused) };
    reply.result.send(result).unwrap();
    // (Mail told, and the worker still there.)
    reply.told.recv_timeout(HANG_GUARD).expect("the reply's worker never told Mail");
    ask(w, |_, _| ());
    assert_eq!(answers.try_recv(), Ok(answer), "Mail didn't answer as the reply's end was told");
    // (Its worker may end now.)
    drop(reply.end);
}
