//! Ask for a Change as a person meets it: real windows, files and samples,
//! with Claude Code's part played by the one command that it has.

use std::{os::unix::fs::OpenOptionsExt as _, sync::mpsc, time::SystemTime};

use olo_kit::{
    TextInputEvent, View as _,
    agent::tree,
    commands::{self, UiNode},
    lint::{self, Lint},
    metrics as m, px, size,
    widgets::alert::AlertMessage,
};
use otalk_package::{Layer, Package, coordinate_activation};
use serde_json::json;

use super::*;
use crate::{
    Permission, ReviewWindow,
    agent::{Doing, Limit, Session, State, Step},
    drafts::{Owner, Panel},
    test_request::{Installed, alone, click, close, closed, finish, in_front, key, node, shows},
};

type Window = WindowHandle<Author>;

const WORDS: &str = "Say what each press does.";
const HINT: &str = "Each press adds one.";
const SHORTER: &str = "Say it in fewer words.";

fn open(counter: &Arc<Installed>, command: &str, restore: Option<super::super::Work>) -> Window {
    let actions = Actions { host: counter.clone(), hub: Proxy::new(|_| {}) };
    let window = super::super::open(&counter.profile, "counter", "Counter", command, restore, Some(actions));
    in_front(&window, true);
    window
}

fn on<R: Send + 'static>(window: &Window, f: impl FnOnce(&mut Author, &mut Cx<Author>) -> R + Send + 'static) -> R {
    lint::drawn(window, move |cx| cx.update_main_view(f).unwrap())
}

/// The person chooses a menu item.
fn command(window: &Window, name: &'static str) -> bool {
    on(window, move |a, cx| a.command(name, cx))
}

fn idle(window: &Window) {
    lint::until_drawn(window, "the end of a job", |a, _| a.request.is_none());
}

/// The person types into the form.
fn write(window: &Window) {
    lint::drawn(window, |cx| cx.headless_text_input(TextInputEvent::Insert(WORDS.into())));
    lint::until_drawn(window, "the words", |a, _| a.work.question.as_ref().is_some_and(|q| q.request.text == WORDS));
}

/// The person writes what should be different about the draft.
fn differs(window: &Window) {
    click(window, "Ask for Changes…");
    shows(window, "What should be different?");
    lint::drawn(window, |cx| cx.headless_text_input(TextInputEvent::Insert(SHORTER.into())));
    shows(window, SHORTER);
}

/// Ctrl+Return in the form, and the request that is there then. The person
/// has to install Claude Code before it can work on it.
fn ask(counter: &Installed, window: &Window) -> String {
    key(window, "ctrl-enter");
    shows(window, "Claude Code isn’t installed");
    let [(id, words)] = <[_; 1]>::try_from(counter.waiting()).unwrap();
    assert_eq!(words, WORDS);
    id
}

fn asked(counter: &Arc<Installed>) -> (Window, String) {
    let window = open(counter, "otalk-ask", None);
    shows(&window, "What should change in Counter?");
    write(&window);
    let question = ask(counter, &window);
    (window, question)
}

fn at(progress: Progress) -> State {
    State { progress, steps: Vec::new(), resets: None, reason: None, tab: false, elsewhere: false }
}

/// Claude Code's own terminal says how the request stands.
fn stands(a: &mut Author, state: State, cx: &mut Cx<Author>) {
    a.changes.work.attach(Session::shows(state, cx), None, cx);
    a.show(Mode::Asked, cx);
}

/// An agent can read the button `name` and its menu item. Neither that item
/// nor a click that reaches a window behind another does what a person does
/// with the button.
fn refused(counter: &Installed, window: &Window, item: Option<&str>, name: &str) {
    let stand = || (on(window, |a, cx| (a.changes.mode, a.changes.busy, a.changes.confirmation.is_some(), a.changes.work.state(cx).progress)), counter.waiting(), counter.revision());
    let before = stand();
    let program = std::process::id();
    let menus = commands::menus(program).unwrap().entries;
    match item {
        Some(item) => {
            assert!(menus.iter().any(|entry| entry.command == item && entry.enabled), "{name} is dimmed");
            assert!(!commands::invoke(program, item), "an agent chose {name}");
        }
        None => assert!(menus.iter().all(|entry| entry.label != name), "{name} is in a menu"),
    }
    finish(window);
    assert_eq!(stand(), before, "{name} from an agent");
    in_front(window, false);
    click(window, name);
    finish(window);
    assert_eq!(stand(), before, "{name} in a window behind another");
    in_front(window, true);
}

