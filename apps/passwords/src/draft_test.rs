//! What is typed in an editor, while a browser, `op`, a sync, an Undo or
//! its own Save changes the item under it: with a store of the test's own.
use std::{os::unix::net::UnixStream, sync::mpsc};

use olo_keychain::read_reply;
use olo_kit::{Modifiers, MouseButton, TextInputEvent, WindowCx, WindowHandle, clipboard, lint, menu::MenuItem, point, px};
use olo_kit_base::commands::UiNode;
use onepassword::{AutofillBehavior, ItemField, ItemSection, Website};

use super::*;
use crate::{
    edit::{EditSite, merged},
    secret_test::given_away,
    test_app::{button, click, click_everywhere, drawn, everywhere, item, middle, named, node, nodes, press, start_own, start_under_password, unlock},
};

type Main = WindowHandle<view::MainView>;

/// Waits until the app is as `is` says.
fn until(main: &Main, what: &str, is: impl Fn(&Passwords) -> bool + Send + 'static) {
    lint::until_drawn(main, what, move |_, _| is(&app()));
}

/// A browser saves a login: a new one, or `password` in the one it filled
/// in. (The store has its request before anything asked of it after this. One
/// whose socket has gone is dropped.)
fn browser_saves(a: &mut Passwords, title: &str, password: &str, of: Option<&str>) -> UnixStream {
    let replace = of.map(|id| (a.overview(id).unwrap().vault_id.clone(), id.to_owned()));
    let request = Request::Save { url: format!("https://{title}.example"), title: title.into(), username: "sam".into(), password: password.into(), replace };
    let (ask, socket) = Incoming::local(request, "sam".into(), std::process::id() as i32).unwrap();
    socket.set_read_timeout(Some(lint::DRAWN_GUARD)).unwrap();
    a.keychain(ask);
    socket
}

/// The id of a login a browser has saved.
fn new_login(main: &Main, title: &'static str, password: &str) -> String {
    let socket = browser_saves(&mut app(), title, password, None);
    assert!(matches!(read_reply(&socket), Some(Response::Saved { .. })), "{title} wasn't saved");
    let there = move |a: &Passwords| a.items.iter().find(|i| i.title == title && a.details.contains_key(&i.id)).map(|i| i.id.clone());
    until(main, title, move |a| there(a).is_some());
    there(&app()).unwrap()
}

/// `change` made to the item's draft, in an editor opened on it.
fn edit(a: &mut Passwords, id: &str, change: impl FnOnce(&mut Editor)) {
    a.select(Some(id.to_owned()));
    a.edit_selected();
    draft(a, change);
}

fn draft(a: &mut Passwords, change: impl FnOnce(&mut Editor)) {
    a.editor.as_mut().expect("an editor open").change(change);
    a.rebuild_form();
}

fn set_password(e: &mut Editor, password: &str) {
    e.fields.iter_mut().find(|f| f.id == "password").unwrap().value = password.into();
}

/// The item saved with `change` by something else (`op`, a sync), from what
/// it is now.
fn elsewhere(a: &Passwords, id: &str, change: impl FnOnce(&mut Item)) {
    let base = a.details[id].clone();
    let mut item = base.clone();
    change(&mut item);
    a.store.send(Job::Put { base: Box::new(base), item: Box::new(item), editor: None, tag: None });
}

/// The store, doing what the app asks of it only when told to.
struct Held {
    worker: mpsc::Sender<(u64, Job)>,
    asked: mpsc::Receiver<(u64, Job)>,
}

impl Held {
    fn new() -> Held {
        let (tx, asked) = mpsc::channel();
        Held { worker: app().store.hold(tx), asked }
    }

    /// It does what was asked so far, and `is` comes of it.
    fn go_on(&self, main: &Main, what: &str, is: impl Fn(&Passwords) -> bool + Send + 'static) {
        self.asked.try_iter().for_each(|job| self.worker.send(job).unwrap());
        until(main, what, is);
    }

    /// Nothing waits any more.
    fn let_go(self) {
        let mut a = app();
        self.asked.try_iter().for_each(|job| self.worker.send(job).unwrap());
        a.store.hold(self.worker);
    }

    /// What was asked so far isn't done.
    fn refuses(&self) {
        let mut a = app();
        for (_, job) in self.asked.try_iter() {
            if let Job::Put { editor: Some(editor), .. } | Job::Create { editor: Some((editor, _)), .. } = job {
                a.apply_reply(Reply::NotSaved { editor, message: "The disk is full.".into() });
            }
        }
    }

    /// The Save asked for isn't done: the item was saved with `change` by
    /// something the app hasn't heard of.
    fn sends_back(&self, change: impl FnOnce(&mut Item)) {
        let mut a = app();
        let Some((_, Job::Put { base, editor: Some(editor), .. })) = self.asked.try_iter().last() else { panic!("no Save was asked for") };
        let mut now = base;
        change(&mut now);
        a.apply_reply(Reply::Stale { editor, now: Some(now) });
    }

    /// The item saved with `change` by something else, ahead of what waits.
    fn elsewhere(&self, main: &Main, id: &str, change: impl FnOnce(&mut Item)) {
        let (of, fields) = (id.to_owned(), self.put(id, change, 0).fields);
        // (In the form too: typed before that, it is typed over what was there.)
        let drawn = |a: &Passwords| a.editor.as_ref().is_none_or(|e| e.shown.is_none());
        until(main, "what was saved elsewhere", move |a| drawn(a) && a.details[&of].fields.iter().map(|f| (&f.id, f.field_type, &f.value)).eq(fields.iter().map(|f| (&f.id, f.field_type, &f.value))));
    }

    /// The same, and the app isn't told. (The worker answers only what is of
    /// the generation the app is at.)
    fn unheard(&self, id: &str, change: impl FnOnce(&mut Item)) {
        self.put(id, change, 1);
    }

    fn put(&self, id: &str, change: impl FnOnce(&mut Item), ahead: u64) -> Item {
        let a = app();
        let base = a.details[id].clone();
        let mut item = base.clone();
        change(&mut item);
        self.worker.send((a.store.generation + ahead, Job::Put { base: Box::new(base), item: Box::new(item.clone()), editor: None, tag: None })).unwrap();
        item
    }
}

/// The label an agent reads, by what it begins with.
fn said(main: &Main, text: &'static str) -> Vec<UiNode> {
    nodes(main, move |n| n.role == "Label" && [&n.name, &n.value].into_iter().flatten().any(|t| t.starts_with(text)))
}

fn press_button(main: &Main, name: &'static str) {
    click(main, &node(main, name, named("Button", name)));
}

/// The item heard of as `change` has made it elsewhere, and `act` in the same
/// turn of the window's: before the form is drawn with it.
fn meanwhile(main: &Main, id: &str, change: impl FnOnce(&mut Item), act: impl FnOnce(&mut WindowCx) + Send + 'static) {
    let mut now = app().details[id].clone();
    change(&mut now);
    drawn(main, move |cx| {
        app().apply_reply(Reply::Saved { item: Box::new(now), created: false, state: ItemState::Active, editor: None, tag: None });
        act(cx);
    });
    drawn(main, |_| ());
}

fn field_of<'a>(item: &'a mut Item, id: &str) -> &'a mut ItemField {
    item.fields.iter_mut().find(|f| f.id == id).unwrap()
}

fn draft_password(e: &Editor) -> String {
    e.fields.iter().find(|f| f.id == "password").unwrap().value.clone()
}

/// The editor's field `id`: its type and value, and whether it is shown.
fn draft_field(id: &str) -> Option<(ItemFieldType, String, bool)> {
    app().editor.as_ref().expect("an editor open").fields.iter().find(|f| f.id == id).map(|f| (f.kind, f.value.clone(), f.reveal))
}

fn status(a: &Passwords) -> String {
    a.status.text().map(|t| t.to_string()).unwrap_or_default()
}

/// The item's password and notes, as the store last said it has them.
fn stored(a: &Passwords, id: &str) -> (String, String) {
    let item = &a.details[id];
    (item.field("password").unwrap().value.clone(), item.notes.clone())
}

#[test]
fn a_german_window_names_the_fields_that_could_not_be_copied() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let id = new_login(&main, "Login", "first");
    olo_kit::words::set("de");
    clipboard::headless_refuse(true);
    let failures = ["username", "password", "reference", "website"].map(|kind| {
        {
            let mut a = app();
            a.status.clear();
            if kind == "website" {
                a.copy_field(&id, "url:https://sample.example");
            } else {
                a.command(&format!("copy:{kind}"));
            }
        }
        until(&main, "the refused copy", |a| !status(a).is_empty());
        status(&app())
    });
    clipboard::headless_refuse(false);
    assert_eq!(failures, ["Benutzername", "Passwort", "Referenz", "Website"].map(|noun| format!("„{noun}“ konnte nicht kopiert werden: eine andere App wurde verwendet.")));
}

#[test]
fn a_german_window_explains_a_refused_save_and_names_an_untitled_login() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 750]) else { return };
    olo_kit::words::set("de");
    let (tags, date) = {
        let mut a = app();
        a.command("new:Login");
        draft(&mut a, |e| e.tags = "Café".into());
        a.save_editor();
        let tags = a.editor.as_ref().unwrap().error.clone().unwrap();
        a.add_edit_field(ItemFieldType::Date, None);
        draft(&mut a, |e| {
            e.tags = "Work".into();
            let date = e.fields.iter_mut().find(|f| f.kind == ItemFieldType::Date).unwrap();
            date.label = "Expires On".into();
            date.value = "tomorrow".into();
        });
        a.save_editor();
        let date = a.editor.as_ref().unwrap().error.clone().unwrap();
        draft(&mut a, |e| e.fields.iter_mut().find(|f| f.kind == ItemFieldType::Date).unwrap().value = "2029-08-31".into());
        a.save_editor();
        (tags, date)
    };
    until(&main, "the login saved", |a| a.editor.is_none() && a.items.len() == 1 && a.details.contains_key(&a.items[0].id));
    let a = app();
    let saved = &a.details[&a.items[0].id];
    assert_eq!(saved.tags, ["Work"]);
    assert!(saved.fields.iter().any(|f| f.title == "Expires On" && f.value == "2029-08-31"));
    assert_eq!(
        [tags.as_str(), date.as_str(), &saved.title],
        ["1Password erlaubt in Schlagwörtern keine Akzente oder Emoji.", "Geben Sie für „Expires On“ ein Datum ein, zum Beispiel 2029-08-31.", "Anmeldung (ohne Titel)",]
    );
    let id = saved.id.clone();
    drop(a);

    // Once saved, the title belongs to the login. Changing the
    // language and saving another field must keep the original title.
    olo_kit::words::set("en");
    {
        let mut a = app();
        edit(&mut a, &id, |e| e.notes = "Later".into());
        a.save_editor();
    }
    until(&main, "the note saved in English", |a| a.editor.is_none());
    let a = app();
    assert_eq!(a.details[&id].notes, "Later");
    assert_eq!(a.details[&id].title, "Anmeldung (ohne Titel)");
}

#[test]
fn saving_and_sync_results_use_the_language_of_the_window() {
    const NAME: &str = "draft_test::saving_and_sync_results_use_the_language_of_the_window";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    let held = Held::new();
    olo_kit::words::set("de");
    {
        let mut a = app();
        edit(&mut a, &id, |e| e.notes = "kept".into());
        a.save_editor();
    }
    assert_eq!(status(&app()), "Wird gesichert …");
    held.go_on(&main, "it saved", |a| a.editor.is_none());
    assert_eq!(status(&app()), "„bank“ gesichert.");
    let problems = vec![sync::Problem::error("work", None, "offline")];
    {
        let mut a = app();
        a.apply_reply(Reply::Sync(SyncState::Done { at: chrono::Utc::now(), received: 0, sent: 0, problems, pending: 2 }));
        a.changed();
    }
    let result = said(&main, "Synchronisiert · gerade eben · 2 zu senden · 1 Problem");
    assert_eq!(result.len(), 1, "the status bar didn't say when it synced and what failed");
}

/// (Fault: Save wrote the item as it was when its editor opened over what a
/// browser, `op` or a sync had saved in it since, and so did Undo after it:
/// a password changed on a site was lost.)
#[test]
fn a_save_and_its_undo_keep_what_was_saved_elsewhere_since_the_editor_opened() {
    const NAME: &str = "draft_test::a_save_and_its_undo_keep_what_was_saved_elsewhere_since_the_editor_opened";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    // With the browser's change heard of before Save, and with both on
    // their way at once.
    for (password, heard) in [("second", true), ("third", false)] {
        let mut a = app();
        edit(&mut a, &id, |e| e.notes = "Ask for Kim.".into());
        let socket = browser_saves(&mut a, "bank", password, Some(&id));
        if heard {
            drop(a);
            assert!(read_reply(&socket).is_some());
            let of = id.clone();
            until(&main, "the browser's password", move |a| stored(a, &of).0 == password);
            a = app();
        }
        a.save_editor();
        drop(a);
        let of = id.clone();
        until(&main, "the notes saved", move |a| a.editor.is_none() && stored(a, &of).1 == "Ask for Kim.");
        assert_eq!(stored(&app(), &id).0, password, "Save put the old password back (heard of the new one: {heard})");
        app().command("undo");
        let of = id.clone();
        until(&main, "the notes undone", move |a| stored(a, &of).1.is_empty());
        assert_eq!(stored(&app(), &id).0, password, "Undo put the old password back (heard of the new one: {heard})");
    }
}

