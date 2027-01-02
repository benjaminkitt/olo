//! Exercise native sign-in and frame handling without opening a socket.

use olo_kit::{
    TextInputEvent, View, WindowHandle, WindowOptions,
    lint::{self, drawn},
    parts::Part,
    point, px,
};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::oneshot;

use super::{Event, Frame, RemoteDisplay, State, valid_composition};

fn model(viewer: bool) -> Part {
    let leaf = |name: &str| Part { kind: name.into(), ..Part::default() };
    let login = Part { children: ["ComputerField", "AccountField", "RemotePassword", "ConnectionIssue", "ConnectButton"].into_iter().map(leaf).collect(), ..leaf("DisplayLogin") };
    let bar = Part { children: ["ConnectedComputer", "SecureAttention", "DisconnectButton"].into_iter().map(leaf).collect(), ..leaf("DisplayBar") };
    let mut screen = leaf("RemoteScreen");
    screen.props.insert("view_only".to_owned(), json!(viewer));
    Part { children: vec![login, bar, screen], ..leaf("DisplayModel") }
}

/// Put the window out of sight or bring it back, as the display server
/// does. Its view has heard by the time this returns.
pub(crate) fn set_shown<V: View>(window: &WindowHandle<V>, shown: bool) {
    window.with(move |cx| cx.headless_suspended(!shown));
    lint::until_drawn(window, "the window to go out of sight or return", move |_, cx| cx.is_window_shown() == shown);
}

#[test]
fn a_custom_form_requires_a_visible_identity_and_a_fresh_password() {
    let _lint = lint::Lint::new();
    let layout = model(true);
    assert!(valid_composition(&layout));
    let window = olo_kit::open_window(WindowOptions::new("Remote Desktop", 820., 560.), move |cx| {
        let mut display = RemoteDisplay::new(cx);
        display.set_composition(Some(Arc::new(layout)), cx);
        display.restore(&json!({"computer":"studio.example","username":"painter","password":"discarded"}), cx);
        display
    });
    lint::until_drawn(&window, "the mounted sign-in form", |v, _| v.available.width > px(500.));
    let connect = || drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.name.as_deref() == Some("Connect to View")).unwrap();
    assert!(!connect().enabled);
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("private test phrase".into())));
    lint::until_drawn(&window, "the view-only form", |v, cx| v.ready(cx));
    assert!(connect().enabled);
    let saved = drawn(&window, |cx| cx.update_main_view::<RemoteDisplay, _>(|v, cx| v.snapshot(cx)).unwrap());
    assert_eq!(saved, json!({"computer":"studio.example","username":"painter"}));
    window.update(|v, cx| v.computer.update(cx, |field, cx| field.replace_all("other.example", cx)));
    lint::until_drawn(&window, "another computer needs a new password", |v, cx| !v.ready(cx));
    assert!(!connect().enabled);
    // Request a paste into the empty password field and change the
    // account before its reply can arrive on the window looper.
    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("pending draft".to_owned()));
    drawn(&window, |cx| {
        cx.update_main_view::<RemoteDisplay, _>(|v, cx| {
            v.password.update(cx, |f, cx| f.paste_from_clipboard(cx));
            v.username.update(cx, |f, cx| f.replace_all("second account", cx));
        })
        .unwrap();
    });
    // The clipboard delivers replies in request order.
    let (sent, received) = std::sync::mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| sent.send(item.and_then(|i| i.text())).unwrap());
    assert_eq!(received.recv_timeout(lint::DRAWN_GUARD).unwrap().as_deref(), Some("pending draft"));
    assert!(!connect().enabled);
    window.update(|v, cx| {
        v.password.update(cx, |field, cx| field.replace_all("viewer draft", cx));
    });
    lint::until_drawn(&window, "the fresh viewer draft", |v, cx| v.ready(cx));
    window.update(|v, cx| v.set_composition(Some(Arc::new(model(false))), cx));
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Connect") && !n.enabled));
    let mut missing = model(false);
    missing.children[0].children.remove(0);
    assert!(!valid_composition(&missing));
    window.update(move |v, cx| v.set_composition(Some(Arc::new(missing)), cx));
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(!nodes.iter().any(|n| n.role == "TextInput" || n.name.as_deref() == Some("Connect")));
    window.close();
}

