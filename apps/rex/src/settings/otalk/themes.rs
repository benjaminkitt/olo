//! Keep imported colors in the private profile. A preview owns a copy
//! of the palette and does not need the source file to be available again.

use std::path::Path;

use olo_rex_term::themes;
use olo_rex_vt::{TerminalTheme, color::MAX_THEME_BYTES, parse_ghostty_theme, parse_itermcolors, parse_palette_entry};
use olo_theme::{Palette, ThemeMode, looks};
use serde_json::json;

use super::{Effect, SchemeChoice, Settings, SettingsModel, current, profile};

pub(super) const LIGHT: &str = "client.setting.themes.light.palette";
pub(super) const DARK: &str = "client.setting.themes.dark.palette";
pub(super) const EXT_LIGHT: &str = "client.setting.themes.light.extended_palette";
pub(super) const EXT_DARK: &str = "client.setting.themes.dark.extended_palette";

pub fn resolve_theme(native: &mut Settings, look: &Palette) -> TerminalTheme {
    if crate::alternate::profile().is_none() {
        return themes::resolve_theme(native, look);
    }
    let model = current();
    model.apply_in(native, look.mode);
    model.preview(native, look)
}

impl SettingsModel {
    pub fn effective_dark(&self, mode: ThemeMode) -> bool {
        match self.text("client.setting.interface.appearance.scheme") {
            "dark" => true,
            "light" => false,
            _ => mode == ThemeMode::Dark,
        }
    }

    pub fn preview(&self, native: &Settings, look: &Palette) -> TerminalTheme {
        self.preview_for(native, look, self.effective_dark(look.mode))
    }

    /// The two configured terminal samples need only the ink and paper.
    pub(crate) fn sample_colors(&self, look: &Palette) -> [[String; 2]; 2] {
        let native = Settings::default();
        [false, true].map(|dark| {
            let sample = self.preview_for(&native, look, dark);
            [sample.foreground.to_hex(), sample.background.to_hex()]
        })
    }

    /// The editor can load the other appearance without changing this window.
    pub(super) fn preview_for(&self, native: &Settings, look: &Palette, dark: bool) -> TerminalTheme {
        let (key, ext) = if dark { (DARK, EXT_DARK) } else { (LIGHT, EXT_LIGHT) };
        let mut colors = self.choices.palettes.get(key).cloned().unwrap_or_else(|| {
            let mut settings = native.clone();
            self.apply_to(&mut settings);
            settings.scheme_choice = if dark { SchemeChoice::Dark } else { SchemeChoice::Light };
            themes::resolve_theme(&settings, look)
        });
        if self.flag(ext) {
            if !colors.extended_palette {
                colors = colors.with_generated_extended_palette(true);
            }
        } else if colors.extended_palette {
            colors.palette[16..].copy_from_slice(&olo_rex_vt::default_palette()[16..]);
            colors.extended_palette = false;
        }
        colors
    }

    /// Load a bounded Ghostty or iTerm palette on the action worker.
    pub fn import_theme(&mut self, path: &Path) -> Result<Effect, String> {
        let request = self.review_import(path)?;
        if request.conflict() {
            return Err("That name is in use. Choose another name.".into());
        }
        request.apply(self).map(|_| Effect::Palette)
    }

    pub(crate) fn review_import(&self, path: &Path) -> Result<super::ThemeImport, String> {
        let name = path.file_stem().and_then(|s| s.to_str()).filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control)).ok_or("Choose a theme with a name.")?;
        let bytes = profile::read_file(path, MAX_THEME_BYTES as u64).map_err(|e| e.to_string())?;
        let text = std::str::from_utf8(&bytes).map_err(|_| "The theme must contain UTF-8 text.")?;
        let colors = if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("itermcolors")) || text.trim_start().starts_with('<') {
            parse_itermcolors(name, text)?
        } else {
            parse_ghostty_theme(name, text)?
        };
        // Keep the indices the file explicitly set, including colors equal to xterm.
        let mut kept = Vec::new();
        if colors.extended_palette {
            let mut seen = [false; 256];
            for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
                if key.trim() == "palette"
                    && let Some((index, _)) = parse_palette_entry(value.trim().trim_matches('"'))
                    && index >= 16
                    && !std::mem::replace(&mut seen[index as usize], true)
                {
                    kept.push(index);
                }
            }
        }
        super::ThemeImport::new(self, colors, kept)
    }

    pub fn change_theme(&mut self, name: &str, mode: ThemeMode) -> Result<Effect, String> {
        let id = if self.effective_dark(mode) { DARK } else { LIGHT };
        self.set_palette(id, name)
    }

    pub(super) fn set_palette(&mut self, id: &str, value: &str) -> Result<Effect, String> {
        let value = value.trim();
        let mode = if id == DARK { ThemeMode::Dark } else { ThemeMode::Light };
        if let Some(colors) = self.custom_by_name(value) {
            if colors.is_light() != (id == LIGHT) {
                return Err("Choose a theme for the selected appearance.".into());
            }
            self.select_custom(colors);
            return Ok(Effect::Palette);
        }
        if value.contains('=') {
            let mut colors = self.choices.palettes.get(id).cloned().unwrap_or_else(|| {
                let original = looks::terminal(self.text(id)).unwrap_or_else(|| looks::resolve(looks::DEFAULT).terminal(mode));
                themes::from_olo_terminal(&original)
            });
            for entry in value.split(',') {
                let (index, color) = parse_palette_entry(entry.trim()).ok_or("Use a palette index and a color, such as 1=#cc3311.")?;
                colors.palette[index as usize] = color;
                colors.extended_palette |= index >= 16;
            }
            if colors.extended_palette {
                self.choices.values.insert(if id == DARK { EXT_DARK } else { EXT_LIGHT }.into(), json!(true));
            }
            self.choices.values.insert(id.into(), json!(colors.name));
            self.choices.palettes.insert(id.into(), colors);
        } else {
            let selected = if value.is_empty() {
                String::new()
            } else if let Some(theme) = looks::terminal(value) {
                theme.id
            } else if self.choices.palettes.get(id).is_some_and(|theme| theme.name.eq_ignore_ascii_case(value)) {
                return Ok(Effect::Palette);
            } else {
                let normalize = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
                let query = normalize(value);
                if query.is_empty() {
                    return Err("Enter a theme name.".into());
                }
                let choices = looks::terminals(looks::DEFAULT, mode);
                let mut matches = choices.iter().filter(|t| normalize(&t.name).contains(&query) || normalize(&t.id).contains(&query));
                let found = matches.next().ok_or("No terminal theme matches that name.")?;
                if matches.next().is_some() {
                    return Err("More than one theme matches. Enter the full name.".into());
                }
                found.id.clone()
            };
            self.choices.palettes.remove(id);
            self.choices.values.insert(id.into(), json!(selected));
        }
        Ok(Effect::Palette)
    }
}
