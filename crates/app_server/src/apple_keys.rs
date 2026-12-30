//! Apple's keyboards with the 2021 top row: the Magic Keyboards (2021 and
//! 2024: with Touch ID, a keypad, or neither) and the built-in keyboards
//! of the MacBooks on Apple silicon (all but the 13" Pros, whose row is a
//! Touch Bar). Their top row and their Globe (Fn) key come as the kernel's
//! hid-apple gives them, from `magic_keyboard_2021_and_2024_fn_keys`
//! (`hidinput_apple_event` picks that table for every Apple keyboard on
//! the SPI or host bus but the 13" Pros'). With its default (fnmode 1,
//! and 3 picks 1 for an Apple keyboard) the row types its printed
//! features (brightness, Mission Control, Spotlight, dictation, Do Not
//! Disturb, media, volume) and F1–F12 with Fn held;
//! `KeyboardSettings::fkeys_first` turns that round here, per keyboard,
//! with no root (hid-apple's parameter is the whole machine's, and
//! root's). The row's Do Not Disturb key comes as `KEY_SLEEP`, which
//! logind would take to suspend the computer: Olo holds that from logind
//! (power.rs) and makes it Do Not Disturb.

use std::{collections::BTreeSet, path::Path};

/// Apple's vendor ids: USB, and Bluetooth's.
const APPLE: [u32; 2] = [0x05ac, 0x004c];
/// Their product ids (hid-ids.h): 2021's, then 2024's (plain, with Touch
/// ID, with a keypad).
const MAGIC: [u32; 6] = [0x029c, 0x029a, 0x029f, 0x0320, 0x0321, 0x0322];
/// linux/input.h's buses a MacBook's own keyboard is on: SPI (M1:
/// "Apple SPI Keyboard") and the SoC's own (M2 and later, through the
/// DockChannel: "Apple MTP keyboard").
const BUS_SPI: u32 = 0x1c;
const BUS_HOST: u32 = 0x19;
/// The MacBooks whose row is a Touch Bar, which hid-apple gives another
/// table (hid-ids.h): the 13" Pros of 2020 (M1) and 2022 (M2).
const TOUCH_BAR: [u32; 2] = [0x0341, 0x0354];

/// The row: each F-key and what it's printed with.
pub const ROW: [(u32, u32); 12] = [
    (59, 224), // F1: brightness down
    (60, 225), // F2: brightness up
    (61, 120), // F3: Mission Control (KEY_SCALE)
    (62, 217), // F4: Spotlight (KEY_SEARCH)
    (63, 248), // F5: dictation, as the microphone's mute
    (64, 142), // F6: Do Not Disturb (KEY_SLEEP)
    (65, 165), // F7: previous
    (66, 164), // F8: play or pause
    (67, 163), // F9: next
    (68, 113), // F10: mute
    (87, 114), // F11: volume down
    (88, 115), // F12: volume up
];

pub const KEY_FN: u32 = 464;
pub const KEY_SLEEP: u32 = 142;

/// The Apple row belongs to a registered device, identified by its event
/// name. A USB device can have the same product and vendor IDs.
#[derive(Debug, Default)]
pub struct Keyboards(BTreeSet<String>);

pub enum RowKey {
    Key(u32),
    Globe,
    DoNotDisturb,
}

impl Keyboards {
    pub fn add(&mut self, sys: &Path, device: String, ids: (u32, u32)) -> bool {
        has_apple_row(sys, &device, ids) && self.0.insert(device)
    }

    pub fn remove(&mut self, device: impl FnOnce() -> String) {
        if !self.0.is_empty() {
            self.0.remove(&device());
        }
    }

    pub fn route(&self, device: impl FnOnce() -> String, code: u32, fkeys: impl FnOnce() -> bool) -> Option<RowKey> {
        if self.0.is_empty() || !self.0.contains(&device()) {
            return None;
        }
        if code == KEY_FN {
            return Some(RowKey::Globe);
        }
        let code = if fkeys() { fkeys_first(code) } else { code };
        Some(if code == KEY_SLEEP { RowKey::DoNotDisturb } else { RowKey::Key(code) })
    }
}

/// Whether a device (its product and vendor ids, as smithay gives them)
/// is a 2021 or 2024 Magic Keyboard.
fn is_magic_keyboard((product, vendor): (u32, u32)) -> bool {
    APPLE.contains(&vendor) && MAGIC.contains(&product)
}

/// Whether input device `sysname` (event1), with these ids, is a keyboard
/// with the 2021 row: a Magic Keyboard, or a MacBook's own (by its bus,
/// read under `sys` once, as the device comes: SPI and host-bus ids are
/// the kernel's for the machine and may be another USB product's too).
pub fn has_apple_row(sys: &Path, sysname: &str, (product, vendor): (u32, u32)) -> bool {
    if is_magic_keyboard((product, vendor)) {
        return true;
    }
    if vendor != APPLE[0] || TOUCH_BAR.contains(&product) {
        return false;
    }
    let bus = std::fs::read_to_string(sys.join("class/input").join(sysname).join("device/id/bustype")).ok().and_then(|b| u32::from_str_radix(b.trim(), 16).ok());
    matches!(bus, Some(BUS_SPI | BUS_HOST))
}

/// `key` from the row with F-keys first: an F-key is its feature, a
/// feature its F-key (Fn held gives the other, as the kernel sends it).
pub fn fkeys_first(key: u32) -> u32 {
    ROW.iter()
        .find_map(|&(f, m)| {
            if key == m {
                Some(f)
            } else if key == f {
                Some(m)
            } else {
                None
            }
        })
        .unwrap_or(key)
}

