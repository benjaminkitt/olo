//! The fork's own settings in Preferences (FORK.md): kept in
//! `~/.config/olo/fork.json` (`olo_fork_settings`), not upstream's
//! `Settings`, so they are read and written here rather than through
//! `Prefs::edit`. app_server reads the file again when it changes.

use std::cell::{Cell, RefCell};

use olo_fork_settings::{AppShortcut, ForkSettings};
use olo_kit::{
    ParentElement as _, SharedString, Styled as _, div, metrics as m, px,
    widgets::{Button, MenuField, StringView},
};
use olo_protocol::Chord;

use crate::{form::Ui, server::Server};

/// Keyboard's tab of the person's own shortcuts to apps (after Power
/// Button: `keyboard::ui`).
pub const APPS_TAB: &str = "Apps";

thread_local! {
    /// Waiting for the keys of a new shortcut (app_server records them,
    /// as for Olo's own shortcuts).
    static RECORDING: Cell<bool> = const { Cell::new(false) };
    /// The app the new shortcut is for (its desktop id).
    static CHOSEN: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The apps a shortcut can be for: those the menus show, by name.
fn apps() -> Vec<(String, String)> {
    let mut apps: Vec<(String, String)> = olo_xdg::desktop_entry::all_cached().iter().filter(|e| !e.no_display && !e.name.is_empty()).map(|e| (e.id.clone(), e.name.clone())).collect();
    apps.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then_with(|| a.0.cmp(&b.0)));
    // One row a name: an app installed twice over (1Password's own entry
    // and its Flatpak-style id, both `1password`) is one app to choose.
    apps.dedup_by(|a, b| a.0 == b.0 || a.1.eq_ignore_ascii_case(&b.1));
    apps
}

/// `settings` with `keys` bringing `app` forward: replacing what those
/// keys did, so one chord is one app.
pub fn given(mut settings: ForkSettings, keys: &str, app: &str) -> ForkSettings {
    settings.app_shortcuts.retain(|s| s.keys != keys);
    settings.app_shortcuts.push(AppShortcut { keys: keys.to_owned(), app: app.to_owned() });
    settings
}

/// Keyboard ▸ Apps: the person's own shortcuts to apps (owner,
/// 2026-12-12: "Ctrl+` to open or focus Kitty"), each a chord and the
/// app it brings forward (or opens); app_server's fork/app_shortcuts.rs
/// does it.
pub fn app_shortcuts(ui: &mut Ui, server: &Server) {
    let path = olo_fork_settings::path();
    let apps = apps();
    let chosen = CHOSEN.with(|c| c.borrow().clone()).filter(|id| apps.iter().any(|(a, _)| a == id)).or_else(|| apps.first().map(|(id, _)| id.clone()));
    // The keys typed (Esc, or none: nothing given).
    if RECORDING.get()
        && let Some(recorded) = server.take_recorded()
    {
        RECORDING.set(false);
        if let (Some(chord), Some(app)) = (recorded.filter(|k| !k.is_empty()).and_then(|k| k.parse::<Chord>().ok()), chosen.as_deref()) {
            let settings = given(ForkSettings::load(&path), &chord.to_string(), app);
            if let Err(e) = settings.save(&path) {
                tracing::warn!(path = %path.display(), "could not save the fork's settings: {e}");
            }
        }
    }
    let recording = RECORDING.get();
    let platform = ui.s.keyboard.profile.platform;
    let settings = ForkSettings::load(&path);
    let name_of = |id: &str| apps.iter().find(|(a, _)| a == id).map_or_else(|| id.to_owned(), |(_, n)| n.clone());

    ui.note("Keys of your own that bring an app forward, or open it when it isn't. They come before Olo's shortcuts with the same keys.");
    ui.bbox("Your Shortcuts", |ui| {
        if settings.app_shortcuts.is_empty() {
            ui.note("None yet.");
        }
        for (i, s) in settings.app_shortcuts.iter().enumerate() {
            let keys = s.keys.parse::<Chord>().map_or_else(|_| s.keys.clone(), |c| c.label(platform));
            let label: SharedString = format!("{keys}    {}", name_of(&s.app)).into();
            let path = path.clone();
            let remove = Button::new("Remove").small().enabled(!recording).on_click(move |_, _| {
                let mut settings = ForkSettings::load(&path);
                if i < settings.app_shortcuts.len() {
                    settings.app_shortcuts.remove(i);
                }
                if let Err(e) = settings.save(&path) {
                    tracing::warn!(path = %path.display(), "could not save the fork's settings: {e}");
                }
                crate::prefs().redraw();
            });
            ui.add(div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(label))).child(remove));
        }
    });
    ui.bbox("New Shortcut", |ui| {
        let names: Vec<SharedString> = apps.iter().map(|(_, n)| SharedString::from(n.clone())).collect();
        let selected = chosen.as_ref().and_then(|id| apps.iter().position(|(a, _)| a == id)).unwrap_or(0);
        let ids: Vec<String> = apps.iter().map(|(id, _)| id.clone()).collect();
        ui.add(MenuField::new("fork-app-shortcut-app", names, selected).label("App:").on_change(move |i, _| {
            CHOSEN.with(|c| *c.borrow_mut() = ids.get(*i).cloned());
            crate::prefs().redraw();
        }));
        let server = server.clone();
        let record = Button::new(if recording { "Stop" } else { "Record Keys" }).enabled(chosen.is_some()).on_click(move |_, _| {
            let on = !RECORDING.get();
            RECORDING.set(on);
            server.take_recorded();
            server.record_shortcut(on);
            crate::prefs().redraw();
        });
        ui.add(record);
        ui.note(if recording { "Press the keys for it. Esc stops." } else { "Choose the app, then Record Keys and press the keys for it." });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_brings_forward_one_app() {
        let s = given(ForkSettings::default(), "Ctrl+Grave", "kitty");
        let s = given(s, "Super+E", "org.gnome.Nautilus");
        let s = given(s, "Ctrl+Grave", "com.mitchellh.ghostty");
        assert_eq!(s.app_for("Ctrl+Grave"), Some("com.mitchellh.ghostty"));
        assert_eq!(s.app_for("Super+E"), Some("org.gnome.Nautilus"));
        assert_eq!(s.app_shortcuts.len(), 2);
    }
}
