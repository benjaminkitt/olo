//! What each key types on the keyboard's layout, read from its keymap:
//! what [`olo_protocol::letters`] names a shortcut's keys by.

use olo_protocol::letters::{Letters, Typed, Types, typed};
use smithay::input::keyboard::{XkbConfig, xkb};

fn read(keymap: &xkb::Keymap, layout: u32) -> Typed {
    typed(|key, shift| match keymap.key_get_syms_by_level(xkb::Keycode::new(key + 8), layout, shift.into()) {
        [sym] => Types::of(sym.raw(), xkb::keysym_to_utf32(*sym)),
        _ => Types::Nothing,
    })
}

#[cfg(test)]
thread_local! {
    /// How often this thread has read what every key types.
    pub static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Each layout of `keymap`, in its order.
pub fn layouts(keymap: &xkb::Keymap) -> Vec<Letters> {
    #[cfg(test)]
    READ.with(|n| n.set(n.get() + 1));
    (0..keymap.num_layouts()).map(|layout| Letters::of(read(keymap, layout))).collect()
}

/// What the keys of `config` type, where xkb has such a layout.
pub fn build(config: &XkbConfig<'_>) -> Option<Typed> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(&context, config.rules, config.model, config.layout, config.variant, config.options.clone(), xkb::KEYMAP_COMPILE_NO_FLAGS)?;
    Some(read(&keymap, 0))
}

#[cfg(test)]
mod tests {
    use olo_protocol::{
        Chord, Keys, Platform,
        letters::set_current,
        shortcuts::{CommandShortcut, KeyboardProfile, Shortcut, Whose, bindings_with, shadowed, working_keys},
    };

    use super::*;
    use crate::keymap::{Action, Focus, Keymap, Options, Out};

    fn letters(layout: &str, variant: &str) -> Letters {
        Letters::of(build(&XkbConfig { layout, variant, ..Default::default() }).unwrap_or_else(|| panic!("this computer has no layout {layout} {variant}")))
    }

    /// Every program and the desktop find a shortcut's key here, and every
    /// menu and tip is labelled with it, on the layouts people have: with
    /// the wrong key ⌘Z closes a window, and with the wrong label nobody
    /// finds ⌘[.
    #[test]
    fn each_shortcut_is_on_the_key_that_types_it_and_says_so() {
        crate::test_panels::isolated("letters::tests::each_shortcut_is_on_the_key_that_types_it_and_says_so", || {
            let (q, w, y, u, i, p, open, close) = (16, 17, 21, 22, 23, 25, 26, 27);
            let (l, semicolon, apostrophe, grave, backslash, z, m, comma, period, slash) = (38, 39, 40, 41, 43, 44, 50, 51, 52, 53);
            let (one, seven, zero, minus, equal, beside_z) = (2, 8, 11, 12, 13, 86);
            // The shortcut as it is stored, the key it is on, and its label.
            for (layout, variant, expected) in [
                ("us", "", vec![("Cmd+C", 46, "⌘C"), ("Cmd+BracketLeft", open, "⌘["), ("Shift+Cmd+Slash", slash, "⇧⌘/")]),
                ("us", "dvorak", vec![("Cmd+C", i, "⌘C"), ("Cmd+BracketLeft", minus, "⌘["), ("Cmd+Slash", open, "⌘/"), ("Cmd+Comma", w, "⌘,"), ("Cmd+Z", slash, "⌘Z")]),
                // (Its digits are typed with Shift.)
                ("us", "dvp", vec![("Cmd+1", 6, "⌘1"), ("Shift+Cmd+3", 5, "⇧⌘3")]),
                ("gb", "", vec![("Cmd+Grave", grave, "⌘`"), ("Cmd+Backslash", beside_z, "⌘\\")]),
                (
                    "de",
                    "",
                    vec![
                        ("Cmd+Z", y, "⌘Z"),
                        ("Cmd+BracketLeft", semicolon, "⌘Ö"),
                        ("Cmd+BracketRight", apostrophe, "⌘Ä"),
                        ("Cmd+Equal", close, "⌘+"),
                        ("Cmd+Minus", slash, "⌘-"),
                        ("Cmd+Slash", seven, "⇧⌘7"),
                        ("Shift+Cmd+Slash", minus, "⇧⌘ß"),
                        // (Keys of its own: a shortcut recorded on ß, and on Ü.)
                        ("Cmd+Key4108", minus, "⌘ß"),
                        ("Cmd+Key4122", open, "⌘Ü"),
                    ],
                ),
                (
                    "fr",
                    "",
                    vec![("Cmd+A", q, "⌘A"), ("Cmd+M", semicolon, "⌘M"), ("Cmd+Comma", m, "⌘,"), ("Cmd+1", one, "⌘1"), ("Cmd+0", zero, "⌘0"), ("Cmd+Equal", equal, "⌘="), ("Cmd+Minus", minus, "⌘)")],
                ),
                ("se", "", vec![("Cmd+BracketLeft", open, "⌘Å"), ("Cmd+BracketRight", close, "⌘¨"), ("Cmd+Equal", minus, "⌘+")]),
                ("it", "", vec![("Cmd+Grave", grave, "⌘\\"), ("Cmd+Backslash", backslash, "⌘Ù"), ("Cmd+BracketLeft", semicolon, "⌘Ò")]),
                ("hu", "", vec![("Cmd+Z", y, "⌘Z"), ("Cmd+Grave", beside_z, "⌘Í"), ("Cmd+0", grave, "⌘0")]),
                // (Its dotless ı is on US I.)
                ("tr", "", vec![("Cmd+I", apostrophe, "⌘İ"), ("Cmd+Period", slash, "⌘."), ("Cmd+Comma", backslash, "⌘,")]),
                ("br", "", vec![("Cmd+Semicolon", slash, "⌘;"), ("Cmd+Slash", 89, "⌘/")]),
                // No Latin letters: the US places and the US labels.
                ("ru", "", vec![("Cmd+C", 46, "⌘C"), ("Cmd+BracketLeft", open, "⌘["), ("Cmd+P", p, "⌘P")]),
                ("gr", "", vec![("Cmd+U", u, "⌘U"), ("Cmd+L", l, "⌘L"), ("Cmd+Period", period, "⌘."), ("Cmd+Z", z, "⌘Z"), ("Cmd+Comma", comma, "⌘,")]),
            ] {
                let letters = letters(layout, variant);
                set_current(letters.clone());
                for (stored, key, label) in expected {
                    let named: Chord = stored.parse().unwrap();
                    let pressed = letters.press(named).unwrap_or_else(|| panic!("{layout} {variant}: {stored} is on no key"));
                    assert_eq!((pressed.key, Keys::from(named).label(Platform::Mac).as_str()), (key, label), "{layout} {variant}: {stored}");
                    // Pressed, or recorded, it is that shortcut again.
                    assert!(letters.read(pressed).all().any(|name| name == named), "{layout} {variant}: {stored} pressed is {:?}", letters.read(pressed));
                }
            }
            // The Hyper key's ✦ is for its modifiers as they are pressed
            // there: a German keyboard types / with Shift.
            set_current(letters("de", ""));
            let mut hyper = KeyboardProfile::builtin(Platform::Mac);
            hyper.hyper.key = olo_protocol::shortcuts::HyperKey::CapsLock;
            let said = |p: &KeyboardProfile| ["Ctrl+Alt+Cmd+Slash", "Ctrl+Alt+Cmd+BracketLeft"].map(|k| k.parse::<Keys>().unwrap().label_in(p));
            assert_eq!(said(&hyper), ["✦⇧7", "✦Ö"]);
            hyper.hyper.shift = true;
            assert_eq!(said(&hyper), ["✦7", "⌃⌥⌘Ö"]);
            // Menus and lists say no keys that do something else, or that
            // nobody can press.
            let said = |id| working_keys(id, &KeyboardProfile::builtin(Platform::Mac)).len();
            set_current(letters("hu", ""));
            assert_eq!((said("screen-recording"), said("styled-edit.source")), (1, 0), "both are ⇧⌘6");
            set_current(letters("fr", "bepo"));
            assert_eq!((said("tracker.new"), said("tracker.back")), (1, 0), "no key types [ there");
        });
    }

    /// What the person recorded runs on every layout, by whichever name it
    /// was recorded: moved from one keyboard to another, begun by the same
    /// keys as another, or on the keys of one of their programs. One that no
    /// key types begins nothing, and takes no key.
    #[test]
    fn recorded_shortcuts_run_on_the_keys_of_the_layout() {
        crate::test_panels::isolated("letters::tests::recorded_shortcuts_run_on_the_keys_of_the_layout", || {
            let (ctrl, alt, shift, cmd) = (29, 56, 42, 125);
            let (x, t, v, seven, key_typing_y, beside_z) = (45, 20, 47, 8, 44, 86);
            // The actions of `presses`, each of keys held together, with
            // `recorded` and a program of the person's own on each of
            // `commands`.
            let runs = |layout: &str, variant: &str, recorded: &[(&str, &str)], commands: &[&str], presses: &[&[u32]]| {
                let letters = letters(layout, variant);
                set_current(letters.clone());
                let mut profile = KeyboardProfile::builtin(Platform::Mac);
                profile.shortcuts.extend(recorded.iter().map(|(id, keys)| (id.to_string(), vec![keys.to_string()])));
                let commands: Vec<_> = commands.iter().map(|keys| CommandShortcut { name: "Read".into(), command: "/bin/true".into(), keys: vec![keys.to_string()], ..Default::default() }).collect();
                let mut keymap = Keymap::default();
                keymap.set_letters(vec![letters], 0);
                keymap.set_bindings(bindings_with(&profile, &commands));
                let options = Options::from(&olo_protocol::KeyboardSettings::default());
                let mut at = std::time::Instant::now();
                let mut out = Vec::new();
                for keys in presses {
                    for (key, down) in keys.iter().map(|k| (*k, true)).chain(keys.iter().rev().map(|k| (*k, false))) {
                        at += std::time::Duration::from_millis(10);
                        out.extend(keymap.feed(key, down, at, options, Focus::Olo));
                    }
                }
                out.into_iter().filter_map(|o| if let Out::Action(Action::Shortcut(s)) = o { Some(s) } else { None }).collect::<Vec<_>>()
            };
            // Recorded on a German keyboard's key left of Z, which is \ on
            // a British one.
            assert_eq!(runs("gb", "", &[("overview", "Cmd+Key86")], &[], &[&[cmd, beside_z]]), [Shortcut::Overview]);
            // Release's keys are an app's by another name of theirs, and go
            // to the app while no window has captured the keyboard.
            assert_eq!(runs("de", "", &[("release-keyboard-capture", "Shift+Cmd+7"), ("app.copy", "Cmd+Slash")], &[], &[&[cmd, shift, seven]]), []);
            // Two groups that a US keyboard begins on two keys.
            let groups = [("overview", "Ctrl+Alt+Slash X"), ("app-overview", "Ctrl+Alt+Shift+7 Y")];
            let begun: &[u32] = &[ctrl, alt, shift, seven];
            assert_eq!(runs("de", "", &groups, &[], &[begun, &[x], begun, &[key_typing_y]]), [Shortcut::Overview, Shortcut::AppOverview]);
            // Nobody's program takes the keys that lock the screen.
            assert_eq!(runs("de", "", &[("lock", "Cmd+Slash")], &["Shift+Cmd+7"], &[&[cmd, shift, seven]]), [Shortcut::Lock]);
            // [ is on no key of a BÉPO keyboard, so ⌃⌥K and the key after it
            // do what each does by itself.
            let k = letters("fr", "bepo").press("Ctrl+Alt+K".parse().unwrap()).unwrap().key;
            assert_eq!(
                runs("fr", "bepo", &[("overview", "Ctrl+Alt+K BracketLeft"), ("app-overview", "F9")], &[], &[&[ctrl, alt, k], &[67]]),
                [Shortcut::Tile(olo_protocol::shortcuts::Tile::BottomRight), Shortcut::AppOverview]
            );
            // Nor does a program of theirs on those keys take ⌃⌥K.
            assert_eq!(runs("fr", "bepo", &[("overview", "Ctrl+Alt+K")], &["Ctrl+Alt+K BracketLeft"], &[&[ctrl, alt, k]]), [Shortcut::Overview]);
            // Locking the screen is on no key either, so theirs may have ⌃⌥K.
            assert_eq!(runs("fr", "bepo", &[("lock", "Ctrl+Alt+K BracketLeft")], &["Ctrl+Alt+K"], &[&[ctrl, alt, k]]), [Shortcut::Command(0)]);
            // Of three on the key left of Z, one alone would begin the two
            // groups of the others. It loses its keys to the first, and
            // takes none from the third.
            let groups = ["Ctrl+Alt+Backslash V", "Ctrl+Alt+Key86", "Ctrl+Alt+Backslash T"];
            let begun: &[u32] = &[ctrl, alt, beside_z];
            assert_eq!(runs("gb", "", &[], &groups, &[begun, &[v], begun, &[t]]), [Shortcut::Command(0), Shortcut::Command(2)]);
            // So does Lock, whose keys no program may have while it has them.
            let kept = [("palette", groups[0]), ("lock", groups[1])];
            assert_eq!(runs("gb", "", &kept, &groups[2..], &[begun, &[v], begun, &[t]]), [Shortcut::Palette, Shortcut::Command(0)]);
        });
    }

    /// Two shortcuts on the same keys leave one of them working: the one
    /// the person recorded, or else the one whose own Shift it is.
    /// Without the rule ⇧⌘7 on a German keyboard was whichever came first
    /// in the list.
    #[test]
    fn a_recorded_shortcut_keeps_its_keys_from_one_that_borrows_shift() {
        let mut profile = KeyboardProfile::builtin(Platform::Mac);
        let german = letters("de", "");
        let lost = |profile: &KeyboardProfile| shadowed(profile, &[], &german).into_iter().map(|s| (s.keys.to_string(), s.by)).collect::<Vec<_>>();
        profile.shortcuts.insert("app-overview".into(), vec!["Shift+Cmd+7".into()]);
        assert!(lost(&profile).contains(&("Cmd+Slash".into(), Whose::Entry("app-overview"))), "{:?}", lost(&profile));
        assert!(!lost(&profile).iter().any(|(keys, _)| keys == "Shift+Cmd+7"));
        // Both recorded: the one that says Shift has it.
        profile.shortcuts.insert("styled-edit.source".into(), vec!["Cmd+Slash".into()]);
        assert!(lost(&profile).iter().any(|(keys, _)| keys == "Cmd+Slash") && !lost(&profile).iter().any(|(keys, _)| keys == "Shift+Cmd+7"));
        // On a US keyboard they are two chords.
        assert_eq!(shadowed(&profile, &[], &letters("us", "")), []);
    }
}
