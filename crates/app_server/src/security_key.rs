//! A security key's typing (a YubiKey's one-time code, or the password
//! someone keeps there: a touch types it through a USB keyboard of its
//! own) is taken here and passed to nobody, so a stray touch types nothing
//! where it lands. When a password window waits for the key, a touch goes
//! to it instead (FIDO2's user presence, `olo_fido`) and types nothing at
//! all. As many touches in a row as are asked for (each within `ROW` of
//! the last; `SecurityKeySettings::touches`, three unless fewer are
//! chosen) type what the last of them holds into the focused window, or
//! the lock screen, as the key would have. A key is told from a keyboard
//! by the device (`olo_protocol::keyboards::security_key`), never by
//! timing or the text.
//!
//! Whether a touch types is settled at its first key, and then each key
//! goes on as it comes. Nothing waits for the touch to end: a key set to
//! type no Enter doesn't say when it does, and an Enter typed by hand
//! would get ahead of a code still held back. The times are the events'
//! own, so a busy app_server doesn't run two touches together. Each key
//! plugged in has touches of its own, also beside another of its model.

use std::time::Duration;

use smithay::backend::input::InputTime;

/// Touches this close together are in a row.
pub const ROW: Duration = Duration::from_secs(3);
/// A key's characters come milliseconds apart: one that comes after a
/// longer pause is another touch's.
const PAUSE: Duration = Duration::from_millis(400);
const KEY_ENTER: u32 = 28;
const KEY_KPENTER: u32 = 96;

/// The touches seen, and those going on.
#[derive(Default, Debug)]
pub struct Taps {
    /// How many touches in this row have typed nothing so far.
    row: u8,
    /// The device whose row it is.
    row_of: String,
    keys: Vec<SecurityKey>,
}

/// One security key, plugged in.
#[derive(Default, Debug)]
struct SecurityKey {
    device: String,
    /// The touch going on. One that ended with no Enter stays here until
    /// the next key.
    touch: Option<Touch>,
    /// The latest timestamp in this run of the device clock, in microseconds.
    last: u64,
    /// The keys down that went through.
    down: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Touch {
    /// Its keys go through.
    Types,
    /// They don't, and it is one more of its row once it ends.
    Counts,
    /// They don't, and it is none of a row: something came in between, or
    /// no touch types.
    Dropped,
}

impl Taps {
    /// Whether `key` of the security key `device`, pressed or let go of at
    /// `time`, goes through, where `touches` in a row type (0: none ever
    /// do).
    pub fn feed(&mut self, device: &str, key: u32, pressed: bool, time: InputTime, touches: u8) -> bool {
        let at = self.keys.iter().position(|k| k.device == device).unwrap_or_else(|| {
            self.keys.push(SecurityKey { device: device.to_owned(), ..Default::default() });
            self.keys.len() - 1
        });
        let security_key = &mut self.keys[at];
        // libinput can deliver keys out of order. Ignore small reversals.
        // A clock that went back farther than a row could last starts a
        // new row. Keep releases paired with presses that reached the app.
        if Duration::from_micros(security_key.last.saturating_sub(time.micros())) > ROW {
            security_key.last = time.micros();
            if self.row_of == device {
                self.row = 0;
            }
            if security_key.touch != Some(Touch::Dropped) {
                security_key.touch = None;
            }
        }
        let now = time.micros().max(security_key.last);
        let since = Duration::from_micros(now - security_key.last);
        security_key.last = now;
        let down = security_key.down.iter().position(|&down| down == key);
        if !pressed {
            // (Whatever became of its touch since: a key let through stays
            // down until it is let go of.)
            let went = down.map(|down| security_key.down.swap_remove(down)).is_some();
            if matches!(key, KEY_ENTER | KEY_KPENTER) {
                self.ended(at);
            }
            return went;
        }
        if since > PAUSE {
            self.ended(at);
        }
        let touch = match self.keys[at].touch {
            Some(touch) => touch,
            None => {
                if since > ROW || self.row_of != device {
                    self.row = 0;
                    device.clone_into(&mut self.row_of);
                }
                let touch = match touches {
                    0 => Touch::Dropped,
                    _ if self.row.saturating_add(1) >= touches => Touch::Types,
                    _ => Touch::Counts,
                };
                tracing::info!(before = self.row, ?touch, "a security key's touch");
                if touch == Touch::Types {
                    self.row = 0;
                }
                touch
            }
        };
        let security_key = &mut self.keys[at];
        security_key.touch = Some(touch);
        let types = touch == Touch::Types;
        if types && down.is_none() {
            security_key.down.push(key);
        }
        types
    }

    /// The touch of the key at `at` has ended. (Another key's touch since it
    /// began has a row of its own.)
    fn ended(&mut self, at: usize) {
        let security_key = &mut self.keys[at];
        if security_key.touch.take() == Some(Touch::Counts) && security_key.device == self.row_of {
            self.row = self.row.saturating_add(1);
        }
    }

    /// A key, a click, a finger or a pen of the person's: the touches before
    /// it are no row with the ones after. One that types goes on typing.
    pub fn interrupted(&mut self) {
        self.row = 0;
        self.drop_touches(|touch| touch == Touch::Counts);
    }

    /// The screen locks or unlocks, and what is left of a touch would land
    /// on the other side of it. Or another number of touches is chosen: the
    /// ones before it were made for the last choice.
    pub fn stopped(&mut self) {
        self.row = 0;
        self.drop_touches(|_| true);
    }

    /// The keyboard goes to another window, or a menu: what is left of a
    /// touch that types was meant for the one before.
    pub fn keyboard_moved(&mut self) {
        self.drop_touches(|touch| touch == Touch::Types);
    }

    /// `device` is unplugged: the keys it held down, to let go of. (The next
    /// one plugged in may get its name, and none of its touches.)
    pub fn unplugged(&mut self, device: &str) -> Vec<u32> {
        if self.row_of == device {
            self.row = 0;
            self.row_of.clear();
        }
        let at = self.keys.iter().position(|k| k.device == device);
        at.map(|at| self.keys.swap_remove(at).down).unwrap_or_default()
    }

    fn drop_touches(&mut self, which: impl Fn(Touch) -> bool) {
        for touch in self.keys.iter_mut().filter_map(|k| k.touch.as_mut()).filter(|touch| which(**touch)) {
            *touch = Touch::Dropped;
        }
    }
}