/// One press saves the words and asks, with the keyboard alone too. They
/// survive a computer without Claude Code, a closed window, a change of mind
/// and a full disk.
#[test]
fn one_press_saves_the_words_and_asks_claude_code() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    let window = open(&counter, "otalk-ask", None);
    shows(&window, "What should change in Counter?");
    write(&window);
    refused(&counter, &window, Some("ask-claude"), "Ask Claude Code");
    assert!(counter.waiting().is_empty());
    let question = ask(&counter, &window);
    close(&window);

    let window = open(&counter, "otalk-ask", None);
    shows(&window, "Your request is saved");
    refused(&counter, &window, Some("ask-claude"), "Ask Claude Code");
    key(&window, "enter");
    shows(&window, "Claude Code isn’t installed");
    assert_eq!(counter.waiting(), [(question, WORDS.to_owned())]);

    // The person installs it in another window.
    in_front(&window, false);
    std::fs::create_dir(home.join("bin"))?;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o755).open(home.join("bin/claude"))?;
    in_front(&window, true);
    shows(&window, "Your request is saved");

    refused(&counter, &window, Some("edit-request"), "Edit Request…");
    click(&window, "Edit Request…");
    shows(&window, "What should change in Counter?");
    assert!(counter.waiting().is_empty());
    let folder = counter.registry.active_path("counter")?.with_file_name("questions");
    std::fs::rename(&folder, folder.with_file_name("kept"))?;
    std::fs::write(&folder, "")?;
    key(&window, "tab");
    key(&window, "space");
    shows(&window, "Request not saved.");
    assert_eq!(on(&window, |a, cx| a.changes.page.read(cx).text().to_owned()), WORDS);
    close(&window);
    Ok(())
}

/// The page follows Claude Code while it works. Each kind of work has one row,
/// the newest one stays in view until the person scrolls back to read, and a
/// menu in the terminal gets the keyboard.
#[test]
fn the_page_follows_claude_code_while_it_works() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    counter.left_by_january(&format!("{WORDS} ").repeat(20), true)?;
    let window = open(&counter, "otalk-ask", None);
    lint::drawn(&window, |cx| cx.resize_window(size(px(400.0), px(340.0))));
    shows(&window, "Your request is saved");
    let working = |doing: &[Doing]| {
        let steps = doing.iter().map(|&doing| Step { doing, at: SystemTime::now(), turning: false }).collect();
        State { steps, tab: true, ..at(Progress::Working) }
    };
    let tell = |state: State| {
        on(&window, move |a, cx| {
            a.changes.work.session().unwrap().tell(state, cx);
            a.heard(Notice::Changed, cx);
        });
    };
    use Doing::{Checking, Correcting, Previewing, Sending, Starting, Writing};
    let mut doing = vec![Starting, Writing, Checking, Correcting, Checking, Correcting, Previewing];
    let first = working(&doing);
    on(&window, move |a, cx| stands(a, first, cx));
    shows(&window, "Looked at a preview");
    doing.push(Checking);
    tell(working(&doing));
    lint::until_drawn(&window, "one row for the checks, after the preview", |_, cx| {
        let rows: Vec<_> = tree(cx).nodes.into_iter().filter(|n| !n.offscreen && n.role == "Status").filter_map(|n| n.name).collect();
        rows.iter().filter(|name| *name == "Checked the draft").count() == 1 && rows.last().is_some_and(|name| name == "Checked the draft")
    });

    key(&window, "home");
    shows(&window, "Your request");
    doing.push(Sending);
    tell(working(&doing));
    finish(&window);
    assert!(lint::nodes(&window).iter().any(|n| n.offscreen && n.name.as_deref() == Some("Sending the draft")), "the page left what the person reads");

    tell(State { tab: true, ..at(Progress::Stopped(Reason::Limit(Limit::Menu))) });
    lint::until_drawn(&window, "the keyboard in the terminal", |a, cx| a.changes.work.session().is_some_and(|session| session.has_focus(cx)));
    close(&window);
    Ok(())
}

