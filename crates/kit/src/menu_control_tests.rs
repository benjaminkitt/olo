use super::*;
use olo_protocol::shortcuts::{KeyboardProfile, Platform};

#[test]
fn viewer_find_and_full_screen_follow_the_keyboard_profile() {
    if crate::lint::own_program(std::thread::current().name().unwrap()).is_some() {
        return;
    }
    olo_kit_base::keys::set_app_id("olo.viewer");
    let menus = |profile: KeyboardProfile| {
        olo_kit_base::keys::set(&profile);
        let mut menus = [Menu::new("File").app_items(None).close_quit(), Menu::new("Edit").find_items(false), Menu::new("View").item("Enter Full Screen", "fullscreen")];
        resolve(&mut menus, false);
        menus
    };
    let f = olo_interface::Keystroke::parse("ctrl-f").unwrap();
    let action = |name: &str| Some(TerminalShortcut::Command(name.to_owned()));
    let mut mac = menus(KeyboardProfile::builtin(Platform::Mac));
    for _ in 0..2 {
        assert!(crate::app_menu::review(&mac).is_empty());
        assert_eq!(find_shortcut(&mac, &f).as_deref(), Some("find"));
        assert_eq!(window_shortcut(&mac, &f, true), action("fullscreen"));
        mac.swap(1, 2);
    }
    for submenu in [false, true] {
        let view = Menu::new("View").item("Enter Full Screen", "fullscreen");
        mac[2] = if submenu { Menu::new("View").submenu(view) } else { view }.enabled(false);
        resolve(&mut mac, false);
        assert_eq!(window_shortcut(&mac, &f, true), Some(TerminalShortcut::DisabledPair));
        assert_eq!(find_shortcut(&mac, &f).as_deref(), Some("find"));
    }
    // Swap the assignments while the app is open.
    let mut custom = KeyboardProfile::builtin(Platform::Mac);
    custom.shortcuts.insert("app.find".into(), vec!["Ctrl+Cmd+F".into()]);
    custom.shortcuts.insert("viewer.full-screen".into(), vec!["Cmd+F".into()]);
    let swapped = menus(custom);
    assert_eq!(find_shortcut(&swapped, &f).as_deref(), Some("fullscreen"));
    assert_eq!(window_shortcut(&swapped, &f, true), action("find"));
    let mut separate = KeyboardProfile::builtin(Platform::Mac);
    separate.shortcuts.insert("viewer.full-screen".into(), vec!["F11".into()]);
    assert_eq!(window_shortcut(&menus(separate), &f, true), action("find"));
    for (platform, full) in [(Platform::Windows, "f11"), (Platform::Beos, "ctrl-shift-f")] {
        let other = menus(KeyboardProfile::builtin(platform));
        assert_eq!(find_shortcut(&other, &f).as_deref(), Some("find"));
        assert_eq!(find_shortcut(&other, &olo_interface::Keystroke::parse(full).unwrap()).as_deref(), Some("fullscreen"));
    }
}

#[test]
fn a_combined_close_binding_also_protects_windows_without_menus() {
    if crate::lint::own_program(std::thread::current().name().unwrap()).is_some() {
        return;
    }
    let mut custom = KeyboardProfile::builtin(Platform::Mac);
    custom.shortcuts.insert("app.close".into(), vec!["Ctrl+Cmd+W".into()]);
    olo_kit_base::keys::set(&custom);
    let w = olo_interface::Keystroke::parse("ctrl-w").unwrap();
    assert_eq!(keys::closes_or_quits(&w, false), None);
    assert_eq!(keys::window_leave(&w, false, keys::combined_fallback(&w)), Some(keys::Leave::Close));
}
