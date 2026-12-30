use super::*;

/// What the found rows are: a group's name, or a shortcut's id.
fn names(rows: &[Row], found: &[usize]) -> Vec<&'static str> {
    found
        .iter()
        .map(|&i| match &rows[i] {
            Row::Group(g) => *g,
            Row::Shortcut(e) => e.id,
            Row::Fixed(f) => f.id,
            Row::Command(..) => "command",
        })
        .collect()
}

/// A command recorded on a German keyboard is named by it once German
/// loads. Shortcuts, open all the while, shows it on the key that types ß
/// and can change it. It showed the old name, and refused every change
/// because "the commands changed". Until then it waits for German under
/// any name, but not with keys typed now: they are named already, though
/// they are called what the old ones were. Another command, whose program
/// is gone, takes no shortcut's keys. Which shortcuts have none isn't worked
/// out again for each letter that is typed in the search field. A change
/// that app_server refuses because it has other commands by then says so,
/// and app_server is told which ones the change was made of, to know.
/// Where German was loaded since the pane read them, that is no other
/// command, and the change is saved. So it is where nobody said, once a new
/// command was saved, what app_server had made of it. Where an earlier
/// app_server didn't say which keys wait, and this one does since, they go
/// on waiting but for those the person types again. An earlier app_server
/// saves whatever it is sent, so it isn't sent a change of other commands.
#[test]
fn a_command_named_anew_can_be_changed() {
    use olo_kit::{KeyDownEvent, Keystroke, WindowOptions, lint};
    use olo_protocol::{Event, EventKind, KeyboardLayouts, Reply, Request, SOCKET_ENV};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::{UnixListener, UnixStream},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
    };

    let home = tempfile::tempdir().unwrap();
    let ran = lint::own_program_with("shortcuts::tests::a_command_named_anew_can_be_changed", |command| {
        command.env("HOME", home.path()).env(SOCKET_ENV, home.path().join("app_server.sock"));
    });
    if ran.is_some() {
        return;
    }
    // A stand-in for app_server, with one command.
    let command = |name: &str, keys: &str| CommandShortcut { name: name.into(), command: "gone".into(), keys: vec![keys.into()], ..Default::default() };
    let waiting = |name: &str| CommandShortcut {
        recorded_on: Some(vec![shortcuts::KeysOn { layout: "de".into(), variant: String::new(), keys: "Cmd+Minus".into(), ..Default::default() }]),
        ..command(name, "Cmd+Minus")
    };
    let gone = || CommandShortcut { recorded_on: Some(Vec::new()), ..command("Gone", "Shift+Cmd+7") };
    let commands = Arc::new(Mutex::new(vec![waiting("Speak"), gone()]));
    // What app_server has named the keys that waited.
    let named = [(waiting("").recorded_on.unwrap().remove(0), "Cmd+Key4108".to_owned())];
    // What there is instead by the time a change comes.
    let others: Arc<Mutex<Option<Vec<CommandShortcut>>>> = Default::default();
    // The keys that were typed for the last change.
    let recorded: Arc<Mutex<Vec<String>>> = Default::default();
    // Whether it hangs up once it has saved the next one.
    static HANGS_UP: AtomicBool = AtomicBool::new(false);
    static CANNOT_READ: AtomicBool = AtomicBool::new(false);
    // (/ is on 7 with Shift.)
    fn settings() -> Settings {
        let mut settings = Settings::default();
        settings.keyboard.record("overview", "Cmd+Slash".parse().ok());
        settings
    }
    type Listener = (Vec<EventKind>, UnixStream);
    let told: Arc<Mutex<Vec<Listener>>> = Default::default();
    let (heard, hears) = mpsc::channel();
    let (records, recording) = mpsc::channel();
    let listener = UnixListener::bind(std::env::var_os(SOCKET_ENV).unwrap()).unwrap();
    let (theirs, listeners, file, keys) = (commands.clone(), told.clone(), others.clone(), recorded.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let (commands, told, heard, records, file, typed) = (theirs.clone(), listeners.clone(), heard.clone(), records.clone(), file.clone(), keys.clone());
            let named = named.clone();
            std::thread::spawn(move || {
                let mut answers = stream.try_clone().unwrap();
                let mut hangs_up = false;
                for request in BufReader::new(stream).lines().map_while(Result::ok).map(|line| serde_json::from_str::<Request>(&line).unwrap()) {
                    let mut listens = Vec::new();
                    let reply = match request {
                        Request::SubscribeTo { events } => {
                            listens = events;
                            Reply::Ok
                        }
                        Request::GetSettings => Reply::Settings { settings: settings() },
                        Request::RecordShortcut { .. } => {
                            let _ = records.send(());
                            Reply::Ok
                        }
                        Request::KeyboardLayouts => {
                            let _ = heard.send(());
                            Reply::KeyboardLayouts(KeyboardLayouts::default())
                        }
                        Request::Commands if hangs_up => return,
                        Request::Commands => Reply::Commands { commands: commands.lock().unwrap().clone() },
                        Request::SetCommands { .. } if CANNOT_READ.swap(false, Ordering::SeqCst) => Reply::Error { message: "Cannot read command shortcuts from /settings/commands.json".into() },
                        Request::SetCommands { commands: mut next, was, recorded } => {
                            *typed.lock().unwrap() = recorded;
                            let mut commands = commands.lock().unwrap();
                            if let Some(others) = file.lock().unwrap().take() {
                                *commands = others;
                            }
                            let earlier = commands.iter().all(|c| c.recorded_on.is_none());
                            let mut was = was.unwrap();
                            if was != *commands {
                                shortcuts::name_as(&mut was, &named);
                                shortcuts::name_as(&mut next, &named);
                            }
                            if earlier || was == *commands {
                                let had = std::mem::replace(&mut *commands, next);
                                // (What a command doesn't say is as it was.)
                                for c in commands.iter_mut().filter(|c| !earlier && c.recorded_on.is_none()) {
                                    let had = had.iter().find(|had| had.name == c.name && had.command == c.command);
                                    let waited = had.iter().flat_map(|had| had.recorded_on.iter().flatten());
                                    c.recorded_on = Some(waited.filter(|r| c.keys.contains(&r.keys)).cloned().collect());
                                }
                                hangs_up = HANGS_UP.swap(false, Ordering::SeqCst);
                                Reply::Ok
                            } else {
                                Reply::Error { message: "not saved".into() }
                            }
                        }
                        _ => Reply::Error { message: "not here".into() },
                    };
                    let _ = writeln!(answers, "{}", serde_json::to_string(&reply).unwrap());
                    // (Never before that answer.)
                    if !listens.is_empty() {
                        let records_too = listens.contains(&EventKind::ShortcutRecorded);
                        told.lock().unwrap().push((listens, answers.try_clone().unwrap()));
                        if records_too {
                            let _ = records.send(());
                        }
                    }
                }
            });
        }
    });
    // (The settings are as they were: its program is missing, so it has
    // no keys that programs are told of.)
    let say = |event: Event| {
        let kind = event.kind().unwrap();
        let line = serde_json::to_string(&Reply::Event { event }).unwrap();
        for (_, stream) in told.lock().unwrap().iter_mut().filter(|(kinds, _)| kinds.contains(&kind)) {
            writeln!(stream, "{line}").unwrap();
        }
    };
    let tell = || say(Event::SettingsChanged { settings: settings() });

    keyboard::STAND_IN.store(true, Ordering::Relaxed);
    letters::set_current(letters::Letters::of(olo_kit::keyboard_layout("de", "").unwrap()));
    let (opened, opens) = mpsc::channel();
    let _ended = lint::program_that_ends(move |app| {
        crate::set_for_tests(crate::Prefs { settings: Some(settings()), server: Server::start(olo_kit::proxy()), ..crate::lint::fresh_prefs() });
        let panel = crate::panel::Panel::Keyboard;
        let (width, height) = PanelView::design(panel);
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), width, height), move |cx| PanelView::new(panel, settings(), cx));
        window.messenger().send(crate::PanelMsg::Show { tab: Some("Shortcuts".into()), group: None, name: None });
        let messenger = window.messenger();
        olo_kit::message_handler(app, move |_, _| {
            messenger.send(crate::PanelMsg::Redraw);
        });
        opened.send(window).unwrap();
    });
    let window = opens.recv_timeout(lint::HANG_GUARD).unwrap();
    // Until the pane has asked since each of app_server's `changes`.
    let asked = |changes: u64| {
        lint::until_drawn(&window, "the commands", move |v, _| {
            let commands = &keyboard::state_of(v).unwrap().shortcuts.commands;
            commands.loaded && !commands.busy && commands.seen == changes
        });
    };
    let shows = |text: &'static str| lint::drawn(&window, move |cx| cx.agent_nodes().iter().any(|n| [&n.name, &n.value].into_iter().flatten().any(|t| t.contains(text))));
    // Whether the field with the keyboard has `text`.
    fn typing(cx: &olo_kit::WindowCx, text: &str) -> bool {
        cx.agent_nodes().iter().any(|n| n.focused && n.value.as_ref().is_some_and(|value| value.as_ref() == text))
    }
    hears.recv_timeout(lint::HANG_GUARD).unwrap();
    recording.recv_timeout(lint::HANG_GUARD).expect("Preferences listens for keys that are recorded");
    tell();
    hears.recv_timeout(lint::HANG_GUARD).unwrap();
    asked(2);
    assert!(shows("Speak") && !shows("⌘ß"), "with its old name");
    let (tx, rx) = mpsc::channel();
    window.update(move |v, _| {
        let st = &keyboard::state_of(v).unwrap().shortcuts;
        tx.send(idle(Whose::Entry("overview"), &"Cmd+Slash".parse().unwrap(), &st.shadowed, &st.commands.rows)).unwrap();
    });
    assert_eq!(rx.recv_timeout(lint::HANG_GUARD).unwrap(), None, "why Overview is dim");
    // (Worked out again, it is somewhere else: the one before goes last.)
    let worked_out = |text: &'static str| {
        window.update(move |v, cx| keyboard::state_of(v).unwrap().shortcuts.search.update(cx, |search, cx| search.choose(text, cx)));
        lint::until_drawn(&window, "what is searched for", move |v, _| keyboard::state_of(v).unwrap().shortcuts.shown_for.as_ref().is_some_and(|(shown, ..)| shown == text));
        let (tx, rx) = mpsc::channel();
        window.update(move |v, _| tx.send(Rc::as_ptr(&keyboard::state_of(v).unwrap().shortcuts.shadowed) as usize).unwrap());
        rx.recv_timeout(lint::HANG_GUARD).unwrap()
    };
    let before = worked_out("");
    assert_eq!(worked_out("over"), before, "every shortcut was weighed again");
    assert_eq!(worked_out(""), before);

    let press = |key: &'static str, key_char: Option<&'static str>| {
        let (tx, rx) = mpsc::channel();
        window.update(move |_, cx| {
            let keystroke = Keystroke { key: key.to_lowercase(), key_char: key_char.map(Into::into), ..Default::default() };
            tx.send(cx.headless_key_event(KeyDownEvent { keystroke, is_held: false })).unwrap();
        });
        rx.recv_timeout(lint::HANG_GUARD).unwrap().recv_timeout(lint::HANG_GUARD).unwrap();
    };
    // `then`: what the field has by then.
    let types_in = |key: &'static str, then: &'static str| {
        press(key, Some(key));
        lint::until_drawn(&window, "what was typed", move |_, cx| typing(cx, then));
    };
    let types = |key: &'static str| types_in(key, key);
    // The first one's name, `was`, is typed over.
    let name = |was: &'static str, key: &'static str| {
        window.update(|v, cx| keyboard::state_of(v).unwrap().shortcuts.commands.open(Some(0), cx));
        assert!(lint::drawn(&window, move |cx| typing(cx, was)), "its name to type over");
        types(key);
    };
    let saved = || {
        crate::lint::click(&window, "Button", "Save");
        lint::until_drawn(&window, "the answer", |v, _| {
            let commands = &keyboard::state_of(v).unwrap().shortcuts.commands;
            commands.editor.is_none() || commands.error.is_some()
        });
        assert!(shows("Return edits the selected shortcut."), "the list again");
        commands.lock().unwrap().clone()
    };
    name("Speak", "M");
    assert_eq!(saved(), [waiting("M"), gone()], "with another name");
    assert_eq!(*recorded.lock().unwrap(), [""; 0], "no keys were typed");
    let types_keys = |keys: &str| {
        crate::lint::click(&window, "Button", "Record");
        recording.recv_timeout(lint::HANG_GUARD).unwrap();
        say(Event::ShortcutRecorded { keys: Some(keys.into()) });
        lint::until_drawn(&window, "the keys", |v, _| !keyboard::state_of(v).unwrap().shortcuts.commands.recording());
    };
    // ⌫ takes its keys away, and then they are typed.
    name("M", "N");
    types_keys("");
    types_keys("Cmd+Minus");
    assert_eq!(saved(), [CommandShortcut { recorded_on: Some(Vec::new()), ..command("N", "Cmd+Minus") }, gone()], "recorded again");

    let by_now = |name: &str, keys: &str| CommandShortcut { recorded_on: Some(Vec::new()), ..command(name, keys) };
    *commands.lock().unwrap() = vec![by_now("Speak", "Cmd+Key4108")];
    tell();
    asked(3);
    assert!(shows("⌘ß"), "named anew");
    name("Speak", "N");
    types_keys("Cmd+Key4108");
    assert_eq!(saved(), [by_now("N", "Cmd+Key4108")]);
    assert_eq!(*recorded.lock().unwrap(), ["Cmd+Key4108"], "typed again, and called the same");
    // Nobody has said yet that it is.
    *commands.lock().unwrap() = vec![waiting("N")];
    tell();
    asked(4);
    *commands.lock().unwrap() = vec![by_now("N", "Cmd+Key4108")];
    name("N", "O");
    assert_eq!(saved(), [by_now("O", "Cmd+Key4108")], "named anew while it was changed");
    // A new one is saved, and app_server is gone before it says how.
    HANGS_UP.store(true, Ordering::SeqCst);
    window.update(|v, cx| keyboard::state_of(v).unwrap().shortcuts.commands.open(None, cx));
    assert!(shows("Program:"));
    types("Q");
    press("tab", None);
    types("x");
    types_keys("Cmd+F7");
    let new = CommandShortcut { command: "x".into(), ..by_now("Q", "Cmd+F7") };
    assert_eq!(saved(), [by_now("O", "Cmd+Key4108"), new.clone()]);
    assert!(!HANGS_UP.load(Ordering::SeqCst) && shows("Q"));
    name("O", "R");
    assert_eq!(saved(), [by_now("R", "Cmd+Key4108"), new], "after an answer that was lost");
    // app_server was an earlier one when they were read, and has been
    // upgraded since. The command gets another name and program, or the
    // same keys typed again.
    let kept = CommandShortcut { others: [("category".to_owned(), "book".into())].into(), ..waiting("N") };
    for (changes, typed) in [(5, false), (6, true)] {
        *commands.lock().unwrap() = vec![command("N", "Cmd+Minus")];
        tell();
        asked(changes);
        *commands.lock().unwrap() = vec![kept.clone()];
        if typed {
            window.update(|v, cx| keyboard::state_of(v).unwrap().shortcuts.commands.open(Some(0), cx));
            assert!(shows("Program:"));
            types_keys("Cmd+Minus");
            assert_eq!(saved(), [CommandShortcut { recorded_on: Some(Vec::new()), ..kept.clone() }], "typed again after the upgrade");
        } else {
            name("N", "S");
            press("tab", None);
            types_in("x", "gonex");
            assert_eq!(saved(), [CommandShortcut { name: "S".into(), command: "gonex".into(), ..kept.clone() }], "called something else after the upgrade");
        }
    }
    *commands.lock().unwrap() = vec![by_now("R", "Cmd+Key4108")];
    tell();
    asked(7);

    let refused = |reason| {
        crate::lint::click(&window, "Button", "Save");
        lint::until_drawn(&window, "the refusal", |v, _| {
            let commands = &keyboard::state_of(v).unwrap().shortcuts.commands;
            !commands.busy && commands.error.is_some()
        });
        assert!(shows(reason), "missing refusal: {reason}");
    };
    name("R", "P");
    CANNOT_READ.store(true, Ordering::SeqCst);
    refused("/settings/commands.json");
    assert!(!shows("Check the program and its arguments."));
    *others.lock().unwrap() = Some(vec![by_now("Restored", "Cmd+F9")]);
    let changed = "The commands changed. Cancel and open the shortcut again.";
    refused(changed);
    let theirs = vec![command("Restored", "Cmd+F9")];
    *commands.lock().unwrap() = theirs.clone();
    refused(changed);
    assert_eq!(*commands.lock().unwrap(), theirs, "an earlier app_server saved it over them");
}