/// A draft arrives while the window is closed. The person tries it beside
/// the app as it is, turns it on with a click and can turn it off again, also
/// after an upgrade of OTalk.
#[test]
fn a_draft_stays_off_until_the_person_accepts_it() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    let (window, question) = asked(&counter);
    close(&window);
    counter.draft(&question, HINT);
    let (revision, source) = (counter.revision(), counter.source());

    let window = open(&counter, "otalk-ask", None);
    shows(&window, "Your draft is ready");
    node(&window, "the hint in the sample", |n| n.name.as_deref() == Some("hint") && n.value.as_deref() == Some(HINT));
    lint::until_drawn(&window, "Accept", |a, _| a.can_accept());
    // The person can press Return for the terminal as the draft arrives.
    key(&window, "enter");
    finish(&window);
    refused(&counter, &window, None, "Accept");
    click(&window, "Now");
    lint::until_drawn(&window, "the app as it is", |_, cx| {
        let nodes = tree(cx).nodes;
        let has = |name: &str| nodes.iter().any(|n| !n.offscreen && n.name.as_deref() == Some(name));
        has("total") && !has("hint")
    });
    assert_eq!(counter.revision(), revision);

    // What the person writes about the draft survives another look at it.
    differs(&window);
    key(&window, "escape");
    shows(&window, "Your draft is ready");
    click(&window, "Ask for Changes…");
    shows(&window, SHORTER);
    click(&window, "Back");
    shows(&window, "Your draft is ready");
    close(&window);
    let window = open(&counter, "otalk-ask", None);
    shows(&window, "Your draft is ready");
    click(&window, "Ask for Changes…");
    shows(&window, SHORTER);
    key(&window, "escape");
    shows(&window, "Your draft is ready");

    // A source editor can be too low for an example.
    lint::drawn(&window, |cx| cx.resize_window(size(px(640.0), px(300.0))));
    shows(&window, "Make this window taller to try the draft.");
    assert!(!lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("total")));
    click(&window, "Accept");
    shows(&window, "Your change is on");
    assert!(counter.source().contains(HINT));
    let state = on(&window, |a, cx| a.save_state(cx)).unwrap();
    close(&window);
    let Panel::Ask(work) = serde_json::from_str(&state)? else { panic!("{state}") };
    let window = open(&counter, "otalk-ask", Some(work));
    shows(&window, "Your change is on");
    refused(&counter, &window, Some("undo-change"), "Undo Change");
    click(&window, "Undo Change");
    shows(&window, "Your change is off");
    assert_eq!(counter.source(), source);
    click(&window, "Done");
    closed(&window);
    Ok(())
}

/// The app's window can refuse a draft that passed its checks. The app goes
/// back. The page keeps the reason, and Claude Code hears it.
#[test]
fn claude_code_hears_why_the_app_went_back() -> Result<()> {
    const REASON: &str = "Check the size setting on Text.";
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    coordinate_activation(|root, candidate| {
        let (registry, receipt) = (Registry::new(root), candidate.receipt().clone());
        Ok(Box::new(move |_| {
            registry.rendered(&receipt.id, &receipt.revision, false)?;
            anyhow::bail!(REASON)
        }))
    });
    let (window, question) = asked(&counter);
    let accept = |question: &str| {
        counter.draft(question, HINT);
        lint::until_drawn(&window, "Accept", |a, _| a.can_accept());
        click(&window, "Accept");
        shows(&window, REASON);
    };
    let revision = counter.revision();
    accept(&question);
    // The registry changed, so the window reads the draft again.
    on(&window, |a, cx| {
        let id = a.changes.read.clone().unwrap();
        a.review_changed(&id, cx);
    });
    idle(&window);
    shows(&window, REASON);
    click(&window, "Ask Again");
    shows(&window, "Claude Code isn’t installed");
    let [(again, words)] = <[_; 1]>::try_from(counter.waiting()).unwrap();
    assert!(again != question && words.contains(REASON), "{words}");

    // Another window can only say that it happened.
    accept(&again);
    assert_eq!(counter.revision(), revision);
    close(&window);
    let window = open(&counter, "otalk-ask", None);
    shows(&window, "Counter couldn’t run the draft.");
    assert!(on(&window, |a, cx| a.offers("ask-again", cx) && !a.can_accept()));
    close(&window);
    Ok(())
}

