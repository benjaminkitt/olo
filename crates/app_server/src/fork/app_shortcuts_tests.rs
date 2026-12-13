//! A real Wayland client's window (`test_client`), minimized behind
//! another, brought back by the person's own shortcut, pressed as a
//! keyboard would press it.

use olo_fork_settings::{AppShortcut, ForkSettings};

use crate::{
    fork::{settings, test_client::Window},
    test_panels::{Rig, isolated},
};

const KEY_LEFTCTRL: u32 = 29;
const KEY_GRAVE: u32 = 41;

fn kitty_on_ctrl_grave() -> ForkSettings {
    ForkSettings { app_shortcuts: vec![AppShortcut { keys: "Ctrl+Grave".into(), app: "kitty".into() }], ..ForkSettings::default() }
}

/// kitty's window, minimized, and another in front with the keyboard.
fn kitty_minimized(rig: &mut Rig) -> (Window, Window) {
    let kitty = Window::focused(rig, "kitty");
    let other = Window::focused(rig, "olo.test.other");
    let w = rig.state.all_windows().into_iter().find(|w| w.app_id() == "kitty").unwrap();
    rig.state.minimize(&w);
    assert!(w.meta().minimized.get(), "kitty's window is minimized");
    (kitty, other)
}

fn kitty_is_back(rig: &Rig) -> bool {
    let w = rig.state.all_windows().into_iter().find(|w| w.app_id() == "kitty").unwrap();
    !w.meta().minimized.get() && rig.state.focused_window().is_some_and(|f| f.app_id() == "kitty")
}

#[test]
fn ctrl_grave_brings_kitty_back() {
    isolated("fork::app_shortcuts::client_tests::ctrl_grave_brings_kitty_back", || {
        super::reset();
        settings::give(Some(kitty_on_ctrl_grave()));
        let mut rig = Rig::start();
        let (mut kitty, mut other) = kitty_minimized(&mut rig);

        rig.state.press_physical(&[KEY_LEFTCTRL, KEY_GRAVE]);
        other.sync(&mut rig);
        kitty.sync(&mut rig);
        assert!(kitty_is_back(&rig), "Ctrl+` brought kitty's window forward with the keyboard");
        // The chord was the person's: ` reached neither window.
        let keys: Vec<_> = other.client.keys.iter().chain(&kitty.client.keys).collect();
        assert!(!keys.iter().any(|(k, _)| *k == KEY_GRAVE), "` went to a window: {keys:?}");
        settings::give(None);
    });
}

#[test]
fn without_the_shortcut_ctrl_grave_is_olos() {
    isolated("fork::app_shortcuts::client_tests::without_the_shortcut_ctrl_grave_is_olos", || {
        super::reset();
        settings::give(Some(ForkSettings::default()));
        let mut rig = Rig::start();
        let (mut kitty, mut other) = kitty_minimized(&mut rig);

        rig.state.press_physical(&[KEY_LEFTCTRL, KEY_GRAVE]);
        other.sync(&mut rig);
        kitty.sync(&mut rig);
        assert!(!kitty_is_back(&rig), "with no shortcut of the person's, Ctrl+` left kitty minimized");
        settings::give(None);
    });
}
