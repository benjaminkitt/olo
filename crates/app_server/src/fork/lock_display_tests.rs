//! The lock screen's minute, with and without Never.

use super::display_off;

#[test]
fn never_keeps_the_displays_on_while_locked() {
    // Locked, upstream settles on a minute; Never wins.
    assert_eq!(display_off(0, 1), 0);
}

#[test]
fn any_other_setting_keeps_the_lock_screens_minute() {
    assert_eq!(display_off(15, 1), 1);
    // Unlocked, upstream's minutes are the person's own.
    assert_eq!(display_off(15, 15), 15);
}
