//! Passwords whole, in a test program of its own, and what its windows
//! hold.
use olo_kit::{Modifiers, MouseButton, Pixels, Point, View, WindowCx, WindowHandle, agent, lint, point, px};
use olo_kit_base::commands::UiNode;
use onepassword::{Item, ItemField};

use super::*;
use crate::test_dir::TestDir;

/// The main window, `size` points large, in a program started for `test`
/// alone; None in the test's own program, once that one has passed. (On an
/// agent's screen: Passwords is open there from the start, with nothing of
/// this account's.)
pub fn start(test: &str, size: [u32; 2]) -> Option<WindowHandle<view::MainView>> {
    start_on(Some("sam"), test, size, |_| ())
}

/// [`start`] on a person's own display, where items can be changed: with a
/// store of its own, new and empty.
pub fn start_own(test: &str, size: [u32; 2]) -> Option<WindowHandle<view::MainView>> {
    // (A person's starts locked, whatever its key.)
    start_on(None, test, size, |a| {
        a.lock.locked = false;
        a.connect();
    })
}

/// [`start_own`], its store under a password, so that it can be locked and
/// opened again ([`unlock`]).
pub fn start_under_password(test: &str, size: [u32; 2]) -> Option<WindowHandle<view::MainView>> {
    start_on(None, test, size, unlock)
}

/// The version, salt and key a successful login hands to Passwords.
/// Tests that submit a password or negotiate a salt derive their own keys.
pub fn verified_key() -> store::PasswordKey {
    let mut key = zeroize::Zeroizing::new(std::array::from_fn(|i| i as u8));
    key[0] = 1;
    key
}

/// The store opened with the same key after each lock.
pub fn unlock(a: &mut Passwords) {
    a.open_verified(verified_key(), OpenSource::Prompt);
}

/// What tells a test's own program, given no other environment, where the
/// checkout's words and faces are: beside a build outside it there are none.
pub fn checkout() -> impl Iterator<Item = (&'static str, std::ffi::OsString)> {
    ["OLO_DATA", "CARGO_MANIFEST_DIR"].into_iter().filter_map(|key| Some((key, std::env::var_os(key)?)))
}

fn start_on(screen: Option<&str>, test: &str, size: [u32; 2], open: fn(&mut Passwords)) -> Option<WindowHandle<view::MainView>> {
    let dir = TestDir::new("pw-app");
    let home = dir.to_path_buf();
    let ended = lint::own_program_with(test, |c| {
        c.env_clear();
        for key in ["HOME", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"] {
            c.env(key, &home);
        }
        c.envs(checkout());
        c.env("OLO_HEADLESS", "1").envs(screen.map(|s| ("OLO_SCREEN", s))).env("OLO_SOCKET", home.join("display"));
        c.env("OLO_PASSWORDS_KEYFILE", home.join("key")).env("OLO_1PASSWORD_SOCKET", home.join("absent"));
        for bus in ["DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS"] {
            c.env(bus, format!("unix:path={}", home.join("absent").display()));
        }
    });
    if ended.is_some() {
        return None;
    }
    std::fs::create_dir_all(olo_kit::config_dir()).unwrap();
    std::fs::write(settings_path(), serde_json::json!({"local_only": true, "size": size}).to_string()).unwrap();
    std::thread::spawn(main);
    let main = {
        let mut a = APP.wait().lock().unwrap();
        a.open_main();
        open(&mut a);
        a.main.clone().unwrap()
    };
    lint::until_drawn(&main, "the store open", |_, _| app().conn == Conn::Ready && !app().loading);
    Some(main)
}

/// An item with these fields, its id its title.
pub fn item(title: &str, category: ItemCategory, fields: Vec<ItemField>) -> Item {
    let now = chrono::Utc::now();
    Item {
        id: title.into(),
        title: title.into(),
        category,
        vault_id: "v".into(),
        fields,
        sections: vec![],
        notes: String::new(),
        tags: vec![],
        websites: vec![],
        version: 1,
        files: vec![],
        document: None,
        created_at: now,
        updated_at: now,
    }
}

