//! Which key of the keyboard's layout each shortcut is on.
//!
//! A shortcut names its key as a US keyboard has it ([`Chord::key`]: C is
//! evdev's 46). On a US keyboard that is also the key that types C. On
//! Dvorak the key at US C types J, and C is at US I, so ⌘C is the key at
//! US I: a shortcut goes by the letter, wherever the layout has it.
//! [`Letters`] is the one place that says which key that is. app_server
//! matches the desktop's shortcuts with it, the kit a program's
//! ([`Letters::read`]), and every label is written with it
//! ([`Chord::label`]).
//!
//! A layout that types fewer than 13 of A to Z without modifiers
//! (Russian, Greek, Arabic) keeps the US places and the US labels. On
//! every other one the keys are given out in this order, each once:
//!
//! 1. A to Z go to the keys that type them.
//! 2. So do 0 to 9, with or without Shift (French has them with Shift). A
//!    letter or digit no key types keeps its US place where that is free.
//! 3. `-`, `=`, `,`, `.` and `/` go to the keys that type them alone. Where
//!    none types `=`, it goes to the one that types `+`: Zoom In is ⌘+ on a
//!    German keyboard.
//! 4. ` goes to the key that types it alone, or its US place, or the key
//!    left of Z where that has a character of its own: it switches an
//!    app's windows, beside Tab or as near as there is.
//! 5. \ goes to the key that types it alone.
//! 6. [ and ] go together, as they are Back and Forward: to the keys that
//!    type them alone, or their US places, or the two keys right of L
//!    (⌘Ö and ⌘Ä on a German keyboard).
//! 7. What is left goes to its US place where that is free, and otherwise
//!    to the key that types it with Shift: ⌘/ is ⇧⌘7 on a German keyboard,
//!    and ⇧⌘/ is ⇧⌘ß, as ? is there. Some have no key at all.
//!
//! A key no name fits (German ß) is a key of its own, by its place.

use std::sync::{
    Arc, LazyLock, RwLock,
    atomic::{AtomicU64, Ordering},
};

use crate::shortcuts::{Chord, Keys};

/// The characters of a US keyboard's keys, each row from its first evdev
/// code, alone and with Shift. (` comes after ' there, and \ before Z.)
const US: [(u32, &str, &str); 4] = [(2, "1234567890-=", "!@#$%^&*()_+"), (16, "qwertyuiop[]", "QWERTYUIOP{}"), (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"), (43, "\\zxcvbnm,./", "|ZXCVBNM<>?")];

/// Keys other keyboards have and a US one doesn't: beside the left Shift
/// (ISO's), beside the right one (Brazil's and Japan's) and Japan's ¥.
const MORE: [u32; 3] = [BESIDE_Z, BESIDE_SHIFT, YEN];

/// The key left of Z on most of Europe's keyboards.
pub const BESIDE_Z: u32 = 86;
/// The key left of the right Shift on Brazil's and Japan's.
pub const BESIDE_SHIFT: u32 = 89;
/// The key left of Delete on Japan's.
pub const YEN: u32 = 124;

/// Added to the code of a key at a US place that no name fits (German ß,
/// at US -). A release from before this reads such a shortcut as on a key
/// no keyboard has, and leaves it alone.
pub(crate) const OWN: u32 = 4096;

/// How many of A to Z a layout types to go by its letters.
const LATIN: usize = 13;

/// What a key types, alone or with Shift.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Types {
    #[default]
    Nothing,
    Char(char),
    /// Nothing yet: an accent for the letter after it.
    Accent(char),
}

/// The accents of the dead keys' keysyms, from dead_grave's on. (◌ for
/// one Unicode has no character of its own for.)
const DEAD: (u32, &str) = (0xfe50, "`´^~¯˘˙¨˚˝ˇ¸˛ͺ゛゜◌◌◌◌᾿῾◌◌◌◌◌◌◌◌◌◌");

impl Types {
    /// What `keysym` types, `character` being the one xkb has for it (0:
    /// none).
    pub fn of(keysym: u32, character: u32) -> Types {
        if let Some(accent) = keysym.checked_sub(DEAD.0).and_then(|i| DEAD.1.chars().nth(i as usize)) {
            return Types::Accent(accent);
        }
        char::from_u32(character).filter(|c| !c.is_control()).map_or(Types::Nothing, Types::Char)
    }

    /// What to show on the key.
    pub fn shown(self) -> Option<char> {
        match self {
            Types::Nothing => None,
            Types::Char(c) | Types::Accent(c) => Some(c),
        }
    }
}

/// The keys that type, by their evdev codes: a US keyboard's in its
/// order, then [`MORE`].
pub fn typing_keys() -> impl Iterator<Item = u32> {
    US.iter().flat_map(|(first, row, _)| *first..first + row.len() as u32).chain(MORE)
}

/// The US key that types `c` alone.
pub fn us_key(c: char) -> Option<u32> {
    US.iter().find_map(|(first, row, _)| row.find(c).map(|i| first + i as u32))
}

/// What the US key `key` types, alone or with Shift.
fn us_char(key: u32, shift: bool) -> Option<char> {
    US.iter().find_map(|(first, alone, shifted)| (if shift { shifted } else { alone }).chars().nth(key.checked_sub(*first)? as usize))
}

/// How a US key's name came to the key that has it here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum On {
    /// The key types it.
    Typed,
    /// By its US place: no key types it, and this one had no name.
    Place,
    /// The key types it with Shift, and has another name too.
    Shift,
}

