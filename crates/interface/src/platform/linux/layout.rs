//! What each key types on a keyboard layout, read from its keymap: what
//! [`olo_protocol::letters`] names a shortcut's keys by, and a picture of
//! the keyboard shows.

use olo_protocol::letters::{self, Typed, Types};
use xkbcommon::xkb::{self, Keycode, Keymap, Keysym, State};

/// XKB counts the keys eight on from evdev.
pub(crate) const MIN_KEYCODE: u32 = 8;

fn types(sym: Keysym) -> Types {
    Types::of(sym.raw(), xkb::keysym_to_utf32(sym))
}

pub(crate) fn typed(keymap: &Keymap, layout: xkb::LayoutIndex) -> Typed {
    letters::typed(|key, shift| match keymap.key_get_syms_by_level(Keycode::new(key + MIN_KEYCODE), layout, shift.into()) {
        [sym] => types(*sym),
        _ => Types::Nothing,
    })
}

/// What shortcuts call the key pressed: nothing for one typed with AltGr (]
/// is AltGr+9 on a German keyboard), which goes by what it types.
pub(crate) fn names(state: &State, shift: bool, keycode: Keycode) -> Option<letters::Names> {
    let key = u32::from(keycode).checked_sub(MIN_KEYCODE).filter(|key| letters::typing_keys().any(|k| k == *key))?;
    if state.key_get_level(keycode, state.key_get_layout(keycode)) > 1 {
        return None;
    }
    letters::current().names(key, shift, types(state.key_get_one_sym(keycode)))
}

/// What the keys of xkb's `layout` and `variant` type. None where xkb can't
/// load it; why is on stderr, in its own words. Blocks: it reads and
/// compiles the layout's files.
pub fn keyboard_layout(layout: &str, variant: &str) -> Option<Typed> {
    // (A name is a C string, and one with a zero in it is no layout's.)
    if layout.contains('\0') || variant.contains('\0') || xkbcommon::loaded().is_err() {
        return None;
    }
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = Keymap::new_from_names(&context, "", "", layout, variant, None, xkb::KEYMAP_COMPILE_NO_FLAGS)?;
    Some(typed(&keymap, 0))
}