/// Stop and Decline ask first. Escape and Return keep the request.
#[test]
fn only_the_person_ends_a_request() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    let (window, _) = asked(&counter);
    let revision = counter.revision();
    let end = |item: &str, name: &str| {
        refused(&counter, &window, Some(item), name);
        let stand = || (on(&window, |a, _| (a.changes.mode, a.changes.confirmation.is_some(), a.request.is_some())), counter.waiting());
        let before = stand();
        let question = || {
            click(&window, name);
            on(&window, |a, _| a.changes.confirmation.as_ref().unwrap().alert.clone())
        };
        for keeps in ["escape", "enter"] {
            let alert = question();
            key(&alert, keeps);
            closed(&alert);
            assert_eq!(stand(), before, "{keeps} in the question of {name}");
        }
        question().messenger().send(AlertMessage::Choose(0));
    };

    on(&window, |a, cx| stands(a, at(Progress::Stopped(Reason::SignedOut)), cx));
    refused(&counter, &window, Some("sign-in"), "Sign In…");
    click(&window, "Sign In…");
    shows(&window, "Sign in to Claude Code");
    on(&window, |a, cx| stands(a, State { tab: true, ..at(Progress::Working) }, cx));
    end("stop-request", "Stop…");
    shows(&window, "What should change in Counter?");
    assert!(counter.waiting().is_empty());

    // The words are still in the form.
    let question = ask(&counter, &window);
    counter.draft(&question, HINT);
    shows(&window, "Your draft is ready");
    end("decline-draft", "Decline…");
    closed(&window);
    assert!(requests::standing(&counter.registry, "counter", &question, &revision)?.retired);
    assert_eq!(counter.revision(), revision);
    Ok(())
}

/// Accept is for the draft that the person has in front of them. A newer one
/// needs a moment, and one that another program edited can't be accepted
/// until it is as Claude Code sent it again.
#[test]
fn another_draft_is_not_accepted_by_a_click_meant_for_the_last() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    let (window, question) = asked(&counter);
    counter.draft(&question, "Press the button. ".repeat(30).trim_end());
    lint::until_drawn(&window, "the first draft", |a, _| a.can_accept());
    differs(&window);
    key(&window, "escape");
    // Three lines of its summary stay in view. Details has all of it.
    click(&window, "Details");
    shows(&window, "What changed");
    let draft = counter.draft(&question, HINT);
    let (send, offered) = mpsc::channel();
    lint::until_drawn(&window, "the newer draft", move |_, cx| {
        let nodes = tree(cx).nodes;
        let newer = nodes.iter().any(|n| n.value.as_ref().is_some_and(|said| said.starts_with("Claude Code sent a newer draft.")));
        if newer {
            let _ = send.send(nodes.iter().any(|n| n.name.as_deref() == Some("Accept") && n.enabled));
        }
        newer
    });
    assert!(!offered.recv()?);
    lint::until_drawn(&window, "Accept for the newer draft", |a, _| a.can_accept());
    // What the person wrote was about the first one.
    click(&window, "Ask for Changes…");
    shows(&window, "What should be different?");
    assert_eq!(on(&window, |a, cx| a.changes.revision.read(cx).text().to_owned()), "");
    key(&window, "escape");
    lint::until_drawn(&window, "the newer draft again", |a, _| a.can_accept());

    let (revision, file) = (counter.revision(), counter.profile.join(format!("counter/drafts/{draft}.json")));
    let sent = std::fs::read(&file)?;
    let mut other = counter.registry.load("counter", &draft)?;
    other.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// Another edit\n");
    counter.registry.save(&other, "another editor")?;
    let edited = std::fs::read(&file)?;
    shows(&window, "Your draft couldn’t be opened");
    // Only this file changes now, so nothing but the page's own watch on it
    // can bring the draft back.
    std::fs::write(&file, sent)?;
    lint::until_drawn(&window, "Accept for the draft that was put back", |a, _| a.can_accept());
    shows(&window, "Your draft is ready");
    std::fs::write(&file, edited)?;
    shows(&window, "Your draft couldn’t be opened");
    refused(&counter, &window, Some("ask-again"), "Ask Again");
    click(&window, "Ask Again");
    shows(&window, "Claude Code isn’t installed");
    let [(again, words)] = <[_; 1]>::try_from(counter.waiting()).unwrap();
    assert!(again != question && words == WORDS, "{words}");
    assert_eq!(counter.revision(), revision);
    close(&window);
    Ok(())
}