/// (Fault: a password typed here and changed by a browser meanwhile: Save
/// overwrote the browser's, and nothing said so.)
#[test]
fn a_value_changed_on_both_sides_is_asked_about_before_either_is_lost() {
    const NAME: &str = "draft_test::a_value_changed_on_both_sides_is_asked_about_before_either_is_lost";
    let Some(main) = start_own(NAME, [420, 560]) else { return };
    let id = new_login(&main, "bank", "first");
    // Both on their way at once, with the list in front: nothing is written,
    // and the editor comes forward to ask, in the field.
    edit(&mut app(), &id, |e| set_password(e, "mine-1"));
    press_button(&main, "Back to the Items");
    let _socket = {
        let mut a = app();
        let socket = browser_saves(&mut a, "bank", "theirs-1", Some(&id));
        a.save_editor();
        socket
    };
    until(&main, "that it isn't saved", |a| status(a) == "Not saved: choose which “password” to keep.");
    node(&main, "the password's question", named("Button", "Keep Mine"));
    assert_eq!(stored(&app(), &id).0, "theirs-1", "Save wrote over the browser's password");
    node(&main, "the keyboard in the password's field", |n| n.role == "PasswordInput" && n.name.as_deref() == Some("Password") && n.focused);
    // Agents read bullets for the one saved, shown or not.
    let bullets = format!("Changed elsewhere to “{}”.", olo_kit::agent::MASKED);
    for shown in [false, true] {
        if shown {
            press_button(&main, "Show");
            node(&main, "Hide", named("Button", "Hide"));
        }
        let read: Vec<_> = said(&main, "Changed elsewhere").into_iter().map(|n| (n.name, n.value)).collect();
        assert_eq!(read, [(Some("password".to_owned()), Some(bullets.clone()))], "shown: {shown}");
        assert_eq!(given_away(&main, &["theirs-1", "mine-1", "first"]), [] as [String; 0], "shown: {shown}");
    }
    // Save asks again; the answer lets it save, and Undo goes back to the
    // browser's, not to the one the editor opened on.
    app().save_editor();
    press_button(&main, "Keep Mine");
    assert!(said(&main, "Changed elsewhere").is_empty(), "Keep Mine leaves the question there");
    assert_eq!(stored(&app(), &id).0, "theirs-1", "Save wrote with a question open");
    app().save_editor();
    let of = id.clone();
    until(&main, "the password kept", move |a| a.editor.is_none() && stored(a, &of).0 == "mine-1");
    app().command("undo");
    let of = id.clone();
    until(&main, "the password before it", move |a| stored(a, &of).0 == "theirs-1");

    // Heard of while the editor is open: said at once, and the title, the
    // password and the notes are each asked about, the title first.
    edit(&mut app(), &id, |e| {
        (e.title, e.notes) = ("Mine".into(), "typed".into());
        set_password(e, "mine-2");
    });
    elsewhere(&app(), &id, |i| {
        (i.title, i.notes) = ("Theirs".into(), "saved".into());
        i.fields.iter_mut().find(|f| f.id == "password").unwrap().value = "theirs-2".into();
    });
    until(&main, "three questions", |a| a.editor.as_ref().is_some_and(|e| e.clashes.len() == 3) && status(a) == "“Theirs” was changed elsewhere. Your edits are kept.");
    // Save scrolls to the first one there is, so its button is there to
    // press.
    for (left, name, answer) in [(2, "Title", "Use Saved"), (1, "password", "Use Saved"), (0, "Notes", "Keep Both")] {
        {
            let mut a = app();
            a.save_editor();
            assert_eq!(status(&a), format!("Not saved: choose which “{name}” to keep."));
        }
        press_button(&main, answer);
        until(&main, name, move |a| a.editor.as_ref().unwrap().clashes.len() == left);
        assert_eq!(status(&app()), "", "answered, {name} is still said to be in Save's way");
    }
    app().save_editor();
    let of = id.clone();
    until(&main, "what was chosen", move |a| a.editor.is_none() && stored(a, &of) == ("theirs-2".into(), "typed\n\nsaved".into()));
    assert_eq!(app().details[&id].title, "Theirs");
}