/// The keys that get the person out of trouble can't be given to
/// another shortcut here, or taken from the one that has them. The line
/// under the list says why nothing changed, until another shortcut is
/// selected.
#[test]
fn keys_that_are_kept_are_refused_with_the_reason() {
    use olo_kit::words::tr;
    use olo_kit::{KeyDownEvent, Keystroke, WindowOptions, lint};
    use std::sync::mpsc;

    if lint::own_program("shortcuts::tests::keys_that_are_kept_are_refused_with_the_reason").is_some() {
        return;
    }
    let (tx, sent) = mpsc::channel();
    let server = Server::told_to(tx);
    let (opened, opens) = mpsc::channel();
    let theirs = server.clone();
    let _ended = lint::program_that_ends(move |_| {
        crate::set_for_tests(crate::Prefs { server: theirs, ..crate::lint::fresh_prefs() });
        let panel = crate::panel::Panel::Keyboard;
        let (width, height) = PanelView::design(panel);
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), width, height), move |cx| PanelView::new(panel, Settings::default(), cx));
        window.messenger().send(crate::PanelMsg::Show { tab: Some("Shortcuts".into()), group: None, name: None });
        opened.send(window).unwrap();
    });
    let window = opens.recv_timeout(lint::HANG_GUARD).unwrap();
    let state = |ready: fn(&State) -> bool| lint::until_drawn(&window, "the shortcuts", move |v, _| keyboard::state_of(v).is_some_and(|k| ready(&k.shortcuts)));
    let shows = |text: String| lint::drawn(&window, move |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == text)));
    // The one shortcut called this, opened as Return opens it.
    let open = |title: &'static str| {
        window.update(move |v, cx| keyboard::state_of(v).unwrap().shortcuts.search.update(cx, |search, cx| search.choose(title, cx)));
        lint::until_drawn(&window, "the shortcut", move |v, _| keyboard::state_of(v).unwrap().shortcuts.shown_for.as_ref().is_some_and(|(text, ..)| text == title));
        crate::lint::click(&window, "Row", title);
        if title == "Show or Hide Quick Terminal" {
            assert!(shows(tr("Return edits the shortcut for the desktop’s Rex profile.").to_owned()));
        }
        let (tx, rx) = mpsc::channel();
        window.update(move |_, cx| tx.send(cx.headless_key_event(KeyDownEvent { keystroke: Keystroke { key: "enter".into(), ..Default::default() }, is_held: false })).unwrap());
        rx.recv_timeout(lint::HANG_GUARD).unwrap().recv_timeout(lint::HANG_GUARD).unwrap();
    };
    let record = |title: &'static str, keys: &str| {
        open(title);
        state(|st| st.recording.is_some());
        server.records(Some(keys));
        window.messenger().send(crate::PanelMsg::Redraw);
        state(|st| st.recording.is_none());
    };
    state(|st| st.shown_for.is_some());
    let deskbar = "Hide or show Deskbar";
    let typing = olo_kit::tr!("Keys that type are kept for typing. Add {}, {} or {}.", "⌃", "⌥", "⌘");
    for (keys, why) in [
        ("Ctrl+Alt+F5", olo_kit::tr!("{} is kept for switching to a text console. Choose other keys.", "⌃⌥ F5")),
        ("Ctrl+Alt+Cmd+Escape", olo_kit::tr!("{} is kept for “Release keyboard capture”. Choose other keys.", "⌃⌥⌘ Esc")),
        ("Ctrl+Shift+Cmd+Delete", olo_kit::tr!("{} is kept for Olo Rescue. Choose other keys.", "⌃⇧⌘⌦")),
        ("Shift+Q", typing.clone()),
    ] {
        record(deskbar, keys);
        assert!(shows(why), "{keys}");
    }
    // A German keyboard's ß, which goes by its place, types too.
    olo_protocol::letters::set_current(olo_protocol::letters::Letters::of(olo_kit::keyboard_layout("de", "").expect("this computer has no layout de")));
    record("Release keyboard capture", "Key4108");
    assert!(shows(typing));
    olo_protocol::letters::set_current(Default::default());
    record("Release keyboard capture", "");
    assert!(shows(olo_kit::tr!("“Release keyboard capture” always needs keys. It still has {}.", "⌃⌥⌘ Esc")));
    assert!(sent.try_recv().is_err(), "a refusal changed the settings");
    // Olo Rescue's say so too, and wait for no keys.
    open("Olo Rescue");
    let rescue = olo_kit::tr!("{}, can’t be changed", tr("Olo Rescue"));
    assert!(shows(tr(FIXED_KEYS).to_owned()) && shows(format!("{rescue}  ⌃⇧⌘⌫")));
    state(|st| st.recording.is_none() && st.note.is_some());
    // Release is changed as any other is, by one chord.
    record("Release keyboard capture", "Ctrl+Cmd+D");
    assert!(shows(olo_kit::tr!("{} was taken from “{}”.", "⌃⌘D", tr(deskbar))));
    let profile = sent.recv_timeout(lint::HANG_GUARD).unwrap().unwrap().keyboard.profile;
    assert_eq!((profile.shortcuts[RELEASE].as_slice(), profile.shortcuts["toggle-deskbar"].len()), (&["Ctrl+Cmd+D".to_owned()][..], 0));
    let second = lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == tr("Add a Second Key"))).unwrap().enabled);
    assert!(!second, "its keys would do nothing");

    // Keep this same Keyboard panel open across both changes.
    // Disabling OTalk while recording cannot apply the waiting key.
    const QUICK: &str = "otalk-rex-quick-terminal";
    let enabled = |on| {
        olo_xdg::experimental::set_otalk_enabled(on);
        window.messenger().send(crate::PanelMsg::Redraw);
        lint::until_drawn(&window, "Quick Terminal visibility", move |v, _| {
            let st = &keyboard::state_of(v).unwrap().shortcuts;
            st.rows.iter().any(|r| matches!(r, Row::Shortcut(e) if e.id == QUICK)) == on && st.recording.is_none()
        });
    };
    enabled(false);
    enabled(true);
    open("Show or Hide Quick Terminal");
    state(|st| st.recording == Some(QUICK));
    enabled(false);
    assert!(sent.try_recv().is_err(), "hiding a pending shortcut edited the profile");
    enabled(true);
    record("Show or Hide Quick Terminal", "Ctrl+F12");
    let profile = sent.recv_timeout(lint::HANG_GUARD).unwrap().unwrap().keyboard.profile;
    assert_eq!(profile.shortcuts[QUICK], ["Ctrl+F12"]);
    enabled(false);
}