/// What `pressed` is called: a shortcut on the first of its names comes
/// before one on another, unless the person recorded that one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Names {
    pub first: Chord,
    /// Of a symbol the key types with Shift (⌘/ is pressed as ⇧⌘7 on a
    /// German keyboard); and by its place, where a shortcut recorded on
    /// another layout has it so (the key left of Z is one of its own on a
    /// German keyboard, and \ on a UK one).
    pub also: [Option<Chord>; 2],
}

impl Names {
    pub fn all(self) -> impl Iterator<Item = Chord> {
        std::iter::once(self.first).chain(self.also.into_iter().flatten())
    }
}

/// What each key of a layout types: `types(key, shift)` for every one of
/// [`typing_keys`].
pub type Typed = Vec<(u32, [Types; 2])>;

/// `types` asked of every key that types.
pub fn typed(types: impl Fn(u32, bool) -> Types) -> Typed {
    typing_keys().map(|key| (key, [types(key, false), types(key, true)])).collect()
}

/// Whether a layout goes by its letters.
pub fn is_latin(typed: &Typed) -> bool {
    ('a'..='z').filter(|&c| typed.iter().any(|(_, t)| t[0] == Types::Char(c))).count() >= LATIN
}

/// Whether the key left of Z types something that no other key does. (xkb
/// has it on every layout: where it doesn't, the keyboards are without it.)
pub fn needs_key_beside_z(typed: &Typed) -> bool {
    let here = typed.iter().find(|(key, _)| *key == BESIDE_Z).map_or(Types::Nothing, |(_, t)| t[0]);
    here != Types::Nothing && typed.iter().all(|(key, t)| *key == BESIDE_Z || !t.contains(&here))
}

/// A layout's keys as shortcuts name them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Letters {
    typed: Typed,
    /// Each US key, the key it is on here, and how. Empty where the US
    /// places are kept (a US keyboard, Russian).
    on: Vec<(u32, u32, On)>,
}

