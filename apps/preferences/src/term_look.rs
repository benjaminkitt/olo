//! How a terminal's window looks, for the two apps that have terminals
//! (Terminal's pane and Olo Rex Client's, each its Appearance): the
//! text's size, its colours, where a window's tabs are. One page for
//! both, so the two read and work alike; each app's own settings
//! (`olo_protocol::TermLook`), which it follows live.
//!
//! They were each app's Settings menu (Text Size, Colors, Tabs), kept in
//! a file of the app's own, until an app's settings came to one place
//! (Ben, 2026-12-01). Bigger and Smaller stay in the apps' View menus,
//! with their keys, and change the size set here.

use olo_kit::{SharedString, theme};
use olo_protocol::{Settings, TermLook, TermScheme};
use olo_theme::{ThemeMode, looks};

use crate::form::Ui;

/// The labels' column: the pop-ups begin on one edge.
const LABELS: [&str; 3] = ["Size:", "In light:", "In dark:"];

/// A size as its pop-up says it: "12", "10.5".
fn said(size: f32) -> String {
    if size.fract() == 0.0 { format!("{size:.0}") } else { format!("{size}") }
}

/// The page: `comes` is the size the app's text comes at and `sizes`
/// what its pop-up offers (the one set among them, where it is none of
/// those); `of` finds the app's look in the settings.
pub fn ui(ui: &mut Ui, comes: f32, sizes: &[f32], of: fn(&mut Settings) -> &mut TermLook) {
    ui_with_text(ui, comes, sizes, of, None, None);
}

/// Terminal adds Font and Style above Size. Rex keeps its existing controls.
pub fn ui_with_text(ui: &mut Ui, comes: f32, sizes: &[f32], of: fn(&mut Settings) -> &mut TermLook, extra: Option<fn(&mut Ui, f32)>, tabs: Option<fn(&mut Ui)>) {
    let look = {
        let mut s = ui.s.clone();
        of(&mut s).clone()
    };
    let divider = if extra.is_some() { crate::form::divider_for(&["Font:", "Style:", "Size:", "In light:", "In dark:"]) } else { crate::form::divider_for(&LABELS) };
    ui.bbox("Text", |ui| {
        if let Some(extra) = extra {
            extra(ui, divider);
        }
        let now = look.size(comes);
        let mut offered = sizes.to_vec();
        if !offered.iter().any(|s| (s - now).abs() < 0.01) {
            offered.push(now);
            offered.sort_by(f32::total_cmp);
        }
        let names: Vec<SharedString> =
            offered.iter().map(|s| if (s - comes).abs() < 0.01 { olo_kit::tr!("{} (as it comes)", said(*s)).to_string().into() } else { SharedString::from(said(*s)) }).collect();
        let at = offered.iter().position(|s| (s - now).abs() < 0.01).unwrap_or(0);
        // (The size it comes at is kept as "none set", so it follows the
        // app's own should that change.)
        ui.menu(
            "term-text-size",
            names,
            at,
            |f| {
                let f = f.label("Size:").divider(divider);
                let width = f.natural_width().max(divider + 150.0);
                f.width(width)
            },
            move |s, i| {
                if let Some(size) = offered.get(i) {
                    of(s).text_size = if (size - comes).abs() < 0.01 { 0.0 } else { *size };
                }
            },
        );
        ui.note("In points. Bigger Text and Smaller Text, in the View menu, change it too.");
    });
    ui.bbox("Colors", |ui| {
        for (scheme, label) in [(TermScheme::Auto, "Light or dark, as the desktop is"), (TermScheme::Light, "Always light"), (TermScheme::Dark, "Always dark")] {
            ui.radio(label, look.scheme == scheme, move |s| of(s).scheme = scheme);
        }
        // For each: the look's own (whatever Preferences ▸ Themes has,
        // followed as it changes), or one chosen here, which stays: any
        // theme's.
        let palette = theme::palette();
        // Both menus need room for the translated theme choices, even
        // when the person has picked a different color scheme.
        let defaults = [ThemeMode::Light, ThemeMode::Dark].map(|mode| SharedString::from(olo_kit::tr!("As in Themes ({})", palette.terminal_in(mode).name)));
        for (mode, label, id, chosen) in [(ThemeMode::Light, "In light:", "term-light-colors", &look.light_colors), (ThemeMode::Dark, "In dark:", "term-dark-colors", &look.dark_colors)] {
            let all = looks::terminals(&palette.theme, mode);
            let dark = mode == ThemeMode::Dark;
            let mut names = vec![defaults[usize::from(dark)].clone()];
            names.extend(all.iter().map(|t| SharedString::from(t.name.clone())));
            let ids: Vec<String> = all.iter().map(|t| t.id.clone()).collect();
            let at = chosen.as_deref().and_then(|c| ids.iter().position(|i| i == c)).map_or(0, |i| i + 1);
            ui.menu(
                id,
                names,
                at,
                |f| {
                    let f = f.label(label).divider(divider).room_for(defaults.clone());
                    let width = f.natural_width().max(divider + 220.0);
                    f.width(width)
                },
                move |s, i| {
                    let picked = i.checked_sub(1).and_then(|i| ids.get(i).cloned());
                    let look = of(s);
                    if dark { look.dark_colors = picked } else { look.light_colors = picked }
                },
            );
        }
    });
    ui.bbox("Tabs", |ui| {
        ui.radio("Along the top of the window", !look.side_tabs, move |s| of(s).side_tabs = false);
        ui.radio("Down its side", look.side_tabs, move |s| of(s).side_tabs = true);
        if let Some(more) = tabs {
            more(ui);
        }
    });
}