/// The release of January 1, 2027 saved a request for any of five agents.
#[test]
fn a_request_from_an_earlier_release_keeps_its_words() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    for (sent, title) in [(false, "What should change in Counter?"), (true, "Your request is saved")] {
        counter.left_by_january(WORDS, sent)?;
        let window = open(&counter, "otalk-ask", None);
        shows(&window, title);
        shows(&window, WORDS);
        close(&window);
    }
    Ok(())
}

/// A request asked from a rule keeps its words, their selection and the rule
/// while the desktop changes its language.
#[test]
fn another_language_leaves_the_words_alone() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    let speak = |code: &str| {
        assert!(olo_kit::words::set(code));
        olo_kit::refresh_all_windows();
    };
    let window = open(&counter, "otalk-rules", None);
    idle(&window);
    assert!(command(&window, "ask-change"));
    write(&window);
    assert!(command(&window, "select-all"));
    let typed = || on(&window, |a, cx| (a.work.question.as_ref().unwrap().request.id.clone(), a.changes.page.read(cx).selection()));
    let before = typed();
    for (code, label) in [("de", "Gewünschte Änderung"), ("ja", "変更の依頼内容"), ("en", "Requested change")] {
        speak(code);
        node(&window, label, move |n| n.role == "TextInput" && n.name.as_deref() == Some(label) && n.value.as_deref() == Some(WORDS));
        assert_eq!(typed(), before);
    }
    assert!(command(&window, "save-request"));
    shows(&window, "Your request is saved");
    let saved = &requests::pending(&counter.registry, "counter")?["requests"][0];
    assert!(saved["id"] == before.0 && saved["rule"].is_string(), "{saved}");
    close(&window);

    // Edit Source in the app's menu comes to the window of the request.
    let window = open(&counter, "otalk-ask", None);
    shows(&window, "Your request is saved");
    speak("de");
    let titled = |title: &'static str| lint::until_drawn(&window, title, move |_, cx| cx.window_title().as_str() == title);
    titled("Counter · Änderungswunsch");
    window.messenger().send(Msg::Tab(0));
    titled("Counter · Quelle");
    close(&window);
    Ok(())
}

/// Manage Layers asks about a layer that was written for an older version.
/// The layer stays off until its draft is accepted.
#[test]
fn an_older_layer_stays_off_until_its_draft_is_accepted() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::new(&home, |registry| {
        let guide = otalk_tools::guide("start");
        let hint = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0.replace("$app", "counter");
        let mut package = Package::create("counter", "Counter", "olo")?;
        package.manifest.version = 2;
        let mut first = registry.propose(package)?;
        first.put(Layer::parse(&hint)?)?;
        first.disabled.insert("hint".into());
        Ok(first)
    })?;
    let off = || counter.registry.status("counter").unwrap().disabled.contains("hint");
    let window = open(&counter, "otalk-layers", None);
    idle(&window);
    assert!(command(&window, "toggle"));
    idle(&window);
    assert!(!command(&window, "check") && !command(&window, "apply"));
    assert!(command(&window, "ask-layer"));
    assert!(counter.waiting().is_empty());
    assert!(command(&window, "save-request"));
    shows(&window, "Your request is saved");
    let [(question, words)] = <[_; 1]>::try_from(counter.waiting()).unwrap();
    assert!(words.contains("Hint") && words.contains('2') && !words.contains(".otalk"), "{words}");

    let edits = json!([{"edit":"replace","path":"layers/hint.otalk","old":"\"base\":[1,1]","new":"\"base\":[1,2]"},{"edit":"toggle","layer":"hint","enabled":true}]);
    let expect = json!([{"rule":"countHint","name":"Read the hint","assertion":"screen.has(\"Each press adds one.\")"}]);
    let made = counter.send(&question, json!({"op":"batch","edits":edits,"expect":expect}));
    assert_eq!(made["result"]["valid"], true, "{made:#}");
    let sent = counter.send(&question, json!({"op":"reply","request":question,"draft":made["result"]["draft"],"summary":"The hint fits version 2."}));
    assert_eq!(sent["ok"], true, "{sent:#}");
    shows(&window, "Your draft is ready");
    assert!(off());
    click(&window, "Accept");
    shows(&window, "To turn it off later, right-click the app’s title tab and choose “Manage Layers…”.");
    assert!(!off());

    assert!(command(&window, "finish-change"));
    idle(&window);
    for disabled in [true, false] {
        for step in ["toggle", "check", "apply"] {
            assert!(command(&window, step), "{step}");
            idle(&window);
        }
        assert_eq!(off(), disabled);
    }
    close(&window);
    Ok(())
}