impl Letters {
    pub fn of(typed: Typed) -> Letters {
        if !is_latin(&typed) {
            return Letters::default();
        }
        let mut here = Letters { typed, on: Vec::new() };
        let (letters, digits) = ('a'..='z', "1234567890".chars());
        for c in letters.clone() {
            here.name(c, 0, c);
        }
        for c in digits.clone() {
            let _ = here.name(c, 0, c) || here.name(c, 1, c);
        }
        for c in letters.chain(digits) {
            here.place(&[(c, c)]);
        }
        for c in "-=,./".chars() {
            let _ = here.name(c, 0, c) || (c == '=' && here.name(c, 0, '+'));
        }
        let _ = here.name('`', 0, '`') || here.place(&[('`', '`')]) || here.beside_z('`');
        for c in "\\;'".chars() {
            here.name(c, 0, c);
        }
        let typed = here.unnamed('[', 0).is_some() && here.unnamed(']', 0).is_some();
        if typed || !(here.place(&[('[', '['), (']', ']')]) || here.place(&[('[', ';'), (']', '\'')])) {
            here.name('[', 0, '[');
            here.name(']', 0, ']');
        }
        for c in "-=,./`\\;'[]".chars() {
            here.place(&[(c, c)]);
        }
        for c in "-=,./`\\;'[]".chars() {
            if let (Some(us), Some(key)) = (us_key(c), here.with_shift(c))
                && here.key_of(us).is_none()
            {
                here.on.push((us, key, On::Shift));
            }
        }
        if here.on.iter().all(|(us, key, on)| us == key && *on == On::Typed) { Letters::default() } else { here }
    }

    /// A key without a name that types `c` (with Shift for a `level` of
    /// 1): the one at its US place, or else the first.
    fn unnamed(&self, c: char, level: usize) -> Option<u32> {
        let keys = || self.typed.iter().filter(|(key, t)| t[level] == Types::Char(c) && self.name_of(*key).is_none()).map(|(key, _)| *key);
        keys().find(|key| us_key(c) == Some(*key)).or_else(|| keys().next())
    }

    /// Give `c`'s US name to a key that types `typed`.
    fn name(&mut self, c: char, level: usize, typed: char) -> bool {
        let Some((us, key)) = us_key(c).zip(self.unnamed(typed, level)) else { return false };
        self.on.push((us, key, On::Typed));
        true
    }

    /// Give each first character's US name to the second's US place, where
    /// it has no key yet and all those places are free.
    fn place(&mut self, places: &[(char, char)]) -> bool {
        let keys: Vec<(u32, u32)> = places.iter().filter_map(|&(c, at)| Some((us_key(c)?, us_key(at)?))).collect();
        let free = keys.iter().all(|&(us, key)| self.key_of(us).is_none() && self.name_of(key).is_none());
        if free {
            self.on.extend(keys.iter().map(|&(us, key)| (us, key, On::Place)));
        }
        free
    }

    /// Give `c`'s US name to the key left of Z, where that has no name and
    /// types what no other key does.
    fn beside_z(&mut self, c: char) -> bool {
        let free = self.name_of(BESIDE_Z).is_none() && needs_key_beside_z(&self.typed);
        if let Some(us) = us_key(c).filter(|_| free) {
            self.on.push((us, BESIDE_Z, On::Place));
        }
        free
    }

    /// The first key that types `c` with Shift.
    fn with_shift(&self, c: char) -> Option<u32> {
        self.typed.iter().find(|(_, t)| t[1] == Types::Char(c)).map(|(key, _)| *key)
    }

    /// The US key `key` is named for.
    fn name_of(&self, key: u32) -> Option<u32> {
        self.on.iter().find(|(_, k, on)| *k == key && *on != On::Shift).map(|(us, ..)| *us)
    }

    /// The key a US key is on, and how.
    fn key_of(&self, us: u32) -> Option<(u32, On)> {
        self.on.iter().find(|(u, ..)| *u == us).map(|(_, key, on)| (*key, *on))
    }

    fn types(&self, key: u32) -> [Types; 2] {
        self.typed.iter().find(|(k, _)| *k == key).map_or([Types::Nothing; 2], |(_, t)| *t)
    }

    /// The chord as shortcuts name it, of the keys `pressed`.
    pub fn read(&self, pressed: Chord) -> Names {
        let own = match us_char(pressed.key, false) {
            Some(_) => Some(Chord { key: OWN + pressed.key, ..pressed }),
            None => Some(pressed).filter(|p| MORE.contains(&p.key)),
        };
        let named = if self.on.is_empty() { Some(pressed.key) } else { self.name_of(pressed.key) }.map(|key| Chord { key, ..pressed });
        let first = named.or(own).unwrap_or(pressed);
        Names { first, also: [self.borrowed(pressed), own.filter(|own| *own != first)] }
    }