#[test]
fn a_long_destination_must_fit_before_the_form_accepts_a_password() {
    let _lint = lint::Lint::new();
    let address = format!("{}.{}.studio.example:3391", "a".repeat(58), "b".repeat(58));
    let saved = json!({"computer":address, "username":"painter"});
    let window = olo_kit::open_window(WindowOptions::new("Remote Desktop", 820., 560.), move |cx| {
        let mut display = RemoteDisplay::new(cx);
        display.restore(&saved, cx);
        display
    });
    lint::until_drawn(&window, "a complete sign-in form", |v, _| v.available.width > px(500.));
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(address.as_str())));
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("unused test phrase".into())));
    lint::until_drawn(&window, "password entry with the address visible", |v, cx| v.ready(cx));
    drawn(&window, |cx| cx.resize_window(olo_kit::size(px(346.), px(155.))));
    lint::until_drawn(&window, "the constrained form", |v, cx| v.available.height <= px(160.) && !v.ready(cx));
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Computer")));
    assert!(!nodes.iter().any(|n| matches!(n.name.as_deref(), Some("Password" | "Connect"))));
    drawn(&window, |cx| cx.resize_window(olo_kit::size(px(820.), px(560.))));
    lint::until_drawn(&window, "the restored form", |v, cx| v.available.width > px(500.) && v.password.read(cx).enabled());
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Connect") && !n.enabled));
    window.update(|v, cx| v.receive(Event::Authenticating, cx));
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some(address.as_str()) && n.height > 24.));
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Cancel") && n.enabled));
    window.close();
}

