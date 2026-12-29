//! Appearance settings for colours, Night Mode, window titles, the
//! pointer and Deskbar icons.

use std::sync::{Arc, Mutex};

use olo_kit::{SharedString, metrics as m};
use olo_protocol::{NightLightMode, ThemePreference};
use olo_xdg::cursors::Theme;

use crate::{Msg, form::Ui};

struct PointerThemes {
    request: u64,
    shown: Option<Arc<[Theme]>>,
}

static POINTER_THEMES: Mutex<PointerThemes> = Mutex::new(PointerThemes { request: 0, shown: None });

pub fn refresh_pointer_themes() {
    drop(read_pointer_themes(olo_xdg::cursors::themes));
}

pub(crate) fn read_pointer_themes(scan: impl FnOnce() -> Vec<Theme> + Send + 'static) -> std::thread::JoinHandle<()> {
    let request = {
        let mut themes = POINTER_THEMES.lock().unwrap();
        themes.request += 1;
        themes.request
    };
    let proxy = olo_kit::proxy();
    std::thread::spawn(move || {
        let found = scan();
        let mut themes = POINTER_THEMES.lock().unwrap();
        if themes.request == request && themes.shown.as_deref() != Some(found.as_slice()) {
            themes.shown = Some(found.into());
            drop(themes);
            proxy.send(Msg::Redraw);
        }
    })
}