/// (Fault: whatever changed the draft but typing made its form again, and
/// the field being typed in lost its caret, its undo and its place.)
#[test]
fn typing_goes_on_where_it_was_while_the_item_changes_elsewhere() {
    const NAME: &str = "draft_test::typing_goes_on_where_it_was_while_the_item_changes_elsewhere";
    let Some(main) = start_own(NAME, [420, 360]) else { return };
    let id = new_login(&main, "bank", "first");
    edit(&mut app(), &id, |e| e.title = "Mine".into());
    // The notes, at the end of the form, typed in with ⌘Z's way back.
    drawn(&main, |cx| cx.headless_wheel(point(px(210.0), px(200.0)), point(px(0.0), px(4000.0)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    drawn(&main, |_| ());
    let notes = || node(&main, "Notes", |n| n.role == "TextInput" && n.name.as_deref() == Some("Notes"));
    let at = middle(&notes());
    for down in [true, false] {
        button(&main, at, MouseButton::Left, down, Modifiers::default());
    }
    let insert = |text: &'static str| {
        drawn(&main, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
        drawn(&main, |_| ());
    };
    insert("typed ");
    let before = notes();
    elsewhere(&app(), &id, |i| {
        i.title = "Theirs".into();
        i.fields.iter_mut().find(|f| f.id == "password").unwrap().value = "second".into();
    });
    until(&main, "the title's question", |a| a.editor.as_ref().is_some_and(|e| !e.clashes.is_empty()));
    let after = notes();
    assert!(after.focused, "the field typed in has lost the keyboard");
    assert_eq!((after.x, after.y), (before.x, before.y), "the question above moved the field typed in");
    insert("more");
    assert_eq!(app().editor.as_ref().unwrap().notes, "typed more");
    press(&main, "ctrl-z");
    assert_ne!(app().editor.as_ref().unwrap().notes, "typed more", "the field has lost its undo");
    assert_eq!(app().editor.as_ref().unwrap().fields.iter().find(|f| f.id == "password").unwrap().value, "second");
}

/// (Fault: a Save's answer closed whichever editor was open by then, of the
/// same item or another, with what had been typed in it.)
#[test]
fn a_save_answered_late_closes_only_the_editor_it_was_pressed_in() {
    const NAME: &str = "draft_test::a_save_answered_late_closes_only_the_editor_it_was_pressed_in";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let (one, other) = (new_login(&main, "one", "first"), new_login(&main, "other", "first"));
    let notes = |id: &str, text: &'static str| {
        let id = id.to_owned();
        until(&main, text, move |a| stored(a, &id).1 == text);
    };
    let typed = || app().editor.as_ref().map(|e| (e.item_id().unwrap_or_default().to_owned(), e.notes.clone()));
    // Saved, cancelled, and another item edited before the answer.
    {
        let mut a = app();
        edit(&mut a, &one, |e| e.notes = "saved in one".into());
        a.save_editor();
        a.cancel_editor();
        edit(&mut a, &other, |e| e.notes = "typed in other".into());
    }
    notes(&one, "saved in one");
    assert_eq!(typed(), Some((other.clone(), "typed in other".into())), "the first item's Save took the second's editor");
    assert_eq!(app().selected.as_ref(), Some(&other));
    // Typed in after Save: it stays, and is saved by the next.
    {
        let mut a = app();
        a.save_editor();
        draft(&mut a, |e| e.notes = "typed after Save".into());
    }
    notes(&other, "typed in other");
    assert_eq!(typed(), Some((other.clone(), "typed after Save".into())), "Save took what was typed after it");
    // Pressed twice, it saves twice at most: what was typed between.
    {
        let mut a = app();
        a.save_editor();
        draft(&mut a, |e| e.notes = "typed between two".into());
        a.save_editor();
    }
    until(&main, "both saved", |a| a.editor.is_none());
    notes(&other, "typed between two");
    // A new item's, added twice in a hurry, is one item.
    {
        let mut a = app();
        a.command("new:Login");
        draft(&mut a, |e| e.title = "third".into());
        a.save_editor();
        a.save_editor();
    }
    until(&main, "the new item", |a| a.editor.is_none() && a.items.iter().any(|i| i.title == "third"));
    drop(new_login(&main, "last", "first"));
    assert_eq!(app().items.iter().filter(|i| i.title == "third").count(), 1);
}

/// (Faults: a second press of Save before the first was answered saved what
/// was typed after it as well, and so did a Save the store sent back, made
/// again by itself.)
#[test]
fn only_what_save_was_pressed_on_is_saved() {
    const NAME: &str = "draft_test::only_what_save_was_pressed_on_is_saved";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    {
        let mut a = app();
        edit(&mut a, &id, |e| e.notes = "one".into());
        a.save_editor();
        draft(&mut a, |e| e.notes = "two".into());
        a.save_editor();
        draft(&mut a, |e| e.notes = "three".into());
    }
    let of = id.clone();
    until(&main, "both Saves answered", move |a| !["", "one"].contains(&stored(a, &of).1.as_str()) && a.editor.as_ref().is_none_or(|e| e.saving.is_none()));
    // (Whatever that sent on is stored before this.)
    new_login(&main, "other", "first");
    assert_eq!(stored(&app(), &id).1, "two", "what was typed after Save was saved");
    assert!(app().editor.as_ref().is_some_and(|e| e.notes == "three" && e.changed()), "what was typed after Save is gone");
    // Sent back, as the password changed on both sides; by then the one
    // elsewhere is typed here too, so there is nothing to ask.
    {
        let mut a = app();
        draft(&mut a, |e| set_password(e, "mine"));
        elsewhere(&a, &id, |i| field_of(i, "password").value = "theirs".into());
        a.save_editor();
        draft(&mut a, |e| {
            set_password(e, "theirs");
            e.notes = "four".into();
        });
    }
    until(&main, "the Save sent back", |a| a.editor.as_ref().is_some_and(|e| e.saving.is_none()) && status(a) == "“bank” was changed elsewhere. Your edits are kept.");
    new_login(&main, "last", "first");
    assert_eq!(stored(&app(), &id), ("theirs".into(), "two".into()), "what was typed after a Save that was sent back was saved");
    app().save_editor();
    let of = id.clone();
    until(&main, "Save pressed again", move |a| a.editor.is_none() && stored(a, &of).1 == "four");
}

/// (Faults: going on right after Save asked whether to discard what was being
/// saved, and the question stayed once it was, to discard whatever was typed
/// next.)
#[test]
fn going_on_after_save_waits_for_it_and_asks_only_about_what_could_be_lost() {
    const NAME: &str = "draft_test::going_on_after_save_waits_for_it_and_asks_only_about_what_could_be_lost";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let [bank, one, two] = ["bank", "one", "two"].map(|title| new_login(&main, title, "first"));
    let held = Held::new();
    let to = |id: &str| app().select(Some(id.to_owned()));
    let save = |notes: &str| {
        let mut a = app();
        if a.editor.is_none() {
            a.select(Some(bank.clone()));
            a.edit_selected();
        }
        draft(&mut a, |e| e.notes = notes.into());
        a.save_editor();
    };
    let at = || {
        let a = app();
        (a.selected.clone().unwrap(), a.editor.is_some(), a.discarding.is_some())
    };
    let gone_to = |id: &str| (id.to_owned(), false, false);
    let stays = |asked: bool| (bank.clone(), true, asked);
    let asked = || everywhere(|n: &UiNode| n.name.as_deref() == Some("Keep Editing")).len();

    // Saved in time: the last place picked, and nothing is asked.
    save("1");
    to(&one);
    to(&two);
    assert_eq!((at(), status(&app()).as_str()), (stays(false), "Saving…"));
    held.go_on(&main, "it saved", |a| a.editor.is_none());
    assert_eq!((at(), status(&app()).as_str()), (gone_to(&two), "Saved “bank”."));
    // A new item that the list doesn't show leaves the list as it is.
    {
        let mut a = app();
        a.set_search("one".into(), true);
        a.command("new:Login");
        draft(&mut a, |e| e.title = "fresh".into());
        a.save_editor();
        a.select(Some(one.clone()));
    }
    held.go_on(&main, "the new one saved", |a| a.editor.is_none() && a.items.iter().any(|i| i.title == "fresh"));
    assert_eq!(at(), gone_to(&one));
    assert_eq!(app().search, "one");
    // Nor does one with a second Save to send, at either answer.
    let list = || {
        let a = app();
        (a.source.clone(), a.search.clone(), a.selected.clone().unwrap())
    };
    let vault = Source::Vault(app().details[&one].vault_id.clone());
    app().set_source(vault.clone());
    let as_it_was = (vault, "one".to_owned(), one.clone());
    let id_of = |title: &str| app().items.iter().find(|i| i.title == title).map(|i| i.id.clone()).unwrap();
    // A new item `title`, added, and changed after that.
    let add = |title: &'static str, again: bool| {
        app().command("new:Login");
        draft(&mut app(), |e| e.title = title.into());
        app().save_editor();
        draft(&mut app(), |e| e.notes = "more".into());
        if again {
            app().save_editor();
        }
        to(&one);
    };
    let added = |title: &'static str| held.go_on(&main, title, move |a| a.items.iter().any(|i| i.title == title));
    add("newer", true);
    added("newer");
    assert_eq!(list(), as_it_was, "after the first answer");
    held.go_on(&main, "the second Save", |a| a.editor.is_none());
    assert_eq!((list(), at()), (as_it_was.clone(), gone_to(&one)), "after the second");
    // Once the person stays after all, the list shows what they stay in: the
    // second Save fails, more was typed before its answer, or the question
    // about what was typed since is answered so.
    let stays_in = |title: &str| {
        assert_eq!((list(), at()), ((Source::All, String::new(), id_of(title)), (id_of(title), true, false)));
        let mut a = app();
        a.cancel_editor();
        a.select(Some(one.clone()));
        a.set_source(as_it_was.0.clone());
        a.set_search("one".into(), true);
    };
    add("failing", true);
    added("failing");
    assert_eq!(list(), as_it_was, "before the second Save fails");
    held.refuses();
    stays_in("failing");
    add("hidden", true);
    added("hidden");
    draft(&mut app(), |e| e.notes = "still more".into());
    held.go_on(&main, "the second Save", |a| a.editor.as_ref().is_some_and(|e| e.saving.is_none()));
    stays_in("hidden");
    add("asked", false);
    added("asked");
    assert_eq!(list(), as_it_was, "with the question up");
    press_question(&main, "enter");
    stays_in("asked");
    {
        let mut a = app();
        a.set_source(Source::All);
        a.set_search(String::new(), true);
    }
    // The item picked has another id by the time the Save is answered.
    let ids = [&one, &two].map(|id| (id.clone(), format!("1password-{id}")));
    save("renamed");
    to(&one);
    let rename = |back: bool| {
        for (here, there) in ids.clone() {
            let (old, new) = if back { (there, here) } else { (here, there) };
            app().apply_reply(Reply::Renamed { old, new });
        }
    };
    rename(false);
    held.go_on(&main, "it saved", |a| a.editor.is_none());
    assert_eq!(at(), gone_to(&ids[0].1), "the item picked, by the id it had");
    rename(true);

    // Not saved: they stay, and the place is forgotten.
    save("2");
    to(&one);
    held.refuses();
    assert_eq!(at(), stays(false));
    save("2");
    held.go_on(&main, "it saved after all", |a| a.editor.is_none());
    assert_eq!(at(), gone_to(&bank));

    // No answer when it is due: asked, until the answer comes.
    save("3");
    to(&one);
    let due = app().next_due().unwrap();
    assert!(due <= Instant::now() + Duration::from_secs(1), "nothing looks again in a second");
    app().tick_at(due);
    node_everywhere(&main, "Discard the changes to “bank”?");
    to(&two);
    held.go_on(&main, "it saved late", |a| a.editor.is_none());
    assert_eq!((at(), asked()), (gone_to(&two), 0));

    // Something typed since: asked at once, and the answer leaves it up; so
    // does typing it back.
    save("4");
    draft(&mut app(), |e| e.notes = "5".into());
    to(&one);
    node_everywhere(&main, "Discard the changes to “bank”?");
    let of = bank.clone();
    held.go_on(&main, "it saved", move |a| stored(a, &of).1 == "4");
    draft(&mut app(), |e| e.notes = "4".into());
    drawn(&main, |_| ());
    assert_eq!((at(), asked()), (stays(true), 1));
    press_question(&main, "enter");
    assert_eq!(at(), stays(false));
}

/// (Faults: an editor with a Save on its way closed as if nothing were in it:
/// the first value typed back after Save, and a second Save of it, were
/// dropped on the way to another item. The answer closed it over a key being
/// made. A value typed back while another came from elsewhere was taken for one
/// nobody had typed; and so was one put back after Save, with a second Save of
/// it, once something else had saved the item.)
#[test]
fn nothing_done_while_a_save_is_on_its_way_is_lost_with_its_answer() {
    const NAME: &str = "draft_test::nothing_done_while_a_save_is_on_its_way_is_lost_with_its_answer";
    const SITE: &str = "https://work.example";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let (id, other) = (new_login(&main, "bank", "first"), new_login(&main, "other", "first"));
    let held = Held::new();
    let save = |notes: &str| {
        let mut a = app();
        if a.editor.is_none() {
            edit(&mut a, &id, |_| ());
        }
        draft(&mut a, |e| e.notes = notes.into());
        a.save_editor();
    };
    // Typed back and saved again.
    save("one");
    save("");
    app().select(Some(other.clone()));
    assert!(app().editor.is_some(), "the editor closed with a second Save to send");
    held.go_on(&main, "the first Save", |a| a.editor.as_ref().is_some_and(|e| e.base.as_ref().unwrap().notes == "one"));
    held.go_on(&main, "the second", |a| a.editor.is_none());
    assert_eq!(stored(&app(), &id).1, "", "the second press of Save is gone");
    assert_eq!(app().selected.as_ref(), Some(&other));
    // Typed back, and not saved.
    save("one");
    draft(&mut app(), |e| e.notes.clear());
    app().select(Some(other.clone()));
    assert!(app().editor.is_some(), "the editor closed over what was typed back");
    node_everywhere(&main, "Discard the changes to “bank”?");
    press_question(&main, "enter");
    held.go_on(&main, "it saved", |a| a.editor.as_ref().is_none_or(|e| e.saving.is_none()));
    assert!(app().editor.as_ref().is_some_and(|e| e.notes.is_empty() && e.changed()), "what was typed back is gone");
    app().cancel_editor();
    // A key begun meanwhile.
    let (editor, field) = {
        let mut a = app();
        a.new_item(ItemCategory::SshKey);
        draft(&mut a, |e| e.title = "key".into());
        a.save_editor();
        let e = a.editor.as_mut().unwrap();
        let field = e.fields.iter().find(|f| f.kind == ItemFieldType::SshKey).unwrap().id.clone();
        e.key_busy.push(field.clone());
        (e.number, field)
    };
    held.go_on(&main, "the item for it saved", |a| a.items.iter().any(|i| i.title == "key"));
    app().key_work(KeyWork::Made { editor, field: field.clone(), kind: sshkey::Kind::ALL[0], got: Ok("made".into()) });
    let has = app().editor.as_ref().and_then(|e| e.fields.iter().find(|f| f.id == field).map(|f| f.value.clone()));
    assert_eq!(has.as_deref(), Some("made"), "the key made is gone");
    app().cancel_editor();
    // Another password from elsewhere, and the first typed over it.
    save("three");
    held.elsewhere(&main, &id, |i| field_of(i, "password").value = "theirs".into());
    draft(&mut app(), |e| set_password(e, "first"));
    let of = id.clone();
    held.go_on(&main, "it saved", move |a| stored(a, &of).1 == "three");
    assert!(app().editor.is_some(), "the password typed is gone");
    assert_eq!(draft_field("password").unwrap().1, "first");
    app().save_editor();
    let of = id.clone();
    held.go_on(&main, "the password saved", move |a| a.editor.is_none() && stored(a, &of).0 == "first");

    // Another password, a tag and a website saved, and all put back, with Save
    // pressed again or not: whatever is saved elsewhere before the answer, the
    // same and then as it was too, they stay. It is asked about if it is
    // neither of the two passwords.
    let put_back = |notes: &str, again: bool| {
        edit(&mut app(), &id, |e| {
            set_password(e, "second");
            e.tags = "work".into();
            e.websites = vec![EditSite { url: SITE.into(), ..EditSite::blank() }];
        });
        save(notes);
        draft(&mut app(), |e| {
            set_password(e, "first");
            e.tags.clear();
            e.websites.clear();
        });
        if again {
            app().save_editor();
        }
    };
    let here = |when: &str| {
        let a = app();
        let e = a.editor.as_ref().unwrap_or_else(|| panic!("{when}: the editor closed over what was put back"));
        (e.fields.iter().find(|f| f.id == "password").unwrap().value.clone(), e.tags.clone(), e.websites.len(), e.clashes.len())
    };
    let put = |asked: usize| ("first".to_owned(), String::new(), 0, asked);
    let answered = |a: &Passwords| a.editor.as_ref().is_none_or(|e| e.saving.is_none());
    let same = ["second"].as_slice();
    for (notes, theirs, again, asked) in [
        ("four", same, true, 0),
        ("five", same, false, 0),
        ("six", &["theirs"], true, 1),
        ("seven", &["theirs"], false, 1),
        ("eight", &["second", "first"], true, 0),
        ("nine", &["second", "first"], false, 0),
    ] {
        let case = format!("{theirs:?} saved elsewhere, Save pressed again: {again}");
        put_back(notes, again);
        for theirs in theirs {
            held.elsewhere(&main, &id, |i| {
                field_of(i, "password").value = (*theirs).into();
                let site = Website { url: SITE.into(), label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite };
                (i.tags, i.websites) = if *theirs == "first" { (vec![], vec![]) } else { (vec!["work".into()], vec![site]) };
            });
        }
        assert_eq!(here(&case), put(asked), "{case}");
        // (The second Save is sent once the first is answered.)
        let of = id.clone();
        held.go_on(&main, "the first Save", move |a| answered(a) || stored(a, &of).1 == notes);
        held.go_on(&main, "the second", answered);
        if asked > 0 || !again {
            let case = format!("{case}, and answered");
            assert_eq!(here(&case), put(asked), "{case}");
            app().editor.as_mut().unwrap().clashes.clear();
            app().save_editor();
        }
        held.go_on(&main, "it saved", |a| a.editor.is_none());
        assert_eq!(stored(&app(), &id), ("first".into(), notes.into()), "{case}: what was put back isn't saved");
        let now = app().details[&id].clone();
        assert!(now.tags.is_empty(), "{case}: the tag taken out again is saved");
        assert!(now.websites.is_empty(), "{case}: the website taken out again is saved");
    }
    // First heard of as the Save is sent back.
    put_back("ten", false);
    held.sends_back(|i| field_of(i, "password").value = "theirs".into());
    let case = "sent back for another password";
    assert_eq!(here(case), put(1), "{case}");
}

/// (Faults: a password saved by a second press, while a Save of the notes
/// alone was on its way, went unsaid once something else had saved the very
/// same one and then changed it. One put back by a third press was lost where
/// what the second was pressed on came with the first answer.)
#[test]
fn a_later_save_is_made_or_asked_about_whatever_is_saved_before_it() {
    const NAME: &str = "draft_test::a_later_save_is_made_or_asked_about_whatever_is_saved_before_it";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    let held = Held::new();
    let save = |change: &dyn Fn(&mut Editor)| {
        let mut a = app();
        draft(&mut a, change);
        a.save_editor();
    };
    let answered = |notes: &'static str| {
        let of = id.clone();
        held.go_on(&main, "the Save of the notes", move |a| stored(a, &of).1 == notes);
    };
    let here = || (draft_field("password").expect("the password in the editor").1, app().editor.as_ref().unwrap().clashes.len());
    // The same password from elsewhere, then another, or the one there was.
    for (notes, mine, then, asked) in [("one", "second", "third", 1), ("two", "fourth", "third", 0)] {
        let case = format!("“{mine}” and then “{then}” saved elsewhere, over “{}”", stored(&app(), &id).0);
        edit(&mut app(), &id, |_| ());
        save(&|e| e.notes = notes.into());
        save(&|e| set_password(e, mine));
        for theirs in [mine, then] {
            held.elsewhere(&main, &id, |i| field_of(i, "password").value = theirs.into());
        }
        assert_eq!(here(), (mine.into(), asked), "{case}");
        answered(notes);
        if asked > 0 {
            assert_eq!(here(), (mine.into(), asked), "{case}, and the first Save answered");
            press_button(&main, "Keep Mine");
            app().save_editor();
        }
        held.go_on(&main, "it saved", |a| a.editor.is_none());
        assert_eq!(stored(&app(), &id), (mine.into(), notes.into()), "{case}: the password Save was pressed on isn't saved");
        if asked > 0 {
            // (Back to a password that can come again.)
            edit(&mut app(), &id, |_| ());
            save(&|e| set_password(e, "third"));
            held.go_on(&main, "the password before", |a| a.editor.is_none());
        }
    }
    // A password, and the one before it again with more notes: the first heard
    // of the other is the answer to the first Save.
    edit(&mut app(), &id, |_| ());
    save(&|e| e.notes = "three".into());
    save(&|e| set_password(e, "fifth"));
    save(&|e| {
        set_password(e, "fourth");
        e.notes = "four".into();
    });
    held.unheard(&id, |i| field_of(i, "password").value = "fifth".into());
    answered("three");
    held.go_on(&main, "the last Save", |a| a.editor.as_ref().is_none_or(|e| e.saving.is_none()));
    assert_eq!(stored(&app(), &id), ("fourth".into(), "four".into()), "what was put back and saved again is the one from elsewhere");
}

#[test]
fn logout_asks_about_a_sealed_draft_without_revealing_it_and_respects_cancellation() {
    use olo_kit::{SessionEnd, SessionEndAnswer::*, SessionEndEvent};

    const NAME: &str = "draft_test::logout_asks_about_a_sealed_draft_without_revealing_it_and_respects_cancellation";
    let Some(main) = start_under_password(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "private title", "original");
    let (tx, replies) = mpsc::channel();
    app().logout.replies = Some(tx);
    let answer = |serial, reply| assert_eq!(replies.recv_timeout(lint::DRAWN_GUARD).unwrap(), (serial, reply));
    let end = |serial, why| app().session_event(SessionEndEvent::Ending { serial, why });
    let cancel = |serial| app().session_event(SessionEndEvent::Cancelled { serial });

    end(10, SessionEnd::LogOut);
    answer(10, Agreed);
    edit(&mut app(), &id, |e| set_password(e, "edited"));
    answer(10, Withdrew);
    cancel(10);
    app().close_store(false);
    end(11, SessionEnd::LogOut);
    answer(11, Asking);
    let words = everywhere(|_| true);
    assert!(words.iter().any(|n| n.name.as_deref() == Some("Keep Editing")));
    assert!(!words.iter().flat_map(|n| [&n.name, &n.value]).flatten().any(|s| s.contains("private title") || s.contains("edited")));
    click_everywhere(named("Button", "Keep Editing"));
    answer(11, Refused);
    cancel(11);

    // Another program can cancel after Passwords and its last check
    // both agreed. The encrypted edit must still be there on unlock.
    end(12, SessionEnd::Restart);
    answer(12, Asking);
    click_everywhere(named("Button", "Discard"));
    answer(12, Agreed);
    end(12, SessionEnd::Restart);
    answer(12, Agreed);
    cancel(12);
    unlock(&mut app());
    until(&main, "the draft after a cancelled restart", |a| a.editor.is_some() && !a.loading);
    assert_eq!(draft_password(app().editor.as_ref().unwrap()), "edited");
    end(13, SessionEnd::ShutDown);
    answer(13, Asking);
    cancel(13);
    until(&main, "the question to close", |a| !a.logout.pending());
    assert!(everywhere(named("Button", "Keep Editing")).is_empty());
    assert_eq!(draft_password(app().editor.as_ref().unwrap()), "edited");
}