#[test]
fn a_viewer_keeps_certificate_review_and_cannot_gain_control_from_a_layout_edit() {
    let _lint = lint::Lint::new();
    let (reply, mut decision) = oneshot::channel();
    let window = olo_kit::open_window(WindowOptions::new("Remote Desktop", 800., 580.), move |cx| {
        let mut display = RemoteDisplay::new(cx);
        display.set_composition(Some(Arc::new(model(true))), cx);
        display.restore(&json!({"computer":"studio.example:3391","username":"painter"}), cx);
        let fingerprint = (0..32).map(|n| format!("{n:02X}")).collect::<Vec<_>>().join(":");
        display.receive(Event::Certificate { fingerprint, reply }, cx);
        display.restore(&json!({"computer":"other.example","username":"other"}), cx);
        // A late edit from the form must not change the challenge.
        display.computer.update(cx, |field, cx| field.set_text("late.example", cx));
        assert_eq!(display.snapshot(cx)["computer"], "studio.example:3391");
        display
    });
    lint::until_drawn(&window, "the native certificate review", |v, _| v.available.width > px(640.));
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    for text in ["studio.example:3391", "View Once", "Cancel", "00:01:02:03:04:05:06:07:08:09:0A:0B:0C:0D:0E:0F", "10:11:12:13:14:15:16:17:18:19:1A:1B:1C:1D:1E:1F"] {
        assert!(nodes.iter().any(|node| node.name.as_deref() == Some(text)), "Missing {text}");
    }
    assert!(matches!(decision.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    let cancel = nodes.iter().find(|n| n.name.as_deref() == Some("Cancel")).unwrap();
    let at = point(px(cancel.x + cancel.width * 0.5), px(cancel.y + cancel.height * 0.5));
    drawn(&window, move |cx| cx.headless_click(at));
    lint::until_drawn(&window, "the cancelled request", |v, _| v.phase() == "idle");
    assert!(matches!(decision.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
    // A subsequent display can only become interactive after a new
    // sign-in. Neither a layout change nor a server resize grants input.
    window.update(|v, cx| {
        v.receive(Event::Connected { width: 640, height: 320 }, cx);
        v.set_composition(Some(Arc::new(model(false))), cx);
        v.receive(Event::Connected { width: 720, height: 360 }, cx);
        let State::Desktop(surface, ..) = &v.state else { panic!("Expected a desktop") };
        surface.update(cx, |s, cx| s.set_frame(Frame { width: 720, height: 360, bgra: vec![255; 720 * 360 * 4] }, cx));
    });
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    let picture = nodes.iter().find(|n| n.role == "Image").unwrap();
    let bar = nodes.iter().find(|n| n.name.as_deref() == Some("Disconnect")).unwrap();
    assert!(bar.y + bar.height <= picture.y && !picture.clickable);
    assert!(nodes.iter().any(|n| n.name.as_deref() == Some("View only")));
    assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Ctrl+Alt+Delete")));
    window.close();
}

#[test]
fn a_display_out_of_sight_draws_nothing_and_shows_the_newest_screen_on_its_return() {
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Remote Desktop", 800., 580.), |cx| {
        let mut display = RemoteDisplay::new(cx);
        display.receive(Event::Authenticating, cx);
        display
    });
    // The first time, the window goes out of sight during the sign-in.
    // The second time, the remote computer changes its resolution.
    for (width, height) in [(640, 320), (800, 600)] {
        set_shown(&window, false);
        window.update(move |v, cx| v.receive(Event::Connected { width, height }, cx));
        let before = drawn(&window, |cx| cx.commit_count());
        for _ in 0..2 {
            window.update(move |v, cx| {
                v.receive(Event::CursorHidden(true), cx);
                let State::Desktop(surface, ..) = &v.state else { panic!("Expected a desktop") };
                surface.update(cx, |s, cx| s.set_frame(Frame { width, height, bgra: vec![255; usize::from(width) * usize::from(height) * 4] }, cx));
            });
        }
        assert_eq!(drawn(&window, |cx| cx.commit_count()), before, "The desktop drew while nobody could see it");

        // No other picture comes, as from an idle remote screen.
        set_shown(&window, true);
        let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let picture = nodes.iter().find(|n| n.role == "Image").expect("The return showed no screen");
        assert_eq!(picture.value.as_deref(), Some(format!("{width} × {height}").as_str()));
    }
    window.close();
}

#[test]
fn remembered_certificates_match_only_one_app_destination_and_mode() {
    use olo_kit::{LocalWindow, app_access::RememberedAccess, widgets::Alert};
    use std::{os::unix::fs::DirBuilderExt, time::Instant};
    if !lint::own_program_in_own_state("tests::remembered_certificates_match_only_one_app_destination_and_mode", |cmd| {
        cmd.env("OLO_LANGUAGE", "en");
    }) {
        return;
    }
    let _lint = lint::Lint::new();
    let directory = lint::own_state_dir().join("display");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&directory).unwrap();
    let grants = || RememberedAccess::open(&directory, "test", "rdp", "olo");
    let open = |access| {
        let window = olo_kit::open_window(WindowOptions::new("Display", 800., 580.), move |cx| RemoteDisplay::with_access(cx, access, "Office".into()));
        drawn(&window, |cx| cx.headless_active(true));
        lint::until_drawn(&window, "the foreground sign-in form", |v, cx| v.available.width > px(640.) && cx.is_window_active());
        window
    };
    let host = "studio.example:3391";
    let fingerprint = (0..32).map(|n| format!("{n:02X}")).collect::<Vec<_>>().join(":");
    let challenge = |window: &WindowHandle<RemoteDisplay>, address: &'static str, viewer: bool, last: &str| {
        let (reply, mut answer) = oneshot::channel();
        let fingerprint = format!("{}{}", &fingerprint[..93], last);
        window.update(move |v, cx| {
            v.disconnect(None, cx);
            v.set_composition(Some(Arc::new(model(viewer))), cx);
            v.restore(&json!({"computer":address,"username":"private account"}), cx);
            v.receive(Event::Certificate { fingerprint, reply }, cx);
        });
        drawn(window, |_| ());
        // An immediately recognized certificate receives an answer here.
        if last != "1F" || !viewer || address != host {
            assert!(matches!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        }
        answer
    };
    let click = |window: &WindowHandle<RemoteDisplay>, name: &'static str| {
        drawn(window, |cx| cx.headless_active(true));
        lint::until_drawn(window, "certificate review has focus", |_, cx| cx.is_window_active());
        drawn(window, move |cx| {
            let button = cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|text| text.as_str() == name)).unwrap();
            cx.click_at(button.bounds.center());
        });
    };
    let decide = |allow: bool| {
        let end = Instant::now() + lint::DRAWN_GUARD;
        let alert = loop {
            if let Some(handle) = olo_kit::ask_windows(lint::DRAWN_GUARD, |cx| (cx.window_title().as_ref() == "Trust this certificate?").then(|| LocalWindow::<Alert>::of(cx).handle(cx))).pop() {
                break handle;
            }
            assert!(Instant::now() < end, "Missing certificate question");
            std::thread::yield_now();
        };
        drawn(&alert, move |cx| {
            assert!(olo_kit::agent::tree(cx).nodes.is_empty());
            let nodes = cx.agent_nodes();
            let text = nodes.iter().filter_map(|n| n.name.as_ref()).map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
            assert!(text.contains("Office") && text.contains("studio.example:3391") && text.contains("view"));
            assert!(text.contains("00:01:02:03:04:05:06:07") && text.contains("18:19:1A:1B:1C:1D:1E:1F"));
            assert!(!text.contains("private account"));
            let name = if allow { "Always Allow" } else { "Cancel" };
            let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == name)).unwrap();
            cx.click_at(button.bounds.center());
        });
        while alert.is_open() {
            assert!(Instant::now() < end, "The answered review remained open");
            std::thread::yield_now();
        }
    };

    let access = grants();
    let w = open(access.clone());
    let mut declined = challenge(&w, host, true, "1F");
    click(&w, "Always Allow…");
    decide(false);
    lint::until_drawn(&w, "Cancel returns to the sign-in form", |v, _| v.phase() == "idle");
    assert!(matches!(declined.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
    assert!(access.list().is_empty());

    let waiting = open(access.clone());
    let mut waiting_reply = challenge(&waiting, host, true, "1F");
    let mut accepted = challenge(&w, host, true, "1F");
    click(&w, "Always Allow…");
    decide(true);
    lint::until_drawn(&w, "the remembered viewer", |v, _| v.phase() == "authenticating");
    assert!(accepted.try_recv().unwrap());

    // A second sign-in can displace the first. Leave an open request for the user to answer.
    waiting.update(RemoteDisplay::access_changed);
    assert!(drawn(&waiting, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("View Once") && n.enabled)));
    assert!(matches!(waiting_reply.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    click(&waiting, "Cancel");
    lint::until_drawn(&waiting, "the other window to cancel its own request", |v, _| v.phase() == "idle");
    assert!(matches!(waiting_reply.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
    waiting.close();

    let [(key, label)]: [(String, String); 1] = access.list().try_into().expect("Expected one remembered destination");
    assert!(key.starts_with("rdp:v1:view:"));
    assert!(label.starts_with("studio.example:3391 · ") && !label.contains("private account"));
    w.close();

    let other = open(RememberedAccess::open(&directory, "test", "another", "olo"));
    assert!(matches!(challenge(&other, host, true, "1F").try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    assert!(!lint::nodes(&other).iter().any(|n| n.name.as_deref() == Some("Always Allow…")));
    other.close();

    let w = open(grants());
    for (address, tail) in [("studio.example:3392", "1F"), ("other.example:3391", "1F"), (host, "FF")] {
        let _pending = challenge(&w, address, true, tail);
        assert!(lint::nodes(&w).iter().any(|n| n.name.as_deref() == Some("View Once")));
        click(&w, "Cancel");
        lint::until_drawn(&w, "cancelled changed endpoint", |v, _| v.phase() == "idle");
    }
    let mut once = challenge(&w, host, false, "1F");
    click(&w, "Connect Once");
    lint::until_drawn(&w, "one interactive sign-in", |v, _| v.phase() == "authenticating");
    assert!(once.try_recv().unwrap());
    assert_eq!(access.list().len(), 1);

    let viewer = open(grants());
    assert!(challenge(&viewer, host, true, "1F").try_recv().unwrap());
    viewer.update(|v, cx| v.receive(Event::Connected { width: 640, height: 480 }, cx));
    access.revoke("unrelated").unwrap();
    viewer.update(RemoteDisplay::access_changed);
    lint::until_drawn(&viewer, "an unrelated grant leaves the viewer connected", |v, _| v.phase() == "connected");
    let pending = open(grants());
    assert!(challenge(&pending, host, true, "1F").try_recv().unwrap());
    access.revoke(&key).unwrap();
    viewer.update(RemoteDisplay::access_changed);
    pending.update(RemoteDisplay::access_changed);
    w.update(RemoteDisplay::access_changed);
    lint::until_drawn(&viewer, "the revoked viewer disconnects", |v, _| v.phase() == "failed");
    lint::until_drawn(&w, "the one-time sign-in is separate", |v, _| v.phase() == "authenticating");
    assert!(matches!(challenge(&viewer, host, true, "1F").try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    lint::until_drawn(&pending, "the retired permission cannot finish signing in", |v, _| v.phase() == "failed");
    pending.close();
    viewer.close();
    w.close();
}

#[test]
fn the_passwords_chooser_needs_a_complete_visible_account_and_a_current_installation() {
    use olo_kit::app_access::{InstalledApp, RememberedAccess};
    use std::os::unix::fs::DirBuilderExt;

    if !lint::own_program_in_own_state("tests::the_passwords_chooser_needs_a_complete_visible_account_and_a_current_installation", |cmd| {
        cmd.env("OLO_LANGUAGE", "en");
    }) {
        return;
    }
    let _lint = lint::Lint::new();
    let dir = lint::own_state_dir().join("display");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let access = RememberedAccess::open(&dir, "test", "rdp", "olo");
    let installed = InstalledApp::new(access.clone(), "rdp", "Office", 1).unwrap();
    let mut form = model(false);
    let mut marker = Part { kind: "SavedLogin".into(), ..Part::default() };
    marker.props.insert("id".into(), json!("saved-login"));
    form.children[0].children.insert(3, marker);
    assert!(valid_composition(&form));
    let mut invalid = form.clone();
    invalid.children[0].children[3].props.insert("user".into(), json!("other"));
    assert!(!valid_composition(&invalid));
    let mut misplaced = form.clone();
    misplaced.children[0].children.swap(1, 3);
    assert!(!valid_composition(&misplaced));

    let window = olo_kit::open_window(WindowOptions::new("Display", 800., 580.), move |cx| {
        let mut display = RemoteDisplay::with_login(cx, access, "Office".into(), Some(installed));
        display.set_composition(Some(Arc::new(form)), cx);
        display.restore(&json!({"computer":"studio.invalid","username":""}), cx);
        display
    });
    lint::until_drawn(&window, "the sign-in fields", |v, _| v.available.width > px(500.));
    let chooser = || drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(super::SignInLayout::SAVED)).map(|n| n.enabled));
    assert_eq!(chooser(), Some(false));
    let address = format!("{}.{}.studio.invalid:3391", "a".repeat(58), "b".repeat(58));
    let public = json!({"computer":address,"username":r"OFFICE\painter"});
    let saved = public.clone();
    window.update(move |v, cx| v.restore(&saved, cx));
    lint::until_drawn(&window, "the complete account", |v, cx| v.saved_ready(cx) && !v.ready(cx));
    assert_eq!(chooser(), Some(true));
    let state = drawn(&window, |cx| cx.update_main_view::<RemoteDisplay, _>(|v, cx| v.snapshot(cx)).unwrap());
    assert_eq!(state, public);

    drawn(&window, |cx| cx.resize_window(olo_kit::size(px(346.), px(155.))));
    lint::until_drawn(&window, "the account no longer fits", |v, cx| v.available.height <= px(160.) && !v.saved_ready(cx));
    assert_eq!(chooser(), None);
    drawn(&window, |cx| cx.resize_window(olo_kit::size(px(800.), px(580.))));
    lint::until_drawn(&window, "the account is visible", |v, cx| v.available.width > px(500.) && v.saved_ready(cx));
    window.update(|v, cx| v.set_app_login(None, cx));
    assert_eq!(chooser(), Some(false));
    window.update(|v, cx| v.set_composition(Some(Arc::new(model(false))), cx));
    assert_eq!(chooser(), None);
    window.close();
}