pub fn ui(ui: &mut Ui) {
    let a = ui.s.appearance.clone();
    let width = ui.width() - 2.0 * m::WINDOW_INSET;
    let divider = crate::form::divider_for(&["Schedule", "Pointer:", "For:", "From:"]).max(128.0);
    ui.small_notes(true);
    ui.settings_section("Theme", |ui| {
        ui.row(|ui| {
            for (pref, label) in [(ThemePreference::Light, "Light"), (ThemePreference::Dark, "Dark"), (ThemePreference::Auto, "Automatic")] {
                ui.radio(label, a.theme == pref, move |s| s.appearance.theme = pref);
            }
        });
    });
    let night = a.night_light.clone();
    ui.settings_section("Night Mode", |ui| {
        let modes = [(NightLightMode::Off, "Off"), (NightLightMode::On, "On"), (NightLightMode::Scheduled, "Scheduled")];
        ui.choose("night-mode", &modes, &night.mode, |f| f.label("Schedule").divider(divider).width(width), |s, v| s.appearance.night_light.mode = v);
        // The schedule also sets when Automatic turns dark.
        let schedule = night.mode == NightLightMode::Scheduled || a.theme == ThemePreference::Auto;
        if night.mode == NightLightMode::Off && !schedule {
            ui.note("Choose On or Scheduled to adjust warmth.");
        }
        if schedule {
            ui.row(|ui| {
                ui.text("night-start", &night.start, |f| f, |c| c.label("From:").divider(divider).width(divider + 88.0), |s, v| s.appearance.night_light.start = v);
                ui.text("night-end", &night.end, |f| f, |c| c.label("To:").width(90.0), |s, v| s.appearance.night_light.end = v);
            });
        }
        if night.mode == NightLightMode::Scheduled {
            ui.check("Shift gradually, starting at From", night.gradual, |s, v| s.appearance.night_light.gradual = v);
            if night.gradual {
                let n = night.gradual_minutes.clamp(1, 180);
                ui.slider(
                    "night-gradual",
                    n as f32,
                    1.0..=180.0,
                    |s| s.step(1.0).label("Shift over").value_text(minutes_text(n)),
                    |s, v| s.appearance.night_light.gradual_minutes = (v.round() as u32).clamp(1, 180),
                );
            }
        }
        if night.mode != NightLightMode::Off {
            let text = format!("{} K", night.temperature);
            ui.slider(
                "warmth",
                night.temperature as f32,
                2500.0..=6000.0,
                |s| s.step(100.0).label("Warmth").value_text(text).limits("Warmer", "Cooler"),
                |s, k| s.appearance.night_light.temperature = k as u32,
            );
        }
    });
    ui.settings_section("Window titles", |ui| {
        let size = ui.s.tab_font_size;
        ui.slider("title-size", size, 10.0..=16.0, |s| s.step(1.0).label("Window title size").value_text(format!("{size:.0} pt")), |s, v| s.tab_font_size = v);
        let chars = ui.s.tab_title_chars as f32;
        ui.slider("title-chars", chars, 20.0..=200.0, |s| s.step(10.0).label("Longest window title").value_text(olo_kit::tr!("{} characters", chars as u32)), |s, v| s.tab_title_chars = v as u32);
    });
    ui.settings_section("Desktop", |ui| {
        let loaded = POINTER_THEMES.lock().unwrap().shown.clone();
        let themes = loaded.as_deref().unwrap_or_default();
        let pointer = a.pointer();
        let mut choices: Vec<(String, &str)> = vec![(String::new(), "Olo")];
        choices.extend(themes.iter().map(|t| (t.id.clone(), t.name.as_str())));
        let missing = !pointer.is_empty() && !themes.iter().any(|t| t.id == pointer);
        if missing {
            choices.push((pointer.to_owned(), pointer));
        }
        ui.choose(
            "pointer",
            &choices,
            &pointer.to_owned(),
            |f| f.label("Pointer:").divider(divider).width(width).tip(olo_kit::words::of("Olo updates the cursors it draws as soon as the theme loads. Restart apps that draw their own cursors.")),
            |s, v| s.appearance.pointer = Some(v),
        );
        if missing && loaded.is_some() {
            ui.note("This theme is unavailable. Olo’s pointer is the fallback.");
        }
        ui.check("Show icons in the Deskbar menu", a.menu_icons, |s, v| s.appearance.menu_icons = v);
        ui.check("Reduce motion", a.reduce_motion(), |s, v| s.appearance.reduce_motion = Some(v));
        // A new window glows a moment, to catch the eye.
        let choices = [2u32, 3, 5, 8, 10, 15, 30];
        let mut names: Vec<SharedString> = choices.iter().map(|n| olo_kit::words::count(u64::from(*n), "1 second", "{n} seconds").into()).collect();
        let i = match choices.iter().position(|&c| c == a.glow_seconds) {
            Some(i) => i,
            None => {
                names.push(olo_kit::words::count(u64::from(a.glow_seconds), "1 second", "{n} seconds").into());
                names.len() - 1
            }
        };
        ui.check("Glow new windows", a.glow_new_windows, |s, v| s.appearance.glow_new_windows = v);
        ui.enabled_if(a.glow_new_windows, |ui| {
            ui.menu(
                "glow-seconds",
                names,
                i,
                |f| f.label("For:").divider(divider).width(width),
                move |s, i| {
                    if let Some(&c) = choices.get(i) {
                        s.appearance.glow_seconds = c;
                    }
                },
            );
        });
    });
}

/// "45 minutes", "1 hour", "2 hours 30 minutes".
fn minutes_text(n: u32) -> String {
    let hours = |h| olo_kit::words::count(h, "1 hour", "{n} hours");
    let minutes = |m| olo_kit::words::count(m, "1 minute", "{n} minutes");
    match (u64::from(n / 60), u64::from(n % 60)) {
        (0, m) => minutes(m),
        (h, 0) => hours(h),
        (h, m) => format!("{} {}", hours(h), minutes(m)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn minutes_said_plainly() {
        assert_eq!(super::minutes_text(1), "1 minute");
        assert_eq!(super::minutes_text(45), "45 minutes");
        assert_eq!(super::minutes_text(60), "1 hour");
        assert_eq!(super::minutes_text(90), "1 hour 30 minutes");
        assert_eq!(super::minutes_text(180), "3 hours");
    }
}
