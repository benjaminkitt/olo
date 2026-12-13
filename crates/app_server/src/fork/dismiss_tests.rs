use super::*;

/// The palette, its shortcuts sheet and a window's menu close; the
/// panel, the dock and anything else on a layer stay.
#[test]
fn only_the_palettes_overlays_close() {
    for n in ["palette", "shortcuts", "window-menu"] {
        assert!(closes(n), "{n} closes");
    }
    for n in ["panel", "dock", "notifications", "wallpaper", "", "palette-other"] {
        assert!(!closes(n), "{n} stays");
    }
}