/// (Faults: Passwords locked with a Save on its way, and what Save was pressed
/// on after it was neither saved nor in the draft that came back; a value put
/// back since was gone too, and a new item was there to be added again.)
#[test]
fn a_lock_saves_what_save_was_pressed_on_and_keeps_what_was_typed_since() {
    const NAME: &str = "draft_test::a_lock_saves_what_save_was_pressed_on_and_keeps_what_was_typed_since";
    let Some(main) = start_under_password(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    // Locked before the first Save is answered, and opened again.
    let locked = |typed: &dyn Fn()| {
        let held = Held::new();
        typed();
        {
            let mut a = app();
            a.do_lock();
            unlock(&mut a);
        }
        held.let_go();
        until(&main, "the store open again", |a| a.conn == Conn::Ready && !a.loading);
    };
    let kept = || app().editor.as_ref().map(|e| (draft_password(e), e.base.as_ref().map(|i| i.field("password").unwrap().value.clone())));
    for (again, since) in [(Some("second"), None), (Some("third"), Some("typed")), (Some("fourth"), Some("third")), (None, Some("fourth"))] {
        let case = format!("saved again as {again:?}, and {since:?} typed since");
        locked(&|| {
            for password in [Some("sent"), again].into_iter().flatten() {
                edit(&mut app(), &id, |e| set_password(e, password));
                app().save_editor();
            }
            if let Some(password) = since {
                draft(&mut app(), |e| set_password(e, password));
            }
        });
        let saved = again.unwrap_or("sent");
        assert_eq!(kept(), since.map(|typed| (typed.to_owned(), Some(saved.to_owned()))), "{case}: the draft kept");
        {
            let mut a = app();
            a.close_editor();
            a.select(Some(id.clone()));
        }
        let of = id.clone();
        until(&main, "the item", move |a| a.details.contains_key(&of));
        assert_eq!(stored(&app(), &id).0, saved, "{case}: the password saved");
    }
    locked(&|| {
        let mut a = app();
        a.command("new:Login");
        draft(&mut a, |e| e.title = "fresh".into());
        a.save_editor();
    });
    assert_eq!((kept(), app().items.iter().filter(|i| i.title == "fresh").count()), (None, 1), "the item added as Passwords locked");
}

/// (Fault: where the first of two Saves was refused, for notes saved elsewhere
/// that the second agreed with, the second was dropped: by a lock, and without
/// one if anything was typed since. Its password was nowhere once the one
/// before had been put back.)
#[test]
fn a_second_save_is_made_where_only_the_first_is_refused() {
    const NAME: &str = "draft_test::a_second_save_is_made_where_only_the_first_is_refused";
    let Some(main) = start_under_password(NAME, [1000, 700]) else { return };
    let mut wrong = Vec::new();
    for (title, locks, back, theirs) in [
        ("one", true, false, "two"),
        ("two", true, true, "two"),
        ("three", false, false, "two"),
        ("four", false, true, "two"),
        // (The second Save can't be made either: they choose.)
        ("five", true, false, "theirs"),
        ("six", true, true, "theirs"),
        ("seven", false, false, "theirs"),
        ("eight", false, true, "theirs"),
    ] {
        let id = new_login(&main, title, "first");
        let held = Held::new();
        edit(&mut app(), &id, |e| e.notes = "one".into());
        app().save_editor();
        draft(&mut app(), |e| {
            e.notes = "two".into();
            set_password(e, "second");
        });
        app().save_editor();
        if back {
            draft(&mut app(), |e| set_password(e, "first"));
        }
        held.unheard(&id, |i| i.notes = theirs.into());
        if locks {
            let mut a = app();
            a.do_lock();
            unlock(&mut a);
            drop(a);
            held.let_go();
            until(&main, "the store open again", |a| a.conn == Conn::Ready && !a.loading);
        } else {
            held.go_on(&main, "the first Save refused", |a| a.editor.as_ref().is_none_or(|e| e.saving.as_ref().is_none_or(|s| s.item.notes != "one")));
            held.let_go();
            until(&main, "the second answered", |a| a.editor.as_ref().is_none_or(|e| e.saving.is_none()));
        }
        // What is left in the editor, and how much is asked there.
        let here = app().editor.as_ref().map(|e| (draft_password(e), e.notes.clone(), e.clashes.len()));
        {
            let mut a = app();
            a.close_editor();
            // (Asked for again: the app hasn't heard of what was saved
            // elsewhere.)
            a.select(None);
            a.details.remove(&id);
            a.select(Some(id.clone()));
        }
        let of = id.clone();
        until(&main, "the item", move |a| a.details.contains_key(&of));
        let is = (stored(&app(), &id), here);
        let mine = if back { "first" } else { "second" };
        let should = match theirs {
            "two" => (("second".to_owned(), "two".to_owned()), back.then(|| ("first".to_owned(), "two".to_owned(), 0))),
            _ => (("first".to_owned(), theirs.to_owned()), Some((mine.to_owned(), "two".to_owned(), 1))),
        };
        if is != should {
            wrong.push(format!("locked: {locks}, the first password put back: {back}, notes “{theirs}” elsewhere: {is:?}, not {should:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// (Fault: a password typed here, in a field made one of plain text
/// elsewhere, was shown on the screen and to every agent there, and saved as
/// text.)
#[test]
fn a_secret_typed_here_stays_one_whatever_its_field_is_elsewhere() {
    const NAME: &str = "draft_test::a_secret_typed_here_stays_one_whatever_its_field_is_elsewhere";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    let saved = |id: &str, field: &str| {
        let mut item = app().details[id].clone();
        let f = field_of(&mut item, field);
        (f.field_type, f.value.clone())
    };
    use ItemFieldType::{Concealed, Text};
    // Made plain text elsewhere with a value of its own, which is asked
    // about; with none; and as it was.
    for (theirs, asks) in [("theirs-1", true), ("", false), ("first", false)] {
        if saved(&id, "password") != (Concealed, "first".into()) {
            elsewhere(&app(), &id, |i| *field_of(i, "password") = ItemField::new("password", "password", Concealed, "first"));
            let of = id.clone();
            until(&main, "the password as it was", move |a| stored(a, &of).0 == "first");
        }
        edit(&mut app(), &id, |e| set_password(e, "mine-7"));
        elsewhere(&app(), &id, |i| (field_of(i, "password").field_type, field_of(i, "password").value) = (Text, theirs.into()));
        let text = theirs.to_owned();
        until(&main, "the plain text", move |a| a.editor.as_ref().unwrap().base.as_ref().unwrap().field("password").is_some_and(|f| f.field_type == Text && f.value == text));
        assert_eq!(given_away(&main, &["mine-7"]), [] as [String; 0], "saved elsewhere as {theirs:?}");
        assert_eq!(draft_field("password"), Some((Concealed, "mine-7".into(), false)), "saved elsewhere as {theirs:?}");
        if asks {
            // Bullets for the one saved too, until Show, and always to
            // agents.
            let read = || (said(&main, "Changed elsewhere").pop().unwrap().value.unwrap(), given_away(&main, &["theirs-1", "mine-7"]));
            let bullets = format!("Changed elsewhere to “{}”.", olo_kit::agent::MASKED);
            assert_eq!(read(), (bullets.clone(), vec![]));
            press_button(&main, "Show");
            node(&main, "Hide", named("Button", "Hide"));
            assert_eq!(read(), (bullets, vec![]));
            press_button(&main, "Keep Mine");
        }
        app().save_editor();
        let of = id.clone();
        until(&main, "the password saved", move |a| a.editor.is_none() && stored(a, &of).0 == "mine-7");
        assert_eq!(saved(&id, "password").0, Concealed, "saved elsewhere as {theirs:?}");
    }
    // Undo goes back to the text it was saved over, type and all.
    app().command("undo");
    let of = id.clone();
    until(&main, "the text before it", move |a| stored(a, &of).0 == "first");
    assert_eq!(saved(&id, "password").0, Text);
    // Typed as plain text in a field made a password elsewhere: agents read
    // bullets from then on.
    edit(&mut app(), &id, |e| e.fields.iter_mut().find(|f| f.id == "username").unwrap().value = "mine-8".into());
    elsewhere(&app(), &id, |i| field_of(i, "username").field_type = Concealed);
    until(&main, "the field hidden", |a| a.editor.as_ref().unwrap().fields.iter().any(|f| f.id == "username" && f.kind == Concealed));
    assert!(nodes(&main, |n| [&n.name, &n.value].into_iter().flatten().any(|t| t.contains("mine-8"))).is_empty(), "agents read what is typed in it");
    assert_eq!(draft_field("username"), Some((Concealed, "mine-8".into(), true)), "what is being typed is hidden from who types it");
}

/// (Fault: Use Saved put the value saved in the field that had the one typed,
/// though it was of another type: a password from elsewhere was on the screen
/// beside its Show, and ⌘Z brought a password typed here back as plain text,
/// which Save then kept so.)
#[test]
fn use_saved_takes_the_type_saved_and_leaves_no_way_back_to_a_secret() {
    const NAME: &str = "draft_test::use_saved_takes_the_type_saved_and_leaves_no_way_back_to_a_secret";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    use ItemFieldType::{Concealed, Text};
    let insert = |text: &'static str| {
        drawn(&main, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
        drawn(&main, |_| ());
    };
    // In an item of its own: `field` shown, "mine" typed at its end, and what
    // is saved elsewhere used in its place; with the keyboard after it.
    let used = |title: &'static str, field: &'static str, kind: ItemFieldType, theirs: &'static str| {
        app().editor = None;
        let id = new_login(&main, title, "first");
        edit(&mut app(), &id, |_| ());
        if draft_field(field).unwrap().0 == Concealed {
            // (The only one there.)
            press_button(&main, "Show");
            node(&main, "Hide", named("Button", "Hide"));
            assert!(draft_field(field).unwrap().2, "Show is another field's");
        }
        {
            let mut a = app();
            a.focus_field = a.editor.as_ref().unwrap().fields.iter().position(|f| f.id == field);
            a.changed();
        }
        drawn(&main, |_| ());
        press(&main, "end");
        insert("mine");
        meanwhile(&main, &id, |i| (field_of(i, field).field_type, field_of(i, field).value) = (kind, theirs.into()), |_| ());
        assert!(status(&app()).ends_with("Your edits are kept."));
        press_button(&main, "Use Saved");
        assert_eq!(status(&app()), "", "the edit given up is still said to be kept");
        let (now, value, shown) = draft_field(field).unwrap();
        assert_eq!((now, value.as_str()), (kind, theirs));
        shown
    };
    let undone = |field| {
        press(&main, "ctrl-z");
        draft_field(field).unwrap()
    };

    // Of the same type and in sight, it is a step ⌘Z takes back.
    used("one", "username", Text, "theirs-1");
    assert_eq!(undone("username").1, "sammine");
    // Plain text here, a password elsewhere.
    assert!(!used("two", "username", Concealed, "theirs-2"), "a password from elsewhere is shown");
    assert_eq!(given_away(&main, &["theirs-2"]), [] as [String; 0]);
    assert_eq!(undone("username"), (Concealed, "theirs-2".into(), false));
    insert("x");
    assert_eq!(draft_field("username").unwrap().1, "theirs-2x", "the keyboard isn't at the end of it");
    // A password on both sides, with Show pressed for it: it stays shown, and
    // is a step ⌘Z takes back.
    assert!(used("three", "password", Concealed, "theirs-3"), "Show was pressed for it");
    assert_eq!(undone("password"), (Concealed, "firstmine".into(), true));
    // A password here, plain text elsewhere.
    used("four", "password", Text, "theirs-4");
    let (kind, value, _) = undone("password");
    assert_eq!((kind, value.as_str()), (Text, "theirs-4"));
    assert_eq!(given_away(&main, &["firstmine"]), [] as [String; 0]);
}

/// (Faults: between a change from elsewhere and the form drawn with it, Keep
/// Mine answered for a value nobody had been shown, Show and − were another
/// field's, and what was typed in the tags, or in a field or website just
/// taken out, was lost or took the other side's with it.)
#[test]
fn what_is_done_before_the_form_is_drawn_again_is_done_to_what_was_there() {
    const NAME: &str = "draft_test::what_is_done_before_the_form_is_drawn_again_is_done_to_what_was_there";
    let Some(main) = start_own(NAME, [1000, 1400]) else { return };
    let id = new_login(&main, "bank", "first");
    let secret = |id: &str| ItemField::new(id, id, ItemFieldType::Concealed, "first");
    let open = || {
        app().editor = None;
        let whole = |i: &mut Item| {
            i.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, "sam"), secret("password"), secret("pin"), secret("code")];
            (i.tags, i.websites) = (vec!["both".into()], vec![Website { url: "https://bank.example".into(), label: "website".into(), autofill_behavior: onepassword::AutofillBehavior::ExactDomain }]);
        };
        meanwhile(&main, &id, whole, |_| ());
        edit(&mut app(), &id, |_| ());
    };
    let nth = |name: &'static str, n: usize| {
        node(&main, name, named("Button", name));
        middle(&nodes(&main, named("Button", name))[n])
    };
    let without = |field: &'static str| move |i: &mut Item| i.fields.retain(|f| f.id != field);
    let mut wrong = Vec::new();
    let mut check = |what: &str, right: bool| {
        if !right {
            wrong.push(what.to_owned());
        }
    };

    open();
    draft(&mut app(), |e| set_password(e, "mine"));
    meanwhile(&main, &id, |i| field_of(i, "password").value = "theirs-1".into(), |_| ());
    let keep = nth("Keep Mine", 0);
    meanwhile(&main, &id, |i| field_of(i, "password").value = "theirs-2".into(), move |cx| cx.click_at(keep));
    check("Keep Mine answers for a value that came since", app().editor.as_ref().unwrap().clashes.len() == 1);
    if !nodes(&main, named("Button", "Keep Mine")).is_empty() {
        press_button(&main, "Keep Mine");
    }
    check("Keep Mine doesn't answer for the value shown", app().editor.as_ref().unwrap().clashes.is_empty());

    open();
    let show = nth("Show", 0);
    meanwhile(&main, &id, without("username"), move |cx| cx.click_at(show));
    check("Show shows another field's secret", ["pin", "code"].iter().all(|f| !draft_field(f).unwrap().2));

    open();
    let minus = nth("−", 1);
    meanwhile(&main, &id, without("username"), move |cx| cx.click_at(minus));
    check("− takes another field out", ["pin", "code"].iter().all(|f| draft_field(f).is_some()));

    let type_in = |text: &'static str| move |cx: &mut WindowCx| cx.headless_text_input(TextInputEvent::Insert(text.into()));
    let keyboard = |name: &'static str| {
        click(&main, &node(&main, name, named("TextInput", name)));
        press(&main, "end");
    };
    open();
    keyboard("Tags");
    meanwhile(&main, &id, |i| i.tags.push("theirs".into()), type_in(", mine"));
    let tags = app().editor.as_ref().unwrap().to_item().tags;
    check(&format!("the tags of both sides aren't there: {tags:?}"), ["both", "theirs", "mine"].iter().all(|t| tags.iter().any(|x| x == t)));

    open();
    let last = app().editor.as_ref().unwrap().fields.iter().position(|f| f.id == "code");
    app().focus_field = last;
    app().changed();
    drawn(&main, |_| ());
    press(&main, "end");
    meanwhile(&main, &id, without("code"), type_in("-typed"));
    check("what was typed in a field just taken out is lost", draft_field("code").is_some_and(|f| f.1 == "first-typed"));

    // (Heard of before the form is drawn at all.)
    app().editor = None;
    drawn(&main, |_| ());
    {
        let mut a = app();
        edit(&mut a, &id, |_| ());
        let mut now = a.details[&id].clone();
        now.fields.push(ItemField::new("added", "added", ItemFieldType::Text, "first"));
        a.apply_reply(Reply::Saved { item: Box::new(now), created: false, state: ItemState::Active, editor: None, tag: None });
        a.focus_field = a.editor.as_ref().unwrap().fields.iter().position(|f| f.id == "added");
    }
    drawn(&main, |_| ());
    press(&main, "end");
    drawn(&main, type_in("-typed"));
    drawn(&main, |_| ());
    check("what is typed in a field that came before the form was drawn is lost", draft_field("added").is_some_and(|f| f.1 == "first-typed"));

    open();
    keyboard("Website");
    meanwhile(&main, &id, |i| i.websites.clear(), type_in("/typed"));
    let sites = app().editor.as_ref().unwrap().to_item().websites;
    check(&format!("what was typed in a website just taken out is lost: {sites:?}"), sites.iter().any(|w| w.url == "https://bank.example/typed"));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// (Faults: a password from the generator, or a key made, went into a field
/// that had become one of plain text elsewhere, for all to read. One for a
/// field taken out, or an editor closed, was dropped, said to be in. Save
/// while a key was being made left it out.)
#[test]
fn a_password_or_key_made_for_a_field_goes_only_into_one_that_takes_it() {
    const NAME: &str = "draft_test::a_password_or_key_made_for_a_field_goes_only_into_one_that_takes_it";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    // What the status line says once Use is pressed, and whether the editor
    // has the password, after `make`.
    let used = |goes_in: bool, make: &dyn Fn()| {
        {
            let mut a = app();
            a.editor = None;
            edit(&mut a, &id, |_| ());
            a.status.clear();
            a.generate_for("password".into());
        }
        let generator = app().generator.clone().unwrap();
        let of_generator = || lint::drawn(&generator, |cx| cx.update_main_view(|g: &mut GeneratorView, _| g.generator.password.clone())).unwrap();
        let made = of_generator();
        make();
        let at = middle(&node(&generator, "Use", named("Button", "Use")));
        drawn(&generator, move |cx| cx.click_at(at));
        // (One guard at a time: each asks for the app.)
        let outcome = || {
            let said = status(&app());
            let editing = app().editor.is_some();
            (said, editing.then(|| draft_field("password").is_some_and(|f| f.1 == made)))
        };
        // (Its going sends the main window nothing, so that is sent something
        // until it has gone: left to draw, it could sleep first.)
        let closed = || {
            let guard = Instant::now() + lint::DRAWN_GUARD;
            while app().generator.is_some() {
                assert!(Instant::now() < guard, "hit the hang guard waiting for the generator closed");
                drawn(&main, |_| ());
            }
        };
        if goes_in {
            closed();
            return outcome();
        }
        drawn(&generator, |_| ());
        let outcome = outcome();
        assert_eq!(of_generator(), made, "the password not used is gone");
        assert!(nodes(&generator, named("Button", "Use")).is_empty(), "Use is still there, for no field");
        generator.close();
        closed();
        outcome
    };
    let says = |text: &str| (text.to_owned(), Some(false));
    assert_eq!(used(true, &|| ()), (String::new(), Some(true)));
    let take_out = || {
        let row = app().editor.as_ref().unwrap().fields.iter().find(|f| f.id == "password").unwrap().row;
        app().remove_edit_field(row);
    };
    assert_eq!(used(false, &take_out), says(""), "the person took the field out");
    let gone = ("Not used: the item is no longer being edited.".to_owned(), None);
    assert_eq!(used(false, &|| app().cancel_editor()), gone);
    assert_eq!(used(false, &|| meanwhile(&main, &id, |i| field_of(i, "password").field_type = ItemFieldType::Text, |_| ())), says("Not used: “password” is no longer a password field."));
    meanwhile(&main, &id, |i| field_of(i, "password").field_type = ItemFieldType::Concealed, |_| ());
    assert_eq!(used(false, &|| meanwhile(&main, &id, |i| i.fields.retain(|f| f.id != "password"), |_| ())), says("Not used: “password” was removed elsewhere."));

    // A key's file, chosen once its editor has gone; and a key read by then,
    // which the person gave up.
    {
        let mut a = app();
        let (editor, field) = (a.editor.as_ref().unwrap().number, "private_key".to_owned());
        a.cancel_editor();
        a.status.clear();
        a.key_work(KeyWork::Opened { editor, field: field.clone(), text: String::new(), name: "id".into(), got: Ok("key".into()) });
        assert_eq!(status(&a), "");
        a.key_work(KeyWork::Chosen { editor, field, path: "/absent".into() });
        assert_eq!(status(&a), gone.0);
    }

    // A key: made, and from a file that waits for its passphrase.
    let key = || ItemField::new("private_key", "private key", ItemFieldType::SshKey, "");
    let sealed = |a: &mut Passwords| {
        let editor = a.editor.as_ref().unwrap().number;
        a.key_work(KeyWork::Opened { editor, field: "private_key".into(), text: "sealed".into(), name: "id".into(), got: Err(sshkey::Refused::Passphrase { wrong: false }) });
    };
    for (file, taken_out) in [(false, false), (false, true), (true, false), (true, true)] {
        app().editor = None;
        meanwhile(&main, &id, |i| i.fields = vec![key()], |_| ());
        {
            let mut a = app();
            edit(&mut a, &id, |e| e.notes = "typed".into());
            if file {
                sealed(&mut a);
            } else {
                a.make_key("private_key".into(), sshkey::Kind::ALL[0]);
                a.save_editor();
                assert!(a.editor.as_ref().unwrap().saving.is_none(), "Save leaves out a key being made");
            }
            let mut now = a.details[&id].clone();
            if taken_out {
                now.fields.clear()
            } else {
                now.fields[0].field_type = ItemFieldType::Text
            }
            a.apply_reply(Reply::Saved { item: Box::new(now), created: false, state: ItemState::Active, editor: None, tag: None });
        }
        let said = if taken_out { "Not used: “private key” was removed elsewhere." } else { "Not used: “private key” is no longer an SSH key field." };
        until(&main, said, move |a| status(a) == said && a.editor.as_ref().is_some_and(|e| e.key_busy.is_empty() && e.key_import.is_none()));
        assert_eq!(draft_field("private_key").map(|f| f.1), (!taken_out).then(String::new), "from a file: {file}");
    }
    assert!(node(&main, "Save", named("Button", "Save")).enabled);
}

fn merged_logins() -> Option<(Main, Item)> {
    let main = start_own(std::thread::current().name().unwrap(), [1000, 700])?;
    let primary = new_login(&main, "tickets", "one");
    let old = new_login(&main, "travel", "two");
    let first = app().details[&primary].clone();
    let second = app().details[&old].clone();
    let plan = crate::merge::plan_merge(&first, std::slice::from_ref(&second), &first.vault_id, "Combined");
    let tag = Some(store::Tag { purpose: olo_kit::undo::Purpose::Do, name: "Merge".into(), before: None });
    app().store.send(Job::MergeItems { merged: Box::new(plan.merged), targets: vec![undo::Target::from(&first), undo::Target::from(&second)], delete_others: false, tag });
    until(&main, "the merge", |a| a.history.next_undo().is_some_and(|s| s.name == "Merge"));
    Some((main, second))
}

#[test]
fn undo_of_a_merge_checks_the_last_item_before_changing_the_first() {
    let Some((main, second)) = merged_logins() else { return };
    app().store.send(Job::Delete { target: undo::Target::from(&second), tag: None });
    until(&main, "the secondary item deleted", |a| a.items.len() == 1);
    app().command("undo");
    // The next refresh reads back what the store actually kept.
    app().store.send(Job::SyncDone(Ok(sync::Report { received: 3, ..Default::default() })));
    until(&main, "the index after Undo", |a| matches!(&a.sync, Some(SyncState::Done { received: 3, .. })));
    assert_eq!(app().items[0].title, "Combined");
    assert!(!app().history.can_redo());
}

#[test]
fn undo_of_a_merge_leaves_another_vaults_reused_item_id_alone() {
    undo_after_sync(false);
}

#[test]
fn undo_of_a_merge_queued_behind_sync_leaves_the_other_vault_alone() {
    undo_after_sync(true);
}

// The other account has its own item under an ID that sync has reassigned.
fn sync_reusing(mut current: Item, state: ItemState, title: &str) -> Job {
    let old = current.id.clone();
    let other = VaultOverview { id: "other".into(), ..app().vaults[0].clone() };
    let mut unrelated = item(title, ItemCategory::Login, vec![]);
    unrelated.id = old.clone();
    unrelated.vault_id = other.id.clone();
    current.id = "synced-travel".into();
    let changes = vec![
        vault::Change::Vaults { account: "another".into(), vaults: vec![other], home: false },
        vault::Change::Pushed { local_id: old, rev: 0, item: Box::new(current), state },
        vault::Change::Fetched { item: Box::new(unrelated), state },
    ];
    Job::SyncDone(Ok(sync::Report { changes, ..Default::default() }))
}

fn undo_after_sync(queued: bool) {
    let Some((main, second)) = merged_logins() else { return };
    let sync = sync_reusing(second, ItemState::Archived, "Unrelated");
    let mut a = app();
    a.store.send(sync);
    if queued {
        // Keep the app lock until Undo is queued, before it can receive Renamed.
        a.command("undo");
        drop(a);
    } else {
        drop(a);
        until(&main, "the archived items in both vaults", |a| a.items.iter().filter(|i| i.state == ItemState::Archived).count() == 2);
        app().command("undo");
    }
    until(&main, "the merge undone", |a| a.history.can_redo());
    let archived = || app().items.iter().filter(|i| i.state == ItemState::Archived).map(|i| i.title.clone()).collect::<Vec<_>>();
    assert_eq!(archived(), ["Unrelated"]);
    app().command("redo");
    until(&main, "the merge redone", |a| !a.history.can_redo() && a.items.iter().any(|i| i.title == "Combined"));
    let mut again = archived();
    again.sort();
    assert_eq!(again, ["Unrelated", "travel"]);
}

#[test]
fn reused_id_is_not_deleted_by_undo_of_a_new_item() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    app().command("new:Login");
    draft(&mut app(), |e| e.title = "travel".into());
    app().save_editor();
    until(&main, "the new login saved", |a| a.editor.is_none() && a.history.can_undo());
    let current = app().details.values().find(|i| i.title == "travel").unwrap().clone();
    let sync = sync_reusing(current, ItemState::Active, "Unrelated");
    let mut a = app();
    a.store.send(sync);
    a.command("undo");
    drop(a);
    until(&main, "the new login removed", |a| a.history.can_redo());
    assert_eq!(app().items[0].title, "Unrelated");
}

#[test]
fn reused_id_is_not_edited_by_undo_of_a_save() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    edit(&mut app(), &old, |e| e.title = "Tickets".into());
    app().save_editor();
    until(&main, "the new title saved", |a| a.editor.is_none());
    let current = app().details[&old].clone();
    let sync = sync_reusing(current, ItemState::Active, "Tickets");
    let mut a = app();
    a.store.send(sync);
    a.command("undo");
    drop(a);
    until(&main, "the title undone", |a| a.history.can_redo());
    assert_eq!(app().overview(&old).unwrap().title, "Tickets");
    assert_eq!(app().overview("synced-travel").unwrap().title, "travel");
}