/// A host that says what a window asks of it.
struct Listener {
    said: mpsc::Sender<String>,
    /// Someone else controls the screen of the preview.
    taken: AtomicBool,
}

impl TrustedHost for Listener {
    fn compare(&self, draft: &str) -> Result<String> {
        self.said.send(draft.into())?;
        Ok("preview-one".into())
    }

    fn stop_preview(&self, screen: &str) -> Result<()> {
        ensure!(!self.taken.load(Ordering::Acquire), "Someone else controls this screen.");
        self.said.send(screen.into())?;
        Ok(())
    }

    fn permissions(&self) -> Result<Vec<Permission>> {
        Ok(vec![Permission { label: "Read entries".into(), detail: None, operation: "selected".into(), can_revoke: true }])
    }

    fn review(&self, operation: &str, revoke: bool, _: ReviewWindow) -> Result<()> {
        self.said.send(format!("Confirm {operation} {revoke}"))?;
        Ok(())
    }

    fn ask(&self, _: &ChangeRequest) -> Result<Option<String>> {
        unreachable!()
    }
}

const SOON: Duration = Duration::from_secs(5);

/// Compare Windows in the source editor shows one checked draft. An edit
/// closes its windows, also those that come up after the edit.
#[test]
fn an_edit_closes_the_windows_of_the_draft_before_it() -> Result<()> {
    let _lint = Lint::new();
    let root = tempfile::tempdir()?;
    let counter = Installed::counter(root.path())?;
    let (said, heard) = mpsc::channel();
    let host = Arc::new(Listener { said, taken: AtomicBool::new(false) });
    let actions = Actions { host: host.clone(), hub: Proxy::new(|_| {}) };
    let window = super::super::open(&counter.profile, "counter", "Counter", "otalk-source", None, Some(actions));
    let run = |name: &'static str| {
        assert!(command(&window, name), "{name}");
        idle(&window);
    };
    let edit = |note: &str| {
        let text = format!("{}\n// {note}\n", counter.source());
        on(&window, move |a, cx| {
            a.work.files.insert("app.otalk".into(), text);
            a.changed(cx);
        });
    };
    let previews = || on(&window, |a, _| a.changes.screen.is_some());
    idle(&window);
    edit("First");
    run("check");
    run("compare-windows");
    let first = heard.recv_timeout(SOON)?;
    host.taken.store(true, Ordering::Release);
    run("stop-preview");
    assert!(previews());
    host.taken.store(false, Ordering::Release);
    edit("Second");
    assert!(!previews());
    assert_eq!(heard.recv_timeout(SOON)?, "preview-one");

    run("check");
    let late = Screen { name: "late".into(), draft: first.clone(), host };
    on(&window, move |a, cx| {
        a.request = Some("late".into());
        a.finished(Finish { id: "late".into(), result: Ok(Answer::Screen(late)) }, cx);
    });
    assert!(!previews());
    assert_eq!(heard.recv_timeout(SOON)?, "late");
    run("compare-windows");
    assert!(previews());
    assert_ne!(heard.recv_timeout(SOON)?, first);
    run("stop-preview");
    assert_eq!(heard.recv_timeout(SOON)?, "preview-one");
    window.close();
    Ok(())
}