    /// The one name of the keys `named` is pressed on, whichever of their
    /// names it is by: two shortcuts on the same keys come to the same
    /// here. None where no key types a part of it.
    pub fn settled(&self, named: Keys) -> Option<Keys> {
        let one = |chord| self.press(chord).map(|pressed| self.read(pressed).first);
        let then = match named.then {
            Some(then) => Some(one(then)?),
            None => None,
        };
        Some(Keys { first: one(named.first)?, then })
    }

    /// What a key press is called ([`Letters::read`], Shift alone said of
    /// its modifiers), where `types` is what came of it. None for a letter or
    /// a digit where a US keyboard has something else and its places are
    /// kept: a program that types with a keymap of its own has its few keys
    /// anywhere, and means the letter.
    pub fn names(&self, key: u32, shift: bool, types: Types) -> Option<Names> {
        let astray = self.on.is_empty() && matches!(types, Types::Char(c) if c.is_ascii_alphanumeric() && us_char(key, false) != Some(c.to_ascii_lowercase()));
        (!astray).then(|| self.read(Chord { shift, ..Chord::new(key) }))
    }

    /// The name `pressed` has by what it types with Shift: of a symbol
    /// that borrows it, or of one with Shift where the symbol borrows it.
    fn borrowed(&self, pressed: Chord) -> Option<Chord> {
        let Types::Char(c) = self.types(pressed.key)[1] else { return None };
        let borrows = |us: &u32| self.with_shift(c) == Some(pressed.key) && matches!(self.key_of(*us), Some((_, On::Shift)));
        let alone = || us_key(c).filter(borrows).map(|key| Chord { key, shift: false, ..pressed });
        let shifted = || typing_keys().find(|us| us_char(*us, true) == Some(c)).filter(borrows).map(|key| Chord { key, ..pressed });
        pressed.shift.then(|| alone().or_else(shifted)).flatten()
    }

    /// The keys to press for `named`, a chord as shortcuts name it. None
    /// where no key types it.
    pub fn press(&self, named: Chord) -> Option<Chord> {
        if named.key > OWN {
            return Some(Chord { key: named.key - OWN, ..named });
        }
        let Some(alone) = us_char(named.key, false).filter(|_| !self.on.is_empty()) else { return Some(named) };
        let (key, on) = self.key_of(named.key)?;
        if on != On::Shift {
            return Some(Chord { key, ..named });
        }
        let c = if named.shift { us_char(named.key, true)? } else { alone };
        Some(Chord { key: self.with_shift(c)?, shift: true, ..named })
    }

    /// The name now of the keys an app of Olo's took for `saved` while its
    /// shortcuts went by the character typed alone: ⌘Ü was ⌘[ on a German
    /// keyboard, by its US place, as nothing there types [. `saved` itself
    /// where it is on those keys still, or on the ones that recorded it.
    pub(crate) fn moved(&self, saved: Chord) -> Chord {
        if self.press(saved) == Some(saved) {
            return saved;
        }
        let was = |pressed: Chord| {
            let c = match self.types(pressed.key)[usize::from(pressed.shift)] {
                Types::Char(c) if c.is_ascii_graphic() => c.to_ascii_lowercase(),
                _ => return pressed,
            };
            // (A symbol's name was the US key it is on, with Shift or not
            // as it is there.)
            let alone = us_key(c);
            let key = alone.or_else(|| typing_keys().find(|us| us_char(*us, true) == Some(c))).unwrap_or(pressed.key);
            Chord { key, shift: alone.is_none() || (pressed.shift && c.is_ascii_alphabetic()), ..pressed }
        };
        let took: Vec<Names> = typing_keys().flat_map(|key| [false, true].map(|shift| Chord { key, shift, ..saved })).filter(|p| was(*p) == saved).map(|p| self.read(p)).collect();
        match took.first() {
            Some(names) if !took.iter().any(|names| names.all().any(|n| n == saved)) => names.first,
            _ => saved,
        }
    }