#[test]
fn reused_id_does_not_receive_an_edit_waiting_for_sync() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    let current = app().details[&old].clone();
    let sync = sync_reusing(current, ItemState::Active, "travel");
    let mut a = app();
    edit(&mut a, &old, |e| e.title = "Tickets".into());
    a.store.send(sync);
    a.save_editor();
    drop(a);
    until(&main, "the edit saved", |a| a.editor.is_none());
    assert_eq!(app().overview(&old).unwrap().title, "travel");
    assert_eq!(app().overview("synced-travel").unwrap().title, "Tickets");
}

#[test]
fn deleting_several_items_explains_which_selection_can_be_undone_in_german() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let one = new_login(&main, "Open", "one");
    let two = new_login(&main, "Save", "two");
    olo_kit::words::set("de");
    let menu = app().item_menu(&[one.clone(), two.clone()]).unwrap();
    for (command, label) in [("merge", "2 Objekte zusammenführen …"), ("delete", "2 Objekte löschen …")] {
        assert!(menu.items.iter().any(|item| matches!(item, MenuItem::Action(a) if a.command == command && a.label == label)), "{label}");
    }
    for attached in [false, true] {
        {
            let mut a = app();
            a.select_many(vec![one.clone(), two.clone()], None);
            a.index.entry(two.clone()).or_default().files = attached;
            a.confirm_delete();
        }
        let text = everywhere(|_| true).into_iter().flat_map(|n| [n.name, n.value]).flatten().collect::<Vec<_>>().join(" ").replace('\u{a0}', " ");
        if attached {
            assert!(text.contains("2 Objekte endgültig löschen?") && text.contains("Sie können diesen Löschvorgang nicht widerrufen."), "{text}");
        } else {
            assert!(text.contains("2 Objekte löschen?") && text.contains("Bearbeiten ▸ Widerrufen"), "{text}");
        }
        click_everywhere(named("Button", "Abbrechen"));
        assert_eq!(app().items.len(), 2);
    }
}

