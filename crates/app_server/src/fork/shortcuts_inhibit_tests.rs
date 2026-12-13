//! A real Wayland client (`test_client`), on a compositor with no
//! display, holding the keyboard and asking (or not) for every key;
//! ⌘Space pressed as a keyboard would press it.

use crate::{
    fork::test_client::Window,
    test_panels::{Rig, isolated},
};

const KEY_LEFTMETA: u32 = 125;
const KEY_SPACE: u32 = 57;

fn command_space(window: &mut Window, rig: &mut Rig) -> Vec<(u32, bool)> {
    rig.state.press_physical(&[KEY_LEFTMETA, KEY_SPACE]);
    window.sync(rig);
    std::mem::take(&mut window.client.keys)
}

const EVERY_KEY: [(u32, bool); 4] = [(KEY_LEFTMETA, true), (KEY_SPACE, true), (KEY_SPACE, false), (KEY_LEFTMETA, false)];

#[test]
fn command_space_is_olos_until_the_window_asks_for_every_key() {
    isolated("fork::shortcuts_inhibit::tests::command_space_is_olos_until_the_window_asks_for_every_key", || {
        super::reset();
        let mut rig = Rig::start();
        let mut window = Window::focused(&mut rig, "olo.test.remote-desktop");

        // Olo's: Space, under ⌘, never reaches the window.
        let olos = command_space(&mut window, &mut rig);
        assert!(!olos.contains(&(KEY_SPACE, true)), "⌘Space was Olo's before the window asked: {olos:?}");

        // Asked for: every key, as pressed, presses and releases.
        let held = window.inhibit(&mut rig);
        assert_eq!(command_space(&mut window, &mut rig), EVERY_KEY);

        // The wish withdrawn: Olo's again.
        held.destroy();
        window.sync(&mut rig);
        let olos = command_space(&mut window, &mut rig);
        assert!(!olos.contains(&(KEY_SPACE, true)), "⌘Space was Olo's once the wish was withdrawn: {olos:?}");
    });
}