    /// Whether the key `named` is on types it, or only has its place.
    pub fn types_it(&self, named: u32) -> bool {
        self.on.is_empty() || matches!(self.key_of(named), Some((_, On::Typed)))
    }

    /// Whether any symbol is typed with Shift alone here, and so shares a
    /// chord with another name.
    pub(crate) fn any_borrows(&self) -> bool {
        self.on.iter().any(|(.., on)| *on == On::Shift)
    }

    /// Whether `named` goes by the key's place, which has another name on
    /// some layouts.
    pub(crate) fn by_place(named: Chord) -> bool {
        named.key > OWN || MORE.contains(&named.key)
    }

    /// Whether `named`'s symbol is typed with Shift here, so its shortcut
    /// takes the Shift that is another's to have.
    pub(crate) fn borrows_shift(&self, named: Chord) -> bool {
        matches!(self.key_of(named.key), Some((_, On::Shift)))
    }

    /// The letter `key` types, of A to Z.
    pub fn letter(&self, key: u32) -> Option<char> {
        let c = if self.on.is_empty() { us_char(key, false) } else { self.types(key)[0].shown() };
        c.filter(char::is_ascii_lowercase)
    }

    /// What is written on `key`: its digit, its letter as a capital, what
    /// else it types alone. None for a key that types nothing (or, by the
    /// US places, for one a US keyboard hasn't).
    pub fn cap(&self, key: u32) -> Option<char> {
        if self.on.is_empty() {
            return us_char(key, false).map(|c| c.to_ascii_uppercase());
        }
        if let Some(digit) = self.name_of(key).and_then(|us| us_char(us, false)).filter(char::is_ascii_digit)
            && self.key_of(us_key(digit)?) == Some((key, On::Typed))
        {
            return Some(digit);
        }
        let [alone, shifted] = self.types(key).map(Types::shown);
        let alone = alone?;
        // (Turkish has İ over i and I over ı.)
        let capital = shifted.filter(|c| c.is_uppercase() && alone.is_lowercase()).or_else(|| {
            let mut upper = alone.to_uppercase();
            upper.next().filter(|_| upper.next().is_none())
        });
        Some(capital.unwrap_or(alone))
    }

    /// How to write `named`'s key on this layout, and whether Shift is
    /// pressed with it. No character for a key that types none (Esc), one
    /// no key here types, and a US keyboard's own while its places are kept.
    pub(crate) fn label(&self, named: Chord) -> (Option<char>, bool) {
        let types = named.key > OWN || !self.on.is_empty();
        match self.press(named).filter(|_| types) {
            Some(pressed) => (self.cap(pressed.key), pressed.shift),
            None => (None, named.shift),
        }
    }

    /// The character `named` asks for, where no key here types it.
    pub fn missing(&self, named: Chord) -> Option<char> {
        let shift = named.shift && self.borrows_shift(named);
        if self.press(named).is_none() { us_char(named.key, shift) } else { None }
    }

    /// Whether `named` can be a shortcut's key by what is on it here: a
    /// key of its own, or one a US keyboard hasn't.
    pub(crate) fn has(&self, named: u32) -> bool {
        let key = if named > OWN { named - OWN } else { named };
        typing_keys().any(|k| k == key) && self.cap(key).is_some()
    }
}

static CURRENT: LazyLock<RwLock<Arc<Letters>>> = LazyLock::new(RwLock::default);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The layout this program's keyboard has now. (US places before a
/// program has heard of one.)
pub fn current() -> Arc<Letters> {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The keyboard has another layout. False where its keys are as they were.
pub fn set_current(letters: Letters) -> bool {
    let mut current = CURRENT.write().unwrap_or_else(|e| e.into_inner());
    if **current == letters {
        return false;
    }
    *current = Arc::new(letters);
    changed();
    true
}

/// Shortcuts are on other keys now, or have others' keys.
pub(crate) fn changed() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// How many times the layout has changed, or the keys the person's own
/// programs have ([`crate::shortcuts::set_command_keys`]): what is kept of
/// labels is good for as long as this says the same.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}