#[test]
fn the_account_picker_explains_local_storage_in_the_windows_language() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    olo_kit::words::set("de");
    {
        let mut a = app();
        a.change_account();
        a.accounts = Accounts::Found(Vec::new());
    }
    let labels: Vec<_> = nodes(&main, |_| true).into_iter().filter_map(|n| n.name).collect();
    assert!(labels.iter().any(|s| s == "Ohne ausgewähltes Konto speichert Passwords die Objekte nur auf diesem Computer."), "{labels:?}");
}

#[test]
fn the_reset_warning_explains_what_stays_in_the_account_in_german() {
    let Some(_main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    olo_kit::words::set("de");
    app().confirm_reset();
    let nodes = everywhere(|_| true);
    let text = nodes.iter().flat_map(|n| [&n.name, &n.value]).flatten().map(String::as_str).collect::<Vec<_>>().join(" ");
    assert!(text.contains("In 1Password ändert sich nichts.") && text.contains("Das lässt sich nicht widerrufen."), "{text}");
    assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Löschen und neu beginnen")));
    click_everywhere(named("Button", "Abbrechen"));
}

#[test]
fn reused_id_is_not_deleted_by_an_earlier_confirmation() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    let current = app().details[&old].clone();
    let sync = sync_reusing(current, ItemState::Active, "Unrelated");
    app().select(Some(old));
    app().confirm_delete();
    app().store.send(sync);
    until(&main, "both accounts in the list", |a| a.items.len() == 2);
    click_everywhere(named("Button", "Delete"));
    until(&main, "the confirmed deletion", |a| a.items.len() == 1);
    assert_eq!(app().items[0].title, "Unrelated");
}

#[test]
fn reused_id_keeps_an_open_draft_with_its_first_upload_after_the_server_sets_creation_time() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    let mut current = app().details[&old].clone();
    edit(&mut app(), &old, |e| e.title = "Tickets".into());
    current.created_at -= chrono::Duration::seconds(1);
    let created = current.created_at;
    let Job::SyncDone(Ok(mut report)) = sync_reusing(current, ItemState::Active, "Unrelated") else { unreachable!() };
    // The first item reached the server at its first revision. No
    // later edit has reached the store yet.
    for change in &mut report.changes {
        if let vault::Change::Pushed { rev, .. } = change {
            *rev = 1;
        }
    }
    app().store.send(Job::SyncDone(Ok(report)));
    until(&main, "the uploaded item in the editor", move |a| {
        a.overview("synced-travel").is_some_and(|o| o.created_at == created) && a.editor.as_ref().and_then(|e| e.item_id()) == Some("synced-travel")
    });
    app().save_editor();
    app().store.send(Job::SyncDone(Ok(sync::Report { received: 3, ..Default::default() })));
    until(&main, "the index after Save", |a| matches!(&a.sync, Some(SyncState::Done { received: 3, .. })));
    assert_eq!(app().overview(&old).unwrap().title, "Unrelated");
    assert_eq!(app().overview("synced-travel").unwrap().title, "Tickets");
    assert!(app().editor.is_none());
}

#[test]
fn archiving_moving_and_undoing_translate_the_selection_and_keep_the_vault_name() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    new_login(&main, "Save", "one");
    new_login(&main, "Edit", "two");
    app().store.send(Job::CreateVault { title: "Open".into(), description: String::new() });
    until(&main, "the destination vault", |a| matches!(&a.source, Source::Vault(id) if a.vault_title(id) == "Open"));
    let dest = app().vaults.iter().find(|v| v.title == "Open").unwrap().id.clone();
    olo_kit::words::set("de");
    let select = |source| {
        let mut a = app();
        a.set_source(source);
        let ids = a.visible().iter().map(|i| i.id.clone()).collect();
        a.select_many(ids, None);
        a.status.clear();
    };
    select(Source::All);
    app().archive_selected();
    until(&main, "the archive notice", |a| !status(a).is_empty());
    assert_eq!(status(&app()), "2 Objekte ins Archiv verschoben.");
    assert_eq!(app().history.undo_label(), "2 Objekte archivieren widerrufen");
    select(Source::Archive);
    app().unarchive_selected();
    until(&main, "the restore notice", |a| !status(a).is_empty());
    assert_eq!(status(&app()), "2 Objekte aus dem Archiv wiederhergestellt.");
    select(Source::All);
    app().move_selected_to(&dest);
    until(&main, "the move notice", |a| !status(a).is_empty());
    assert_eq!(status(&app()), "2 Objekte nach „Open“ verschoben.");
    app().command("undo");
    until(&main, "the move undone", |a| a.history.can_redo());
    assert_eq!(status(&app()), "»2 Objekte nach „Open“ verschieben« wurde widerrufen.");
    assert_eq!(app().history.redo_label(), "2 Objekte nach „Open“ verschieben wiederholen");
}

#[test]
fn reused_id_is_not_archived_by_an_earlier_selection() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    let current = app().details[&old].clone();
    let sync = sync_reusing(current, ItemState::Active, "Unrelated");
    let mut a = app();
    a.select(Some(old.clone()));
    a.store.send(sync);
    a.archive_selected();
    drop(a);
    until(&main, "one item archived", |a| a.items.iter().any(|i| i.state == ItemState::Archived));
    assert_eq!(app().overview(&old).unwrap().state, ItemState::Active);
    assert_eq!(app().overview("synced-travel").unwrap().state, ItemState::Archived);
}

#[test]
fn reused_id_is_not_restored_by_an_earlier_selection() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    let current = app().details[&old].clone();
    app().archive_selected();
    until(&main, "the login archived", |a| a.items.iter().any(|i| i.state == ItemState::Archived));
    let sync = sync_reusing(current, ItemState::Archived, "Unrelated");
    let mut a = app();
    a.set_source(Source::Archive);
    a.select(Some(old));
    a.store.send(sync);
    a.unarchive_selected();
    drop(a);
    until(&main, "one item restored", |a| a.items.len() == 2 && a.items.iter().any(|i| i.state == ItemState::Active));
    assert_eq!(app().items.iter().find(|i| i.state == ItemState::Active).unwrap().title, "travel");
}

#[test]
fn reused_id_is_not_moved_by_an_earlier_selection() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    let current = app().details[&old].clone();
    app().store.send(Job::CreateVault { title: "Work".into(), description: String::new() });
    until(&main, "the destination vault", |a| a.vaults.len() == 2);
    let sync = sync_reusing(current, ItemState::Active, "Unrelated");
    let mut a = app();
    let work = a.vaults.iter().find(|v| v.title == "Work").unwrap().id.clone();
    a.select(Some(old));
    a.store.send(sync);
    a.move_selected_to(&work);
    drop(a);
    let dest = work.clone();
    until(&main, "one item in Work", move |a| a.items.iter().any(|i| i.vault_id == dest));
    assert_eq!(app().items.iter().find(|i| i.vault_id == work).unwrap().title, "travel");
}

fn open_merge(one: String, two: String) {
    let dialog = {
        let mut a = app();
        a.select_many(vec![one, two], None);
        a.open_merge();
        a.merge_window.clone().unwrap()
    };
    assert!(node(&dialog, "the merge preview", named("Button", "Merge 2 Items")).enabled);
}

#[test]
fn reused_id_is_not_archived_by_an_earlier_merge() {
    merge_after_sync(true);
}

#[test]
fn reused_id_in_an_open_merge_cannot_replace_the_chosen_login() {
    merge_after_sync(false);
}

fn merge_after_sync(queued: bool) {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let old = new_login(&main, "travel", "one");
    let primary = new_login(&main, "tickets", "two");
    let current = app().details[&old].clone();
    let sync = sync_reusing(current, ItemState::Active, "Unrelated");
    open_merge(old.clone(), primary);
    if queued {
        let held = Held::new();
        app().store.send(sync);
        click_everywhere(named("Button", "Merge 2 Items"));
        until(&main, "the merge submitted", |a| status(a) == "Merging…");
        held.let_go();
    } else {
        app().store.send(sync);
        app().store.send(Job::GetMany(vec![("other".into(), old.clone())]));
        until(&main, "the replacement login read", |a| a.details.values().any(|i| i.title == "Unrelated"));
        click_everywhere(named("Button", "Merge 2 Items"));
    }
    until(&main, "one item archived", |a| a.items.iter().any(|i| i.state == ItemState::Archived));
    assert_eq!(app().overview(&old).unwrap().state, ItemState::Active);
    assert_eq!(app().overview("synced-travel").unwrap().state, ItemState::Archived);
}

#[test]
fn a_merge_with_a_replaced_login_stops_waiting_for_its_details() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let vault = |id: &str| VaultOverview { id: id.into(), ..app().vaults[0].clone() };
    let fetched = |vault: &str, id: &str, title: &str| {
        let item = Item { id: id.into(), vault_id: vault.into(), ..item(title, ItemCategory::Login, vec![]) };
        vault::Change::Fetched { item: Box::new(item), state: ItemState::Active }
    };
    let changes = vec![
        vault::Change::Vaults { account: "one".into(), vaults: vec![vault("own")], home: true },
        vault::Change::Vaults { account: "two".into(), vaults: vec![vault("other")], home: false },
        fetched("own", "old", "Travel"),
        fetched("own", "kept", "Tickets"),
    ];
    app().store.send(Job::SyncDone(Ok(sync::Report { changes, ..Default::default() })));
    app().store.send(Job::GetMany(vec![("own".into(), "old".into()), ("own".into(), "kept".into())]));
    until(&main, "both original logins", |a| a.details.len() == 2);
    open_merge("kept".into(), "old".into());
    let dialog = app().merge_window.clone().unwrap();
    olo_kit::words::set("de");
    // Only the primary item is selected for reading. The old ID now
    // belongs to a different vault whose details have never been read.
    let changes = vec![vault::Change::Gone { id: "old".into() }, fetched("other", "old", "Unrelated")];
    app().store.send(Job::SyncDone(Ok(sync::Report { changes, ..Default::default() })));
    until(&main, "the replacement login listed", |a| a.overview("old").is_some_and(|o| o.vault_id == "other") && !a.details.contains_key("old"));
    node(&dialog, "Merge disabled", |n| named("Button", "2 Objekte zusammenführen")(n) && !n.enabled);
    let labels: Vec<_> = nodes(&dialog, |_| true).into_iter().filter_map(|n| n.name).collect();
    assert!(labels.iter().any(|s| s.contains("wählen Sie die Objekte erneut aus")), "{labels:?}");
}

#[test]
fn a_merge_translates_the_count_and_keeps_the_resulting_title() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let one = new_login(&main, "Open", "one");
    let two = new_login(&main, "Save", "two");
    olo_kit::words::set("de");
    {
        let mut a = app();
        a.select_many(vec![one, two], None);
        a.command("merge");
    }
    click_everywhere(named("Button", "2 Objekte zusammenführen"));
    until(&main, "the merge in Edit", |a| a.history.undo_label().contains("zusammenführen"));
    let a = app();
    let title = &a.items.iter().find(|i| i.state == ItemState::Active).unwrap().title;
    assert!(matches!(title.as_str(), "Open" | "Save"));
    assert_eq!(status(&a), format!("2 Objekte zu „{title}“ zusammengeführt."));
}