/// The Globe key pressed and let go with nothing between.
#[derive(Debug, Default)]
pub struct Globe {
    down: Option<(std::time::Instant, bool)>,
}

impl Globe {
    /// A key from the keyboard: true when the Globe key was pressed and
    /// let go alone, quickly (not held for Fn+key, nor long).
    pub fn feed(&mut self, key: u32, pressed: bool, now: std::time::Instant) -> bool {
        match (key == KEY_FN, pressed) {
            (true, true) => {
                self.down = Some((now, true));
                false
            }
            (true, false) => self.down.take().is_some_and(|(at, alone)| alone && now.duration_since(at) < std::time::Duration::from_millis(800)),
            (false, true) => {
                if let Some((_, alone)) = &mut self.down {
                    *alone = false;
                }
                false
            }
            (false, false) => false,
        }
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Which keyboards have the row (so that their Do Not Disturb key
    /// isn't a sleep key), on a stand-in sysfs: each input device's bus
    /// as the kernel gives it (`/sys/class/input/eventN/device/id`).
    #[test]
    fn keyboards_with_the_row() {
        let scratch = super::test_dir::new("olo-apple-row-");
        let sys = scratch.path().join("sys");
        let put = |event: &str, bus: &str| {
            let id = sys.join("class/input").join(event).join("device/id");
            std::fs::create_dir_all(&id).unwrap();
            std::fs::write(id.join("bustype"), format!("{bus}\n")).unwrap();
        };
        // A MacBook Pro 14" (M1 Pro, J314s), read 2026-12-11: "Apple SPI
        // Keyboard", bus 001c, 05ac:0342; its F6 (the moon) was a sleep
        // key, which suspended the computer.
        put("event1", "001c");
        // A 16" M2 Max's: "Apple MTP keyboard" on the host bus, 05ac:0353.
        put("event2", "0019");
        // A 13" Pro of 2020 (M1; a Touch Bar for its row): SPI, 05ac:0341.
        put("event3", "001c");
        // A Magic Keyboard with Touch ID over USB (05ac:029f) and another
        // over Bluetooth (Apple's Bluetooth vendor ID).
        put("event4", "0003");
        put("event5", "0005");
        // A ThinkPad's (AT keyboard, bus 0011) and a USB keyboard with an
        // id a MacBook's has, which isn't a MacBook's.
        put("event6", "0011");
        put("event7", "0003");
        // (smithay gives product, vendor.)
        assert!(has_apple_row(&sys, "event1", (0x0342, 0x05ac)));
        assert!(has_apple_row(&sys, "event2", (0x0353, 0x05ac)));
        assert!(!has_apple_row(&sys, "event3", (0x0341, 0x05ac)));
        assert!(has_apple_row(&sys, "event4", (0x029f, 0x05ac)));
        assert!(has_apple_row(&sys, "event5", (0x0321, 0x004c)));
        assert!(!has_apple_row(&sys, "event6", (0x0001, 0x0001)));
        assert!(!has_apple_row(&sys, "event7", (0x0342, 0x05ac)));
        // A device gone before it was read.
        assert!(!has_apple_row(&sys, "event9", (0x0342, 0x05ac)));

        let mut keyboards = Keyboards::default();
        let ids = (0x0342, 0x05ac);
        keyboards.add(&sys, "event1".into(), ids);
        keyboards.add(&sys, "event7".into(), ids);
        // Key routing uses only the cached decision after registration.
        std::fs::remove_dir_all(sys).unwrap();
        let moon_on = |keyboards: &Keyboards, name: &str| keyboards.route(|| name.into(), KEY_SLEEP, || false);
        assert!(matches!(moon_on(&keyboards, "event1"), Some(RowKey::DoNotDisturb)));
        assert!(moon_on(&keyboards, "event7").is_none(), "USB Sleep must reach the ordinary key path");
        keyboards.remove(|| "event1".into());
        assert!(moon_on(&keyboards, "event1").is_none(), "Unplugged device must lose its Apple row");
        assert!(moon_on(&keyboards, "event7").is_none(), "USB Sleep must still reach the ordinary key path");
    }

    #[test]
    fn the_row_turned_round() {
        assert_eq!(fkeys_first(224), 59);
        assert_eq!(fkeys_first(59), 224);
        assert_eq!(fkeys_first(KEY_SLEEP), 64);
        assert_eq!(fkeys_first(88), 115);
        assert_eq!(fkeys_first(30), 30);
        for (f, m) in ROW {
            assert_eq!(fkeys_first(fkeys_first(f)), f);
            assert_eq!(fkeys_first(fkeys_first(m)), m);
        }
    }

    #[test]
    fn globe_alone_only() {
        let (mut g, t) = (Globe::default(), Instant::now());
        assert!(!g.feed(KEY_FN, true, t));
        assert!(g.feed(KEY_FN, false, t + Duration::from_millis(120)));
        // Fn held for F1: not alone.
        assert!(!g.feed(KEY_FN, true, t));
        assert!(!g.feed(59, true, t + Duration::from_millis(50)));
        assert!(!g.feed(59, false, t + Duration::from_millis(90)));
        assert!(!g.feed(KEY_FN, false, t + Duration::from_millis(150)));
        // Held a long time: not a press.
        assert!(!g.feed(KEY_FN, true, t));
        assert!(!g.feed(KEY_FN, false, t + Duration::from_secs(2)));
    }
}