#[test]
fn search_narrows_the_list() {
    let rows = rows();
    let mut s = Settings::default();
    // A shortcut by its title: its group's heading, then only it.
    assert_eq!(names(&rows, &found(&rows, "left half", &s)), [shortcuts::HALVES, "tile-left"]);
    assert_eq!(names(&rows, &found(&rows, r#""left half""#, &s)), [shortcuts::HALVES, "tile-left"]);
    for text in ["-left", "halves -left"] {
        let hits = names(&rows, &found(&rows, text, &s));
        assert!(hits.contains(&"tile-right") && !hits.contains(&"tile-left"), "{text}");
    }
    // A group by its name: all of it, heading first.
    let rearrange: Vec<&str> = std::iter::once(shortcuts::REARRANGE).chain(SHORTCUTS.iter().filter(|i| i.group == shortcuts::REARRANGE).map(|i| i.id)).collect();
    assert_eq!(names(&rows, &found(&rows, "rearranging", &s)), rearrange);
    // By its keys as the profile has them, not as they came.
    let keys: Keys = "Ctrl+Alt+Shift+Cmd+Q".parse().unwrap();
    let label = Keys::labels(std::slice::from_ref(&keys), s.keyboard.profile.platform);
    assert!(found(&rows, &label, &s).is_empty());
    shortcuts::assign(&mut s.keyboard.profile, "tile-left", Some(keys));
    assert_eq!(names(&rows, &found(&rows, &label, &s)), [shortcuts::HALVES, "tile-left"]);
    // Written with ✦, it is found by its modifiers all the same.
    s.keyboard.profile.hyper.key = shortcuts::HyperKey::CapsLock;
    assert_eq!(Keys::labels_in(&[keys], &s.keyboard.profile), "✦⇧Q");
    assert_eq!(names(&rows, &found(&rows, &label, &s)), [shortcuts::HALVES, "tile-left"]);
    // Nothing, and everything.
    assert!(found(&rows, "zzzz", &s).is_empty());
    assert_eq!(found(&rows, "  ", &s).len(), rows.len());
}