#[test]
fn a_merge_keeps_its_destination_when_sync_reorders_the_vaults() {
    let Some(main) = start_own(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    let one = new_login(&main, "travel", "one");
    let two = new_login(&main, "tickets", "two");
    let own = app().vaults[0].id.clone();
    app().store.send(Job::CreateVault { title: "Shared".into(), description: String::new() });
    until(&main, "another vault", |a| a.vaults.len() == 2);
    open_merge(one, two);
    {
        let mut a = app();
        let (mut vaults, accounts) = (a.vaults.clone(), a.vault_accounts.clone());
        vaults.reverse();
        a.apply_reply(Reply::Vaults { vaults, accounts, renamed: HashMap::new() });
        a.changed();
    }
    click_everywhere(named("Button", "Merge 2 Items"));
    until(&main, "the merge", |a| a.items.iter().any(|i| i.state == ItemState::Archived));
    assert_eq!(app().items.iter().find(|i| i.state == ItemState::Active).unwrap().vault_id, own);
}

/// (Faults: Undo of a Save put back what had been cleared or taken out of
/// the item since; after one that moved the item, it said the item wasn't
/// there.)
#[test]
fn undo_of_a_save_brings_back_nothing_taken_out_since() {
    const NAME: &str = "draft_test::undo_of_a_save_brings_back_nothing_taken_out_since";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    edit(&mut app(), &id, |e| (e.notes, e.title) = ("before".into(), "before".into()));
    app().save_editor();
    until(&main, "the notes saved", |a| a.editor.is_none());
    edit(&mut app(), &id, |e| {
        (e.notes, e.title) = ("after".into(), "after".into());
        e.fields.iter_mut().for_each(|f| f.value = "second".into());
        let at = e.add_field(ItemFieldType::Text, None);
        (e.fields[at].label, e.fields[at].value) = ("added".into(), "typed".into());
    });
    app().save_editor();
    until(&main, "all of it saved", |a| a.editor.is_none());
    elsewhere(&app(), &id, |i| {
        i.notes.clear();
        field_of(i, "password").value.clear();
        i.fields.retain(|f| f.id != "username");
        i.sections.push(ItemSection { id: "more".into(), title: "More".into() });
        i.fields.iter_mut().find(|f| f.title == "added").unwrap().section_id = Some("more".into());
    });
    let of = id.clone();
    until(&main, "it taken out", move |a| stored(a, &of).1.is_empty());
    app().command("undo");
    let of = id.clone();
    until(&main, "the title undone", move |a| a.details[&of].title == "before");
    assert_eq!(stored(&app(), &id), (String::new(), String::new()));
    assert!(app().details[&id].field("username").is_none(), "a field taken out since is back");
    let added: Vec<_> = app().details[&id].fields.iter().filter(|f| f.title == "added").map(|f| (f.value.clone(), f.section_id.clone())).collect();
    assert_eq!(added, [("typed".to_owned(), Some("more".to_owned()))], "a field put in another section since is gone");

    // One in 1Password, moved to another vault: another item there.
    let vault = |id: &str| VaultOverview { id: id.into(), ..app().vaults[0].clone() };
    let there = Item { vault_id: "one".into(), ..item("moved", ItemCategory::Login, vec![]) };
    let changes =
        vec![vault::Change::Vaults { account: "account".into(), vaults: vec![vault("one"), vault("two")], home: true }, vault::Change::Fetched { item: Box::new(there), state: ItemState::Active }];
    app().store.send(Job::SyncDone(Ok(sync::Report { changes, ..Default::default() })));
    until(&main, "the item synced", |a| a.overview("moved").is_some());
    app().select(Some("moved".into()));
    until(&main, "the item read", |a| a.details.contains_key("moved"));
    edit(&mut app(), "moved", |e| e.vault_id = "two".into());
    app().save_editor();
    let vault_of = |a: &Passwords| a.items.iter().find(|i| i.title == "moved" && i.id != "moved").map(|i| i.vault_id.clone());
    until(&main, "the item moved", move |a| a.editor.is_none() && vault_of(a).as_deref() == Some("two"));
    app().command("undo");
    until(&main, "the item moved back", move |a| vault_of(a).as_deref() == Some("one"));
}

#[test]
fn retrying_add_after_a_lost_reply_keeps_the_first_id() {
    retry_after_lost_reply(false);
}

#[test]
fn retrying_add_after_a_lost_reply_and_a_sync_does_not_recreate_the_login() {
    retry_after_lost_reply(true);
}

fn retry_after_lost_reply(sync: bool) {
    let Some(main) = start_under_password(std::thread::current().name().unwrap(), [1000, 700]) else { return };
    app().command("new:Login");
    draft(&mut app(), |e| e.title = "travel".into());
    // The worker commits the Add, but the window misses that answer
    // and hears only that the save could not be confirmed.
    let held = Held::new();
    app().save_editor();
    let (generation, add) = held.asked.try_iter().find(|(_, j)| matches!(j, Job::Create { .. })).unwrap();
    held.worker.send((generation + 1, add)).unwrap();
    held.let_go();
    {
        let mut a = app();
        let editor = a.editor.as_ref().unwrap().number;
        a.apply_reply(Reply::NotSaved { editor, message: "Save unconfirmed".into() });
        a.store.send(Job::SyncDone(Ok(sync::Report::default())));
    }
    until(&main, "the installed login", |a| a.items.len() == 1);
    let first = app().items[0].clone();
    if sync {
        let mut current = item("travel", ItemCategory::Login, vec![]);
        current.id = first.id.clone();
        current.vault_id = first.vault_id.clone();
        let moved = sync_reusing(current, ItemState::Active, "Unrelated");
        app().store.send(moved);
        until(&main, "the sync that reused the first ID", |a| a.items.len() == 2);
    }
    draft(&mut app(), |e| e.notes = "second".into());
    {
        let mut a = app();
        a.do_lock();
        unlock(&mut a);
    }
    until(&main, "the draft restored", |a| a.conn == Conn::Ready && !a.loading && a.editor.is_some());
    app().save_editor();
    until(&main, "the answer to the retried Add", |a| a.editor.as_ref().is_none_or(|e| e.saving.is_none()));
    let a = app();
    assert_eq!(a.items.iter().filter(|i| i.title == "travel").count(), 1, "Add created a second login");
    if sync {
        assert_eq!(a.overview(&first.id).unwrap().title, "Unrelated");
        assert_eq!(a.overview("synced-travel").unwrap().title, "travel");
        assert!(a.editor.as_ref().is_some_and(|e| e.notes == "second"), "the refused draft was lost");
    } else {
        assert!(a.editor.is_none());
        assert_eq!(a.details[&first.id].notes, "second");
    }
}

/// (Fault: what couldn't be written stayed in the store: Save pressed again
/// asked which to keep of that and what was typed since, as if it had been
/// saved elsewhere, and its Undo went back to it.)
#[test]
fn a_save_that_failed_is_no_change_from_elsewhere() {
    use std::os::unix::fs::PermissionsExt as _;
    const NAME: &str = "draft_test::a_save_that_failed_is_no_change_from_elsewhere";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    // (Nothing can be made in the store's folder.)
    let writable = |on: bool| std::fs::set_permissions(vault::path().parent().unwrap(), std::fs::Permissions::from_mode(if on { 0o700 } else { 0o500 })).unwrap();
    for typed_since in ["", ", and more"] {
        let id = new_login(&main, if typed_since.is_empty() { "one" } else { "two" }, "first");
        edit(&mut app(), &id, |e| {
            e.notes = "typed".into();
            set_password(e, "second");
        });
        writable(false);
        app().save_editor();
        until(&main, "that it isn't saved", |a| a.editor.as_ref().is_some_and(|e| e.saving.is_none()));
        writable(true);
        draft(&mut app(), |e| e.notes += typed_since);
        app().save_editor();
        let (of, notes) = (id.clone(), format!("typed{typed_since}"));
        until(&main, "it saved, or a question", move |a| a.editor.as_ref().is_none_or(|e| !e.clashes.is_empty()) && (a.editor.is_some() || stored(a, &of).1 == notes));
        assert!(app().editor.is_none(), "Save asks about what it hadn't saved (typed since: {typed_since:?})");
        app().command("undo");
        // (An Undo of nothing changes nothing: a login more, and it is done.)
        new_login(&main, if typed_since.is_empty() { "after one" } else { "after two" }, "first");
        assert_eq!(stored(&app(), &id), ("first".into(), String::new()), "Undo went back to what hadn't been saved (typed since: {typed_since:?})");
    }
}

/// (Fault: a vault made here was looked for by its name once 1Password had
/// given it another id: a new item typed in it went into one of that name
/// shared with others.)
#[test]
fn a_draft_stays_in_the_vault_made_here_whatever_1password_calls_another() {
    const NAME: &str = "draft_test::a_draft_stays_in_the_vault_made_here_whatever_1password_calls_another";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    app().store.send(Job::CreateVault { title: "Work".into(), description: String::new() });
    until(&main, "the vault made here", |a| a.vaults.len() == 2);
    let work = app().vaults.iter().find(|v| v.title == "Work").unwrap().clone();
    {
        let mut a = app();
        a.command("new:Login");
        draft(&mut a, |e| (e.title, e.vault_id) = ("bank".into(), work.id.clone()));
    }
    let there = |id: &str| VaultOverview { id: id.into(), ..work.clone() };
    // (Its list picked again from another meanwhile, which asks first.)
    app().source = Source::All;
    app().set_source(Source::Vault(work.id.clone()));
    let changes = vec![
        vault::Change::Vaults { account: "account".into(), vaults: vec![there("shared")], home: true },
        vault::Change::VaultMade { account: "account".into(), local: work.id.clone(), vault: there("made"), title: "Work".into(), description: String::new() },
    ];
    app().store.send(Job::SyncDone(Ok(sync::Report { changes, ..Default::default() })));
    until(&main, "both vaults", |a| ["shared", "made"].iter().all(|id| a.vaults.iter().any(|v| v.id == *id)));
    {
        let mut a = app();
        assert_eq!(a.editor.as_ref().unwrap().vault_id, "made");
        a.save_editor();
    }
    until(&main, "the item added", |a| a.editor.is_none());
    assert_eq!(app().source, Source::Vault("made".into()), "the vault picked, by the id it had");
    assert_eq!(app().items.iter().find(|i| i.title == "bank").map(|i| i.vault_id.as_str()), Some("made"));
}

/// (Faults: Undo of an item's making, with changes to it typed since, took
/// the item and what was typed. Undo with an editor open changed the item
/// under it.)
#[test]
fn a_draft_outlives_its_item_and_undo_waits_for_the_editor_to_close() {
    const NAME: &str = "draft_test::a_draft_outlives_its_item_and_undo_waits_for_the_editor_to_close";
    let Some(main) = start_own(NAME, [420, 560]) else { return };
    let add = || {
        app().command("new:Login");
        draft(&mut app(), |e| {
            e.title = "bank".into();
            set_password(e, "first");
        });
        app().save_editor();
        until(&main, "the item added", |a| a.editor.is_none() && a.items.len() == 1);
        app().items[0].id.clone()
    };
    let id = add();
    // (One pane shows at a time: what was added is there to read.)
    assert!(!nodes(&main, named("Heading", "bank")).is_empty(), "the item added is behind the list");
    let undo_items = || {
        let menus = app().menus();
        let named = |i: &MenuItem| if let MenuItem::Action(a) = i { Some((a.label.to_string(), a.enabled)) } else { None };
        menus.iter().find(|m| m.title == "Edit").unwrap().items.iter().take(2).filter_map(named).collect::<Vec<_>>()
    };
    let off = |label: &str| (label.to_owned(), false);
    assert_eq!(undo_items(), [("Undo New “bank”".to_owned(), true), off("Redo")]);
    edit(&mut app(), &id, |e| e.notes = "typed since".into());
    assert_eq!(undo_items(), [off("Undo"), off("Redo")]);
    app().command("undo");
    let other = new_login(&main, "other", "first");
    assert!(app().overview(&id).is_some(), "Undo took the item an editor is open on");
    // Closed, Undo is there again; pressed just before the editor opens
    // again, it is a change from elsewhere.
    app().cancel_editor();
    assert_eq!(undo_items()[0], ("Undo New “bank”".to_owned(), true));
    {
        let mut a = app();
        a.command("undo");
        edit(&mut a, &id, |e| e.notes = "typed since".into());
    }
    until(&main, "that its draft is open", |a| status(a) == "“bank” was deleted elsewhere. Your draft is still open.");
    let gone = node(&main, "that the item is gone", |n| n.name.as_deref() == Some("Deleted elsewhere. Add saves it as a new item."));
    assert_eq!(gone.role, "Label");
    assert_eq!(app().selected, None);
    // Going to another item asks first.
    app().select(Some(other.clone()));
    node_everywhere(&main, "Discard the changes to “bank”?");
    press_question(&main, "enter");
    node(&main, "Add", named("Button", "Add"));
    press(&main, "enter");
    until(&main, "the draft added", |a| a.editor.is_none() && a.items.len() == 2);
    let a = app();
    let again = a.items.iter().find(|i| i.title == "bank").unwrap();
    assert_ne!(again.id, id);
    assert_eq!(stored(&a, &again.id), ("first".to_owned(), "typed since".to_owned()));
}

/// The question up, saying `text`.
fn node_everywhere(main: &Main, text: &'static str) {
    until(main, "the question", |a| a.discarding.is_some());
    let labels = everywhere(move |n: &UiNode| [&n.name, &n.value].into_iter().flatten().any(|t| t == text));
    assert_eq!(labels.len(), 1, "one question says {text:?}");
}

/// `key` in the question up (or "close", its close box), and what it says
/// put away.
fn press_question(main: &Main, key: &'static str) {
    let question = app().discarding.as_ref().unwrap().window.clone();
    if key == "close" {
        drawn(&question, |cx| cx.request_close());
    } else {
        // (It goes with the key: nothing more is asked of it.)
        drawn(&question, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    }
    until(main, "the question answered", |a| a.discarding.is_none());
}

/// (Fault: Return was Discard, which lost what was typed, and the question
/// didn't say of which item.)
#[test]
fn no_key_discards_a_draft_and_the_question_names_it() {
    const NAME: &str = "draft_test::no_key_discards_a_draft_and_the_question_names_it";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let (one, other) = (new_login(&main, "one", "first"), new_login(&main, "other", "first"));
    for new in [false, true] {
        if new {
            app().command("new:Login");
        } else {
            edit(&mut app(), &one, |_| ());
        }
        draft(&mut app(), |e| e.title = "typed".into());
        for key in ["enter", "escape", "close"] {
            app().select(Some(other.clone()));
            node_everywhere(&main, if new { "Discard the new item?" } else { "Discard the changes to “one”?" });
            let buttons: Vec<_> = everywhere(|n: &UiNode| n.role == "Button" && matches!(n.name.as_deref(), Some("Discard" | "Keep Editing"))).into_iter().map(|n| (n.x, n.name.unwrap())).collect();
            assert!(matches!(buttons.as_slice(), [(a, first), (b, last)] if a < b && first == "Discard" && last == "Keep Editing"), "{buttons:?}");
            press_question(&main, key);
            assert_eq!(app().editor.as_ref().map(|e| e.title.clone()).as_deref(), Some("typed"), "{key} dropped the draft (a new item's: {new})");
        }
        app().cancel_editor();
    }
    // Beside a new item, the row still selected is one to go to like any
    // other.
    app().select(Some(one.clone()));
    app().command("new:Login");
    draft(&mut app(), |e| e.title = "typed".into());
    click(&main, &node(&main, "the row selected", |n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with("one"))));
    drawn(&main, |_| ());
    assert!(app().discarding.is_some(), "a click on the item selected does nothing");
    node_everywhere(&main, "Discard the new item?");
    click_everywhere(named("Button", "Discard"));
    until(&main, "the new item given up", |a| a.editor.is_none() && a.discarding.is_none());
    assert_eq!(app().selected.as_ref(), Some(&one));
}

/// (Faults: a question that was up when a new item was added still said
/// "Discard the new item?", though only what was typed after Add would go; and
/// one asked before the Add was answered named the item as if it were added,
/// though the Add can fail and Discard closes the only editor that has it.)
#[test]
fn the_question_is_about_what_discard_would_lose_by_then() {
    const NAME: &str = "draft_test::the_question_is_about_what_discard_would_lose_by_then";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let other = new_login(&main, "other", "first");
    let held = Held::new();
    let leave = || app().select(Some(other.clone()));
    // A new item, Add pressed on it as `title` and more typed after that.
    let add = |title: &str| {
        draft(&mut app(), |e| (e.title, e.notes) = (title.into(), String::new()));
        app().save_editor();
        draft(&mut app(), |e| (e.title, e.notes) = ("later".into(), "later".into()));
        leave();
    };
    app().command("new:Login");
    draft(&mut app(), |e| e.title = "fresh".into());
    leave();
    node_everywhere(&main, "Discard the new item?");
    press_question(&main, "enter");
    add("fresh");
    node_everywhere(&main, "Discard the new item?");
    // It couldn't be added: the question that is up is still about all of it,
    // and all of it is still there.
    held.refuses();
    drawn(&main, |_| ());
    node_everywhere(&main, "Discard the new item?");
    press_question(&main, "enter");
    assert_eq!(app().editor.as_ref().map(|e| (e.title.clone(), e.notes.clone())), Some(("later".into(), "later".into())));
    // Added with the question up: Discard takes back what came after.
    add("fresh");
    held.go_on(&main, "it added", |a| a.items.iter().any(|i| i.title == "fresh"));
    node_everywhere(&main, "Discard the changes to “fresh”?");
    click_everywhere(named("Button", "Discard"));
    until(&main, "the changes given up", |a| a.editor.is_none() && a.discarding.is_none());
    {
        let a = app();
        let fresh = a.items.iter().find(|i| i.title == "fresh").map(|i| i.id.clone()).unwrap();
        assert_eq!((stored(&a, &fresh).1.as_str(), a.selected.as_ref()), ("", Some(&other)));
    }
    // Added with no title and only the start of an address: it has a name.
    app().command("new:Login");
    draft(&mut app(), |e| e.websites[0].url = "www.".into());
    add("");
    held.go_on(&main, "it added", |a| a.editor.as_ref().is_some_and(|e| e.saved_title().is_some()));
    node_everywhere(&main, "Discard the changes to “Untitled Login”?");
    press_question(&main, "enter");
    app().cancel_editor();
    // Nothing typed after Add, but no answer in time.
    app().command("new:Login");
    draft(&mut app(), |e| e.title = "slow".into());
    app().save_editor();
    leave();
    let due = app().going.as_ref().unwrap().1;
    app().tick_at(due);
    node_everywhere(&main, "Discard the new item?");
    // Discarded before the answer, and added after all: as it was at Add, with
    // the person where they were going.
    press_question(&main, "enter");
    draft(&mut app(), |e| e.notes = "later".into());
    leave();
    node_everywhere(&main, "Discard the new item?");
    click_everywhere(named("Button", "Discard"));
    until(&main, "the editor closed", |a| a.editor.is_none() && a.discarding.is_none());
    held.go_on(&main, "it added", |a| a.items.iter().any(|i| i.title == "slow"));
    let a = app();
    let slow = a.items.iter().find(|i| i.title == "slow").map(|i| i.id.clone()).unwrap();
    assert_eq!((stored(&a, &slow).1.as_str(), a.selected.as_ref(), a.editor.is_none()), ("", Some(&other), true));
}

/// (Fault: a double click on another item's row asked about the changes, or
/// waited for their Save, at its first click, and opened the website of the item
/// being left at its second.)
#[test]
fn a_double_click_on_another_item_opens_no_website_of_the_one_being_left() {
    const NAME: &str = "draft_test::a_double_click_on_another_item_opens_no_website_of_the_one_being_left";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    // (What opens a website here does nothing.)
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    std::fs::create_dir_all(home.join("applications")).unwrap();
    std::fs::write(home.join("applications/nothing.desktop"), "[Desktop Entry]\nType=Application\nName=Nothing\nExec=/usr/bin/true %u\nMimeType=x-scheme-handler/https;\n").unwrap();
    std::fs::write(home.join("mimeapps.list"), "[Default Applications]\nx-scheme-handler/https=nothing.desktop\n").unwrap();
    let (one, other) = (new_login(&main, "one", "first"), new_login(&main, "other", "first"));
    // What the status line says is opened by a double click on the row of
    // `title`, `meanwhile` coming before the button is let go the second time.
    let double_with = |title: &'static str, meanwhile: &dyn Fn()| {
        app().status.clear();
        let row = node(&main, "the row", move |n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with(title)));
        let at = middle(&row);
        for (down, clicks) in [(true, 1), (false, 1), (true, 2), (false, 2)] {
            if (down, clicks) == (false, 2) {
                meanwhile();
                drawn(&main, |_| ());
            }
            drawn(&main, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Modifiers::default(), clicks)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            drawn(&main, |_| ());
        }
        Some(status(&app())).filter(|s| s.starts_with("Opening")).unwrap_or_default()
    };
    let double = |title: &'static str| double_with(title, &|| ());
    app().select(Some(one.clone()));
    assert_eq!(double("other"), "Opening other.example");
    // Asked about an item's changes, or a new item beside its own row.
    edit(&mut app(), &one, |e| e.notes = "typed".into());
    assert_eq!(double("other"), "", "with the question about its changes up");
    press_question(&main, "enter");
    app().cancel_editor();
    app().command("new:Login");
    draft(&mut app(), |e| e.title = "typed".into());
    assert_eq!(double("one"), "", "with the question about a new item up");
    press_question(&main, "enter");
    app().cancel_editor();
    // Its Save waited for: then the other one is there, and has its own.
    let held = Held::new();
    edit(&mut app(), &one, |e| e.notes = "typed".into());
    app().save_editor();
    assert_eq!(double("other"), "", "while its Save is waited for");
    held.go_on(&main, "it saved", |a| a.editor.is_none());
    assert_eq!(app().selected.as_ref(), Some(&other));
    assert_eq!(double("other"), "Opening other.example");
    // The Save refused while the button is down the second time: they stay
    // with the item, to choose which notes to keep.
    app().select(Some(one.clone()));
    edit(&mut app(), &one, |e| e.notes = "typed again".into());
    app().save_editor();
    assert_eq!(double_with("other", &|| held.sends_back(|i| i.notes = "elsewhere".into())), "", "with its Save refused before the button is let go");
    assert!(app().editor.is_some() && !app().on_the_way());
}

