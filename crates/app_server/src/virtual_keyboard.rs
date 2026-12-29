//! A program's own keyboard (`zwp_virtual_keyboard_v1`): one drawn on the
//! screen, an input method passing on what it doesn't take, a tool that
//! types.
//!
//! Its keys mean what the keymap it brings says, and a real keyboard's what
//! the person chose. The seat has one keymap, so it is changed as the keys
//! change hands: the program's before a key of its keyboard's, and the
//! person's before the next real key, or as the program's keyboard goes. The
//! desktop's shortcuts go by the one there is (`AnvilState::read_letters`).
//! An input method brings back the keymap it was given, which is the
//! person's: nothing changes for that.
//!
//! The person's comes back from its own text, kept while it is away: its
//! layout's files may be gone by then. A program's keyboard finds what it
//! had said to hold, and which of its layouts it was on, as it left them.

use std::{collections::HashMap, sync::Arc};

use smithay::{
    backend::input::{Event as _, InputEvent},
    input::keyboard::{Layout, xkb},
    wayland::virtual_keyboard::{VirtualKeyboardBackend, VirtualKeyboardDevice, VirtualKeyboardHandler, VirtualKeyboardSpecialEvent},
};
use tracing::{debug, warn};

use crate::{
    input_handler::KeyAction,
    state::{AnvilState, Backend},
};

#[derive(Debug, Default)]
pub struct VirtualKeymaps {
    /// The program's keymap the seat has now.
    on_seat: Option<OnSeat>,
    /// The person's keymap, as a program that was given it brings it back.
    /// None until a program brings one.
    own: Option<String>,
    /// The last one brought that was the person's.
    like_own: Option<Arc<str>>,
    /// What each program's keyboard with a keymap of its own holds.
    held: HashMap<VirtualKeyboardDevice, Held>,
    /// Modifiers sent as a mask on the person's own layout.
    shared: HashMap<VirtualKeyboardDevice, u32>,
    /// The key being handled is a program's.
    typing: bool,
}

/// A program's keymap, on the seat.
#[derive(Debug, Clone)]
struct OnSeat {
    /// The program's keyboard. (It may have brought another keymap since.)
    device: VirtualKeyboardDevice,
    keymap: Arc<str>,
    left: Left,
}

/// How the person's keymap was when it left the seat.
#[derive(Debug, Clone, Copy)]
struct Left {
    caps_lock: bool,
    num_lock: bool,
    layout: Layout,
}

/// The modifiers and the layout of a program's keyboard, as xkb has them.
#[derive(Debug, Clone, Copy, Default)]
struct Held {
    /// Those it said it holds, with no key of theirs down.
    depressed: u32,
    latched: u32,
    locked: u32,
    layout: u32,
}

/// What `keymap` says once it has been sent to a program and back.
fn sent_back(keymap: &xkb::Keymap) -> Option<String> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    let read = xkb::Keymap::new_from_string(&context, text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)?;
    Some(read.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1))
}