/// The list of an app's permissions decides nothing. Its host asks the
/// person.
#[test]
fn a_permission_review_goes_through_the_host() -> Result<()> {
    use crate::permissions;
    let _lint = Lint::new();
    let (said, heard) = mpsc::channel();
    let host = Arc::new(Listener { said, taken: AtomicBool::new(false) });
    let access = permissions::open("Counter", host, Owner::Author, None, Default::default(), None, None);
    let wait = || lint::until_drawn(&access, "the available review actions", |w, _| w.available());
    wait();
    assert!(heard.try_recv().is_err());
    assert!(!lint::nodes(&access).iter().any(|n| n.value.as_deref() == Some("selected")));
    for revoke in [true, false] {
        access.messenger().send(permissions::Msg::Confirm(revoke));
        assert_eq!(heard.recv_timeout(SOON)?, format!("Confirm selected {revoke}"));
        wait();
    }
    access.close();
    Ok(())
}

type Show = Arc<dyn Fn(&mut Author, &mut Cx<Author>) + Send + Sync>;

/// Every page with its longest words, for a window that has a draft.
fn pages() -> Vec<(String, Show)> {
    let mut pages: Vec<(String, Show)> = Vec::new();
    pages.push(("Form".into(), Arc::new(|a, cx| a.write_request(cx))));
    pages.push((
        "Form that was not saved".into(),
        Arc::new(|a, cx| {
            a.work.question.as_mut().unwrap().request.rule = Some("increment".into());
            a.write_request(cx);
            a.changes.note = Some(tr!("Request not saved. {}", tr!("Couldn’t connect to the Rex server on this computer.")));
        }),
    ));
    pages.push(("Revision".into(), Arc::new(|a, cx| a.revise(cx))));

    let doing = [Doing::Starting, Doing::Writing, Doing::Checking, Doing::Correcting, Doing::Previewing, Doing::Working, Doing::Sending];
    let steps = doing.map(|doing| Step { doing, at: SystemTime::now(), turning: doing == Doing::Sending }).to_vec();
    let tab = |progress| State { tab: true, ..at(progress) };
    let stopped = |reason| tab(Progress::Stopped(reason));
    let limit = |limit| State { resets: Some("Dec 31 at 10:30pm (America/Los_Angeles)".into()), ..stopped(Reason::Limit(limit)) };
    let states = [
        at(Progress::Saved),
        at(Progress::Starting),
        State { steps, ..tab(Progress::Working) },
        State { elsewhere: true, ..tab(Progress::Waiting) },
        tab(Progress::Asking { listed: true }),
        tab(Progress::Asking { listed: false }),
        State { elsewhere: true, ..tab(Progress::Asking { listed: true }) },
        tab(Progress::SigningIn),
        at(Progress::Drafted),
        at(Progress::Stopped(Reason::NotInstalled)),
        stopped(Reason::SignedOut),
        limit(Limit::Reached),
        stopped(Reason::Limit(Limit::Reached)),
        limit(Limit::Menu),
        limit(Limit::Continues),
        stopped(Reason::Model),
        stopped(Reason::Offline),
        stopped(Reason::Busy),
        stopped(Reason::NoDraft),
        stopped(Reason::Exited),
        stopped(Reason::Sandbox),
        stopped(Reason::Lost),
        stopped(Reason::Stale),
    ];
    for state in states {
        pages.push((format!("{:?}", state.progress), Arc::new(move |a, cx| stands(a, state.clone(), cx))));
    }
    pages.push((
        "Claude Code that couldn't start".into(),
        Arc::new(move |a, cx| {
            let reason = tr!("The tab may have opened. Check the “otalk” session in Rex before you try again.");
            stands(a, State { reason: Some(reason.into()), ..at(Progress::Stopped(Reason::Failed)) }, cx);
        }),
    ));
    pages.push((
        "The terminal".into(),
        Arc::new(move |a, cx| {
            stands(a, tab(Progress::Working), cx);
            a.change_command("show-terminal", cx);
        }),
    ));

    let mut draft = |name: &str, part: usize, change: fn(&mut Changes)| {
        let show: Show = Arc::new(move |a, cx| {
            let changes = &mut a.changes;
            (changes.part, changes.newer, changes.problem, changes.trouble, changes.busy) = (part, false, None, None, None);
            changes.details.cautions.clear();
            change(changes);
            a.show(Mode::Draft, cx);
        });
        pages.push((name.to_owned(), show));
    };
    draft("Draft", 1, |_| {});
    draft("Draft beside the app as it is", 0, |_| {});
    draft("Details", 2, |_| {});
    draft("Newer draft", 1, |changes| changes.newer = true);
    draft("Draft that is turned on", 1, |changes| changes.busy = Some(Busy::Accepting));
    draft("Draft with cautions", 1, |changes| {
        let data = tr!("The draft changes how {} saves its data.", "Counter");
        changes.details.cautions = vec![tr!("The app requests new access.").into(), data, tr!("OTalk skipped checks for disabled layers.").into()];
    });
    draft("Draft without an example", 1, |changes| changes.problem = Some(tr!("The draft is no longer available.").into()));
    draft("Draft that was refused", 1, |changes| changes.trouble = Some(Trouble::Refused(tr!("The draft changed. Look at it again before you accept it.").into())));
    draft("Draft that the app couldn't run", 1, |changes| changes.trouble = Some(Trouble::Failed(tr!("{} couldn’t run the draft. It stays as it is.", "Counter"))));
    draft("Draft that failed its checks", 1, |changes| changes.trouble = Some(Trouble::Checks));
    draft("Draft for an older app", 1, |changes| changes.trouble = Some(Trouble::Stale));
    draft("Draft that is gone", 1, |changes| changes.trouble = Some(Trouble::Unreadable(tr!("The draft is no longer available.").into())));

    for (name, layered, off) in [("Change in a layer", true, false), ("Change in the source", false, false), ("Change that is off", false, true)] {
        let show: Show = Arc::new(move |a, cx| {
            a.changes.completed = Some(Completed { summary: HINT.into(), words: WORDS.into(), revision: None, layer: None, layered, recheck: !layered, off });
            a.show(if off { Mode::Off } else { Mode::On }, cx);
        });
        pages.push((name.into(), show));
    }
    pages
}