/// (Fault: an editor knew its vault by its place in the list: once a sync
/// had put another above it, Save moved the item there, into a vault shared
/// with others perhaps.)
#[test]
fn a_draft_is_saved_in_its_vault_wherever_that_is_in_the_list() {
    const NAME: &str = "draft_test::a_draft_is_saved_in_its_vault_wherever_that_is_in_the_list";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    let own = app().vaults[0].id.clone();
    app().store.send(Job::CreateVault { title: "Shared".into(), description: String::new() });
    until(&main, "another vault", |a| a.vaults.len() == 2);
    // The list as a sync that puts the other one first tells it.
    let other_first = |a: &mut Passwords| {
        let (mut vaults, accounts) = (a.vaults.clone(), a.vault_accounts.clone());
        vaults.sort_by_key(|v| v.id == own);
        a.apply_reply(Reply::Vaults { vaults, accounts, renamed: HashMap::new() });
    };
    {
        let mut a = app();
        edit(&mut a, &id, |e| e.notes = "typed".into());
        other_first(&mut a);
        a.save_editor();
    }
    let of = id.clone();
    until(&main, "the notes saved", move |a| a.editor.is_none() && stored(a, &of).1 == "typed");
    assert_eq!(app().details[&id].vault_id, own, "Save moved the item");
    // A new item's vault deleted meanwhile: it goes where New Item would
    // put it.
    let shared = app().vaults.iter().find(|v| v.id != own).unwrap().id.clone();
    {
        let mut a = app();
        a.command("new:Login");
        draft(&mut a, |e| (e.title, e.vault_id) = ("new".into(), shared.clone()));
        a.store.send(Job::DeleteVault { id: shared.clone() });
    }
    until(&main, "the vault deleted", |a| a.vaults.len() == 1);
    app().save_editor();
    until(&main, "the new item", |a| a.editor.is_none());
    let a = app();
    assert_eq!(a.items.iter().find(|i| i.title == "new").map(|i| &i.vault_id), Some(&own));
}

/// (Faults: an item put in the Archive elsewhere closed the editor open on
/// it, changes and all, and any save of an archived item listed it as one
/// that isn't.)
#[test]
fn a_draft_stays_when_its_item_is_archived_and_is_saved_there() {
    const NAME: &str = "draft_test::a_draft_stays_when_its_item_is_archived_and_is_saved_there";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    let id = new_login(&main, "bank", "first");
    {
        let mut a = app();
        edit(&mut a, &id, |e| e.notes = "typed".into());
        a.store.send(Job::ArchiveItems { targets: vec![undo::Target::from(a.overview(&id).unwrap())], tag: None });
    }
    let archived = |a: &Passwords, id: &str| a.overview(id).is_some_and(|o| o.state == ItemState::Archived);
    let of = id.clone();
    until(&main, "the item archived", move |a| archived(a, &of));
    assert_eq!(app().editor.as_ref().map(|e| e.notes.clone()).as_deref(), Some("typed"), "the draft went with it");
    app().save_editor();
    let of = id.clone();
    until(&main, "the notes saved", move |a| a.editor.is_none() && stored(a, &of).1 == "typed");
    assert!(archived(&app(), &id), "saved, it is out of the Archive");
}

/// (Fault: a password shown in one item was shown in the next one selected
/// too, when a deletion or a browser's save selected it.)
#[test]
fn a_secret_shown_in_one_item_stays_hidden_in_the_next() {
    const NAME: &str = "draft_test::a_secret_shown_in_one_item_stays_hidden_in_the_next";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    // (The pointer on its row, where Show is then.)
    let show = || {
        let at = middle(&node(&main, "the password", named("Label", "password")));
        drawn(&main, move |cx| cx.headless_move(at, None, Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
        press_button(&main, "Show");
        node(&main, "Hide", named("Button", "Hide"));
    };
    let hidden = |title: &'static str| {
        node(&main, title, named("Heading", title));
        node(&main, "the password's row, with the pointer on it", |n| n.role == "Button" && matches!(n.name.as_deref(), Some("Show" | "Hide"))).name.as_deref() == Some("Show")
    };
    new_login(&main, "one", "first");
    show();
    let two = new_login(&main, "two", "second");
    assert!(hidden("two"), "the login a browser saved is shown");
    show();
    let target = undo::Target::from(app().overview(&two).unwrap());
    app().store.send(Job::DeleteItems { targets: vec![target], tag: None });
    assert!(hidden("one"), "the item selected in place of one deleted is shown");
}

/// (Fault: a copy the display refuses, as it does while another app has the
/// pointer and the keyboard, was said to be on the clipboard.)
#[test]
fn a_refused_copy_is_never_said_to_be_on_the_clipboard() {
    const NAME: &str = "draft_test::a_refused_copy_is_never_said_to_be_on_the_clipboard";
    let Some(main) = start_own(NAME, [1000, 700]) else { return };
    new_login(&main, "bank", "first");
    clipboard::headless_refuse(true);
    {
        // (Nothing is said before the display has answered, and that isn't
        // waited for. The answer waits for this lock.)
        let mut a = app();
        a.status.clear();
        a.command("copy:password");
        assert_eq!(status(&a), "");
    }
    until(&main, "that it wasn't copied", |a| status(a) == "“password” couldn’t be copied: another app was in use.");
    clipboard::headless_refuse(false);
    app().command("copy:password");
    until(&main, "that it was", |a| status(a).starts_with("Copied the password."));
    // What is no secret is asked of the same display.
    for (command, refused, taken) in [
        ("copy:username", "“username” couldn’t be copied: another app was in use.", "Copied the username."),
        ("copy:reference", "“reference” couldn’t be copied: another app was in use.", "Copied the reference to “bank”’s password."),
    ] {
        for (refuse, says) in [(true, refused), (false, taken)] {
            clipboard::headless_refuse(refuse);
            {
                let mut a = app();
                a.status.clear();
                a.command(command);
                assert_eq!(status(&a), "", "{command} is said to be done before the display has answered");
            }
            until(&main, says, move |a| status(a) == says);
        }
    }
}

/// What each side added to or took out of the lists of an item, and what
/// each named anew, comes together without a question; a value cleared
/// elsewhere leaves the one typed, and one taken out here that changed
/// elsewhere comes back.
#[test]
fn an_item_saved_over_a_newer_one_has_what_each_side_changed() {
    let site = |host: &str| Website { url: format!("https://{host}.example"), label: "website".into(), autofill_behavior: onepassword::AutofillBehavior::AnywhereOnWebsite };
    let field = |id: &str, value: &str| ItemField::new(id, id, ItemFieldType::Text, value);
    let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    let base = Item {
        tags: list(&["both", "mine drops", "theirs drops"]),
        websites: vec![site("both"), site("mine-drops"), site("theirs-drops")],
        ..item("bank", ItemCategory::Login, ["cleared", "back", "gone", "named"].map(|id| field(id, "first")).into())
    };
    let mut mine = base.clone();
    mine.tags = list(&["both", "theirs drops", "mine adds"]);
    mine.websites = vec![site("both"), site("theirs-drops"), site("mine-adds")];
    mine.fields = vec![field("cleared", "typed"), field("named", "first"), field("mine", "typed")];
    mine.fields[1].title = "my name".into();
    let mut now = base.clone();
    now.tags = list(&["both", "mine drops", "theirs adds"]);
    now.websites = vec![site("both"), site("both"), site("mine-drops"), site("theirs-adds")];
    now.fields = vec![field("cleared", ""), field("back", "second"), field("gone", "first"), field("named", "second"), field("theirs", "second")];
    now.fields[3].title = "their name".into();
    (now.title, now.notes) = ("Theirs".into(), "saved".into());
    let got = merged(&base, &mine, &now).expect("nothing to ask");
    assert_eq!((got.title.as_str(), got.notes.as_str()), ("Theirs", "saved"));
    assert_eq!(got.tags, ["both", "theirs adds", "mine adds"]);
    assert_eq!(got.websites, [site("both"), site("mine-adds"), site("both"), site("theirs-adds")]);
    let fields: Vec<_> = got.fields.iter().map(|f| (f.id.as_str(), f.title.as_str(), f.value.as_str())).collect();
    assert_eq!(fields, [("cleared", "cleared", "typed"), ("back", "back", "second"), ("named", "my name", "second"), ("mine", "mine", "typed"), ("theirs", "theirs", "second")]);
}