impl<B: Backend + 'static> AnvilState<B> {
    /// `device`'s keys come next: the seat has its keymap, or the person's
    /// where it brought none of its own.
    fn keymap_of(&mut self, device: &VirtualKeyboardDevice) {
        let Some(theirs) = device.keymap() else { return self.own_keymap() };
        let is = |keymap: Option<&Arc<str>>| keymap.is_some_and(|k| Arc::ptr_eq(k, &theirs));
        if is(self.virtual_keymaps.on_seat.as_ref().map(|on| &on.keymap)) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        // (There is none of a program's on the seat before this is known.)
        if self.virtual_keymaps.own.is_none() {
            self.virtual_keymaps.own = keyboard.with_xkb_state(self, |context| {
                let xkb = context.xkb().lock().unwrap();
                // SAFETY: read only, the state's own keymap, not kept.
                sent_back(unsafe { xkb.keymap() })
            });
        }
        let Some(own) = &self.virtual_keymaps.own else {
            warn!("can't keep the keyboard's keymap, so a virtual keyboard goes without its own");
            return;
        };
        if is(self.virtual_keymaps.like_own.as_ref()) || **own == *theirs {
            self.virtual_keymaps.like_own = Some(theirs);
            return self.own_keymap();
        }
        let left = self.virtual_keymaps.on_seat.as_ref().map(|on| on.left).unwrap_or_else(|| {
            let mods = keyboard.modifier_state();
            let layout = keyboard.with_xkb_state(self, |context| context.xkb().lock().unwrap().active_layout());
            Left { caps_lock: mods.caps_lock, num_lock: mods.num_lock, layout }
        });
        self.keep_held();
        if let Err(e) = keyboard.set_keymap_from_string(self, theirs.to_string()) {
            warn!(?e, "can't load a virtual keyboard's keymap");
            return;
        }
        self.virtual_keymaps.on_seat = Some(OnSeat { device: device.clone(), keymap: theirs, left });
        if let Some(held) = self.virtual_keymaps.held.get(device).copied() {
            let down = keyboard.modifier_state().serialized.depressed;
            keyboard.with_xkb_state(self, |mut context| context.set_modifier_mask(down | held.depressed, held.latched, held.locked, held.layout));
        }
        self.read_letters();
    }

    /// The program's keymap leaves the seat: what its keyboard holds is kept
    /// for when it comes back.
    fn keep_held(&mut self) {
        let Some(OnSeat { device, keymap, .. }) = self.virtual_keymaps.on_seat.clone() else { return };
        // (By the numbers of a keymap that has been replaced, it is nothing.)
        if device.keymap().is_none_or(|now| !Arc::ptr_eq(&now, &keymap)) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let now = keyboard.modifier_state().serialized;
        let held = self.virtual_keymaps.held.entry(device).or_default();
        *held = Held { depressed: held.depressed, latched: now.latched, locked: now.locked, layout: now.layout_effective };
    }

    /// A key of a real keyboard comes next: the seat has the person's
    /// keymap, with its locks as they were.
    pub(crate) fn own_keymap(&mut self) {
        // (Every real key comes by here: the text is copied only to go back.)
        if self.virtual_keymaps.on_seat.is_none() {
            return;
        }
        let Some(own) = self.virtual_keymaps.own.clone() else { return };
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        self.keep_held();
        if let Err(e) = keyboard.set_keymap_from_string(self, own) {
            // (The next key tries again.)
            warn!(?e, "can't load the keyboard's keymap again after a virtual keyboard's");
            return;
        }
        let Some(OnSeat { left, .. }) = self.virtual_keymaps.on_seat.take() else { return };
        keyboard.with_xkb_state(self, |mut context| {
            if context.xkb().lock().unwrap().active_layout() != left.layout {
                context.set_layout(left.layout);
            }
        });
        let mut mods = keyboard.modifier_state();
        if (mods.caps_lock, mods.num_lock) != (left.caps_lock, left.num_lock) {
            (mods.caps_lock, mods.num_lock) = (left.caps_lock, left.num_lock);
            keyboard.set_modifier_state(mods);
            keyboard.advertise_modifier_state(self);
        }
        self.backend_data.update_led_state(keyboard.led_state());
        self.read_letters();
    }

    /// Before a key, whoever's: the person's keymap for one that isn't a
    /// program's.
    pub(crate) fn keymap_for_key(&mut self) {
        if !self.virtual_keymaps.typing {
            self.own_keymap();
        }
    }

    /// Whether the key being handled is a program's.
    pub(crate) fn virtual_keyboard_typing(&self) -> bool {
        self.virtual_keymaps.typing
    }

    /// Whether the keymap on the seat is the person's.
    pub(crate) fn has_own_keymap(&self) -> bool {
        self.virtual_keymaps.on_seat.is_none()
    }

    /// Whether the keymap on the seat is one `device` brought.
    fn has_seat(&self, device: &VirtualKeyboardDevice) -> bool {
        self.virtual_keymaps.on_seat.as_ref().is_some_and(|on| on.device == *device)
    }

    /// Smithay has released the keyboard's keys. It can't release a Shift
    /// sent only as a mask, since another keyboard might still hold it.
    fn forget_virtual_modifiers(&mut self, device: &VirtualKeyboardDevice) {
        self.virtual_keymaps.held.remove(device);
        let Some(gone) = self.virtual_keymaps.shared.remove(device) else { return };
        if gone == 0 || !self.has_own_keymap() {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let now = keyboard.modifier_state().serialized;
        let other = self.virtual_keymaps.shared.values().fold(0, |bits, mask| bits | mask);
        let keys = keyboard.pressed_keys();
        keyboard.with_xkb_state(self, |mut context| {
            let mut keep = (now.depressed & !gone) | other;
            if !keys.is_empty() {
                // Ask the current layout which modifiers the remaining
                // keys hold, including a physical Shift held in both places.
                let xkb = context.xkb().lock().unwrap();
                // SAFETY: the seat keeps the keymap alive under this lock.
                let mut state = xkb::State::new(unsafe { xkb.keymap() });
                state.update_mask(0, 0, now.locked, 0, 0, now.layout_effective);
                for &key in &keys {
                    state.update_key(key, xkb::KeyDirection::Down);
                }
                keep |= state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
            }
            if keep != now.depressed {
                context.set_modifier_mask(keep, now.latched, now.locked, now.layout_effective);
            }
        });
    }

    /// The person's keymap is another one now, and on the seat.
    pub(crate) fn own_keymap_changed(&mut self) {
        let VirtualKeymaps { held, typing, .. } = std::mem::take(&mut self.virtual_keymaps);
        self.virtual_keymaps = VirtualKeymaps { held, typing, ..Default::default() };
    }
}

impl<B: Backend + 'static> VirtualKeyboardHandler for AnvilState<B> {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        match event {
            InputEvent::Keyboard { event } => {
                self.keymap_of(&event.device());
                self.virtual_keymaps.typing = true;
                let action = self.keyboard_key_to_action::<VirtualKeyboardBackend>(event);
                self.virtual_keymaps.typing = false;
                match action {
                    KeyAction::None | KeyAction::Quit | KeyAction::Run(_) | KeyAction::ToggleDecorations => self.process_common_key_action(action),
                    // VT switching and output changes are out-of-scope for virtual keyboards.
                    action => debug!(?action, "ignoring key action from a virtual keyboard"),
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers { device, mods_depressed, mods_latched, mods_locked, group }) => {
                self.keymap_of(&device);
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.with_xkb_state(self, |mut context| context.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group));
                }
                if self.has_seat(&device) {
                    self.virtual_keymaps.held.entry(device).or_default().depressed = mods_depressed;
                } else if self.has_own_keymap() {
                    self.virtual_keymaps.shared.insert(device, mods_depressed);
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device }) => {
                self.forget_virtual_modifiers(&device);
            }
            InputEvent::DeviceRemoved { device } => {
                if self.has_seat(&device) {
                    self.own_keymap();
                }
                self.forget_virtual_modifiers(&device);
            }
            _ => (),
        }
    }
}