/// The store holds `items` alone, and the first is the one selected.
pub fn hold(items: &[Item]) {
    let overview = |item: &Item| ItemOverview {
        id: item.id.clone(),
        title: item.title.clone(),
        category: item.category,
        vault_id: item.vault_id.clone(),
        websites: vec![],
        tags: vec![],
        created_at: item.created_at,
        updated_at: item.updated_at,
        state: ItemState::Active,
    };
    let mut a = app();
    a.items = items.iter().map(overview).collect();
    a.details.extend(items.iter().map(|i| (i.id.clone(), i.clone())));
    a.selected = items.first().map(|i| i.id.clone());
    a.selected_ids = a.selected.clone().into_iter().collect();
    a.rev += 1;
    a.changed();
}

/// `f` on the window's looper once it has drawn what changed.
pub fn drawn<V: View, R: Send + 'static>(window: &WindowHandle<V>, f: impl FnOnce(&mut WindowCx) -> R + Send + 'static) -> R {
    lint::drawn(window, f)
}

/// Waits until the window has a node that `is`, and gives it.
pub fn node<V: View>(window: &WindowHandle<V>, what: &str, is: impl Fn(&UiNode) -> bool + Clone + Send + 'static) -> UiNode {
    let shown = is.clone();
    lint::until_drawn(window, what, move |_, cx| agent::tree(cx).nodes.iter().any(&shown));
    drawn(window, move |cx| agent::tree(cx).nodes.into_iter().find(is)).unwrap_or_else(|| panic!("{what} went again"))
}

/// The window's nodes that `is`, as it last drew.
pub fn nodes<V: View>(window: &WindowHandle<V>, is: impl Fn(&UiNode) -> bool + Send + 'static) -> Vec<UiNode> {
    drawn(window, move |cx| agent::tree(cx).nodes.into_iter().filter(is).collect())
}

pub fn named(role: &'static str, name: &'static str) -> impl Fn(&UiNode) -> bool + Clone + Send + Sync + 'static {
    move |n| n.role == role && n.name.as_deref() == Some(name)
}

pub fn middle(n: &UiNode) -> Point<Pixels> {
    point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0))
}

/// The left button pressed and let go in the middle of `n`.
pub fn click<V: View>(window: &WindowHandle<V>, n: &UiNode) {
    for down in [true, false] {
        button(window, middle(n), MouseButton::Left, down, Modifiers::default());
    }
}

/// `button` pressed (`down`) or let go at `at`, and taken: what the window
/// was told for it comes before anything asked of it next.
pub fn button<V: View>(window: &WindowHandle<V>, at: Point<Pixels>, button: MouseButton, down: bool, modifiers: Modifiers) {
    drawn(window, move |cx| cx.headless_button_with(at, button, down, modifiers)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    drawn(window, |_| ());
}

/// The nodes that `is` in every window open, a menu or an alert too.
pub fn everywhere(is: impl Fn(&UiNode) -> bool + Clone + Send + Sync + 'static) -> Vec<UiNode> {
    let read = move |cx: &mut WindowCx, found: std::sync::mpsc::Sender<Vec<UiNode>>| {
        let is = is.clone();
        cx.flush_then(move |cx| {
            let _ = found.send(agent::tree(cx).nodes.into_iter().filter(is).collect());
        });
    };
    olo_interface::ask_windows_with(lint::DRAWN_GUARD, read).into_iter().flatten().collect()
}

/// Clicks what `is`, in each window that has it (a menu's item, an alert's
/// button).
pub fn click_everywhere(is: impl Fn(&UiNode) -> bool + Clone + Send + Sync + 'static) {
    olo_interface::all_windows(move |cx| {
        let is = is.clone();
        cx.flush_then(move |cx| {
            if let Some(n) = agent::tree(cx).nodes.iter().find(|n| is(n)) {
                cx.headless_click(middle(n));
            }
        });
    });
}

/// A key pressed and let go in the window, and taken (as [`button`]).
pub fn press<V: View>(window: &WindowHandle<V>, key: &'static str) {
    drawn(window, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    drawn(window, |_| ());
}
