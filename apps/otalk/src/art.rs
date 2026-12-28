//! The kit falls back to these drawings when Olo has no installed copy.

macro_rules! icons {
    ($($name:literal),+ $(,)?) => {
        pub(crate) static ICONS: &[(&str, &[u8])] = &[
            $(($name, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/icons/svg/", $name, ".svg")))),+
        ];
    };
}

include!("../../../crates/otalk-lang/src/standalone_icons.rs");

pub(super) fn register() {
    olo_xdg::register_embedded_icons(ICONS);
}

#[test]
fn standalone_icons_draw_without_installed_data() {
    assert!(ICONS.iter().map(|(name, _)| *name).eq(otalk_lang::guide::icons::STANDALONE.iter().copied()));
    assert!(ICONS.windows(2).all(|pair| pair[0].0 < pair[1].0));
    for &(name, bytes) in ICONS {
        assert!(olo_xdg::svg::render(bytes, 16, true).is_some(), "Cannot draw {name} at 16 px.");
    }
}
