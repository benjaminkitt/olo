//! The fork's own settings in Preferences (FORK.md): kept in
//! `~/.config/olo/fork.json` (`olo_fork_settings`), not upstream's
//! `Settings`, so they are read and written here rather than through
//! `Prefs::edit`. app_server reads the file again when it changes.

use olo_fork_settings::{ForkSettings, SWIPES};
use olo_kit::widgets::MenuField;

use crate::form::Ui;

/// The workspace swipe's pop-up label.
pub const SWIPE_LABEL: &str = "Workspace swipe:";

/// The fork's pop-ups in Touchpad (label and choices), for the window's
/// width (`touchpad::menus`).
pub fn touchpad_menus() -> Vec<(&'static str, Vec<&'static str>)> {
    vec![(SWIPE_LABEL, SWIPES.iter().map(|(_, n)| *n).collect())]
}

/// Touchpad ▸ Gestures: which fingers swiped sideways change workspaces
/// (owner, 2026-12-12: "allowing you to pick which gesture you want to
/// trigger it"). `drag` is the fingers Drag with: uses, which libinput
/// keeps for dragging; the same count is said to do nothing here.
pub fn workspace_swipe(ui: &mut Ui, drag: u8, divider: f32, width: f32) {
    let path = olo_fork_settings::path();
    let now = ForkSettings::load(&path).workspace_swipe;
    let names = SWIPES.iter().map(|(_, n)| olo_kit::words::of_text(n)).collect();
    let selected = SWIPES.iter().position(|(n, _)| *n == now).unwrap_or(1);
    ui.add(MenuField::new("workspace-swipe", names, selected).label(SWIPE_LABEL).divider(divider).width(width).on_change(move |i, _| {
        let Some((fingers, _)) = SWIPES.get(*i) else { return };
        let mut settings = ForkSettings::load(&path);
        if settings.workspace_swipe == *fingers {
            return;
        }
        settings.workspace_swipe = *fingers;
        if let Err(e) = settings.save(&path) {
            tracing::warn!(path = %path.display(), "could not save the fork's settings: {e}");
        }
        crate::prefs().redraw();
    }));
    if clashes(now, drag) {
        ui.note("Dragging uses these fingers too, so they drag instead.");
    }
}

/// The workspace swipe's fingers are the ones dragging uses (libinput
/// takes those swipes for its three- or four-finger drag).
pub fn clashes(swipe: u8, drag: u8) -> bool {
    swipe != 0 && swipe == drag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_fingers_clash() {
        assert!(clashes(3, 3));
        assert!(clashes(4, 4));
        assert!(!clashes(3, 4));
        assert!(!clashes(3, 0));
        assert!(!clashes(0, 0));
    }
}