/// No page cuts a word or a button, at the size it opens in and at its
/// least, at every scale and in every language.
#[test]
#[ignore = "live: draws every page in every language"]
fn every_page_fits_in_every_language() -> Result<()> {
    let Some(home) = alone() else { return Ok(()) };
    let counter = Installed::counter(&home)?;
    let (window, question) = asked(&counter);
    counter.draft(&question, HINT);
    shows(&window, "Your draft is ready");
    let (opens, least) = ((640.0, 540.0), (400.0, 480.0));
    let english = [("en", 1.0, opens), ("en", 1.5, opens), ("en", 2.0, opens), ("en", 1.5, least), ("en", 2.0, least)];
    let looks: Vec<_> = english.into_iter().chain(olo_kit::words::LANGUAGES.iter().map(|language| (language.code, 1.0, least))).collect();
    let mut wrong = Vec::new();
    for (name, show) in pages() {
        println!("{name}");
        for &(code, scale, (width, height)) in &looks {
            olo_kit::words::set(code);
            let show = show.clone();
            on(&window, move |a, cx| {
                cx.set_headless_scale(scale);
                cx.resize_window(size(px(width), px(height)));
                show(a, cx);
            });
            olo_kit::refresh_all_windows();
            lint::until_drawn(&window, "the page's scale", move |_, cx| cx.scale_factor() == scale);
            lint::settle(&window);
            let (cut, nodes) = lint::drawn(&window, |cx| (cx.agent_cut_texts(), tree(cx).nodes));
            let mut found: Vec<_> = cut.into_iter().map(|(_, text)| format!("“{text}” is cut")).collect();
            let inset = m::WINDOW_INSET - 0.5;
            let outside = |n: &&UiNode| n.x < inset || n.x + n.width > width - inset || n.y + n.height > height - inset;
            let buttons = nodes.iter().filter(|n| n.role == "Button" && !n.offscreen);
            found.extend(buttons.filter(outside).map(|n| format!("“{}” is outside the page", n.name.as_deref().unwrap_or_default())));
            let reviews = commands::review(std::process::id()).unwrap();
            found.extend(reviews.iter().flat_map(|review| &review.findings).map(ToString::to_string).filter(|finding| finding.starts_with("error")));
            wrong.extend(found.into_iter().map(|what| format!("{name} in {code} at {scale}×, {width} × {height}: {what}")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    window.close();
    Ok(())
}
