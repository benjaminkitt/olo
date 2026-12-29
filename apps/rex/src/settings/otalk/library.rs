//! A named palette belongs to the private OTalk profile. The editor receives
//! colors and display names only. It never reads the rest of the preferences.

use std::hash::{DefaultHasher, Hash, Hasher};

use olo_rex_vt::{Rgb, TerminalTheme, color::generate_extended_palette, default_palette};
use olo_theme::{ThemeMode, looks};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Effect, SettingsModel,
    themes::{DARK, EXT_DARK, EXT_LIGHT, LIGHT},
};

#[cfg(test)]
mod tests;

const LIMIT: usize = 24;
const ROLES: usize = 6;
const COLORS: usize = ROLES + 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedTheme {
    colors: TerminalTheme,
    kept: Vec<u8>,
    harmonious: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    name: String,
    original: String,
    stamp: String,
    colors: Vec<String>,
    kept: Vec<u8>,
    extended: bool,
    harmonious: bool,
}

fn color(hex: &str) -> Result<Rgb, String> {
    let digits = hex.strip_prefix('#').filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let value = digits.and_then(|s| u32::from_str_radix(s, 16).ok()).ok_or("Enter a color such as #3671be.")?;
    let [_, r, g, b] = value.to_be_bytes();
    Ok(Rgb::new(r, g, b))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name == name.trim() && name.len() <= 128 && !name.chars().any(|c| c.is_control() || matches!(c, '=' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

fn valid_overrides(indices: &[u8]) -> bool {
    let mut seen = [false; 256];
    indices.len() <= 240 && indices.iter().all(|&i| i >= 16 && !std::mem::replace(&mut seen[i as usize], true))
}

impl Draft {
    fn new(colors: &TerminalTheme, original: &str, stamp: String) -> Self {
        let roles = [
            colors.background,
            colors.foreground,
            colors.cursor.unwrap_or(colors.foreground),
            colors.cursor_text.unwrap_or(colors.background),
            colors.selection_bg.unwrap_or(Rgb::new(56, 114, 212)),
            colors.selection_fg.unwrap_or(colors.foreground),
        ];
        Self {
            name: original.to_owned(),
            original: original.to_owned(),
            stamp,
            colors: roles.into_iter().chain(colors.palette_256()).map(Rgb::to_hex).collect(),
            kept: Vec::new(),
            extended: colors.extended_palette,
            harmonious: true,
        }
    }

    fn theme(&self) -> Result<TerminalTheme, String> {
        if self.colors.len() != COLORS || !valid_overrides(&self.kept) {
            return Err("The color list changed. Reload the theme.".into());
        }
        let colors = self.colors.iter().map(|hex| color(hex)).collect::<Result<Vec<_>, _>>()?;
        Ok(TerminalTheme {
            name: self.name.trim().to_owned(),
            background: colors[0],
            foreground: colors[1],
            cursor: Some(colors[2]),
            cursor_text: Some(colors[3]),
            selection_bg: Some(colors[4]),
            selection_fg: Some(colors[5]),
            palette: colors[ROLES..].to_vec(),
            extended_palette: self.extended,
        })
    }
}

fn builtin(name: &str) -> bool {
    [ThemeMode::Light, ThemeMode::Dark].into_iter().any(|mode| looks::terminals(looks::DEFAULT, mode).iter().any(|t| t.id.eq_ignore_ascii_case(name) || t.name.eq_ignore_ascii_case(name)))
}

/// The dialog names the exact colors read on the worker. An approval
/// never reopens the file or authorizes an overwrite.
#[derive(Clone)]
pub(crate) struct ThemeImport {
    colors: TerminalTheme,
    kept: Vec<u8>,
    original: Option<String>,
    stamp: String,
}

impl ThemeImport {
    pub(super) fn new(model: &SettingsModel, mut colors: TerminalTheme, kept: Vec<u8>) -> Result<Self, String> {
        if !valid_name(&colors.name) {
            return Err("Enter a theme name of up to 128 bytes without an equals sign.".into());
        }
        let mut original = None;
        if let Some(saved) = model.custom_by_name(&colors.name) {
            colors.name.clone_from(&saved.name);
            if saved != colors {
                if model.choices.custom_themes.len() >= LIMIT {
                    return Err(format!("You can keep up to {LIMIT} custom themes. Delete one before adding another."));
                }
                let name = (2..=LIMIT + 1)
                    .map(|i| {
                        let suffix = format!(" ({i})");
                        let end = saved.name.floor_char_boundary((128 - suffix.len()).min(saved.name.len()));
                        format!("{}{}", saved.name[..end].trim_end(), suffix)
                    })
                    .find(|n| model.custom_by_name(n).is_none() && !builtin(n))
                    .ok_or("That name is in use. Choose another name.")?;
                original = Some(saved.name);
                colors.name = name;
            }
        }
        Ok(Self { colors, kept, original, stamp: model.color_stamp() })
    }

    pub(super) fn conflict(&self) -> bool {
        self.original.is_some()
    }

    pub(crate) fn confirmation(&self) -> Option<String> {
        self.original.as_ref().map(|name| olo_kit::tr!("“{}” already exists. Import the new theme as “{}”?", name, self.colors.name))
    }

    pub(crate) fn apply(self, model: &mut SettingsModel) -> Result<&'static str, String> {
        if self.stamp != model.color_stamp() {
            return Err("Another window changed the saved colors. Reload them before saving.".into());
        }
        model.keep_import(self.colors, self.kept)
    }
}

impl SettingsModel {
    pub(super) fn check_library(&self) -> Result<(), String> {
        let themes = &self.choices.custom_themes;
        let mut names = std::collections::HashSet::new();
        if themes.len() > LIMIT
            || !themes.iter().all(|(key, t)| valid_name(key) && *key == t.colors.name && t.colors.palette.len() == 256 && valid_overrides(&t.kept) && names.insert(key.to_lowercase()))
        {
            return Err("The custom color collection is invalid.".into());
        }
        Ok(())
    }

    /// Compare only color settings. A font change in a second window
    /// should not interrupt an edit to the background.
    fn color_stamp(&self) -> String {
        let mut stamp = DefaultHasher::new();
        for id in [LIGHT, DARK, EXT_LIGHT, EXT_DARK] {
            self.value(id).hash(&mut stamp);
        }
        serde_json::to_vec(&(&self.choices.palettes, &self.choices.custom_themes)).expect("color records").hash(&mut stamp);
        format!("{:016x}", stamp.finish())
    }

    pub(crate) fn custom_names(&self, dark: bool) -> impl Iterator<Item = &str> {
        self.choices.custom_themes.iter().filter_map(move |(name, theme)| (theme.colors.is_light() != dark).then_some(name.as_str()))
    }

    pub(super) fn custom_by_name(&self, name: &str) -> Option<TerminalTheme> {
        let folded = name.to_lowercase();
        self.choices.custom_themes.iter().find(|(key, _)| key.to_lowercase() == folded).map(|(_, t)| t.colors.clone())
    }

    pub(super) fn select_custom(&mut self, colors: TerminalTheme) {
        let (key, ext) = if colors.is_light() { (LIGHT, EXT_LIGHT) } else { (DARK, EXT_DARK) };
        self.choices.values.insert(key.to_owned(), json!(colors.name));
        self.choices.values.insert(ext.to_owned(), json!(colors.extended_palette));
        self.choices.palettes.insert(key.to_owned(), colors);
    }

    fn keep_import(&mut self, mut colors: TerminalTheme, kept: Vec<u8>) -> Result<&'static str, String> {
        let id = if colors.is_light() { LIGHT } else { DARK };
        if let Some(saved) = self.custom_by_name(&colors.name) {
            colors.name.clone_from(&saved.name);
            if colors == saved {
                self.select_custom(saved);
                return Ok(id);
            }
        }
        self.save_custom(SavedTheme { colors, kept, harmonious: true }, "")?;
        Ok(id)
    }

    fn save_custom(&mut self, theme: SavedTheme, original: &str) -> Result<(), String> {
        let name = &theme.colors.name;
        if !valid_name(name) {
            return Err("Enter a theme name of up to 128 bytes without an equals sign.".into());
        }
        let folded = name.to_lowercase();
        if builtin(name) || self.choices.custom_themes.keys().any(|key| key != original && key.to_lowercase() == folded) {
            return Err("That name is in use. Choose another name.".into());
        }
        if !original.is_empty() {
            self.remove_custom(original)?;
        } else if self.choices.custom_themes.len() >= LIMIT {
            return Err(format!("You can keep up to {LIMIT} custom themes. Delete one before adding another."));
        }
        self.select_custom(theme.colors.clone());
        self.choices.custom_themes.insert(name.clone(), theme);
        Ok(())
    }

    fn remove_custom(&mut self, name: &str) -> Result<(), String> {
        let previous = self.choices.custom_themes.remove(name).ok_or("The theme no longer exists. Reload your colors.")?;
        for (key, ext) in [(LIGHT, EXT_LIGHT), (DARK, EXT_DARK)] {
            if self.choices.palettes.get(key) == Some(&previous.colors) {
                self.choices.values.insert(key.to_owned(), json!(""));
                self.choices.values.insert(ext.to_owned(), super::setting(ext)?.default_value());
                self.choices.palettes.remove(key);
            }
        }
        Ok(())
    }

    fn open_colors(&self, source: &str) -> Result<Value, String> {
        let theme = match source {
            "current" | "light" | "dark" => {
                let look = olo_kit::theme::palette();
                let dark = if source == "current" { self.effective_dark(look.mode) } else { source == "dark" };
                self.preview_for(&super::Settings::default(), &look, dark)
            }
            _ => {
                if let Some(key) = source.strip_prefix("saved:") {
                    self.choices.custom_themes.get(key).ok_or("The selected theme no longer exists.")?.colors.clone()
                } else {
                    let theme = source.strip_prefix("preset:").and_then(looks::terminal).ok_or("Choose a theme from the list.")?;
                    olo_rex_term::themes::from_olo_terminal(&theme)
                }
            }
        };
        let mut choices = Vec::new();
        for name in self.choices.custom_themes.keys() {
            choices.push(json!({"key":format!("saved:{name}"), "label":name}));
        }
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for t in looks::terminals(looks::DEFAULT, mode) {
                choices.push(json!({"key":format!("preset:{}", t.id), "label":t.name}));
            }
        }
        let stored = self.choices.custom_themes.get(&theme.name).filter(|t| t.colors == theme);
        let mut draft = Draft::new(&theme, stored.map_or("", |t| &t.colors.name), self.color_stamp());
        if let Some(saved) = stored {
            draft.kept.clone_from(&saved.kept);
            draft.harmonious = saved.harmonious;
        }
        Ok(json!({"draft":draft, "choices":choices}))
    }
}

#[derive(Clone, Debug)]
enum Operation {
    Load(String),
    Save(Draft),
    Delete(Draft),
    Generate(Draft),
    Standard(Draft),
}

/// An explicit local theme edit from an installed terminal workspace.
/// The native confirmation and write share the same immutable request.
#[derive(Clone, Debug)]
pub struct ThemeEdit(Operation);

impl ThemeEdit {
    pub fn label(operation: &str) -> Option<&'static str> {
        Some(match operation {
            "load" => "Load Theme",
            "generate" => "Generate",
            "standard" => "Use xterm",
            "save" => "Save Theme…",
            "delete" => "Delete Theme…",
            _ => return None,
        })
    }

    pub fn read(operation: &str, payload: &str) -> Result<Self, String> {
        if payload.len() > 8192 {
            return Err("The theme exceeds the editor’s size limit.".into());
        }
        if operation == "load" {
            return Ok(Self(Operation::Load(payload.to_owned())));
        }
        let draft: Draft = serde_json::from_str(payload).map_err(|_| "Reload the theme before editing its colors.")?;
        if !draft.original.is_empty() && !valid_name(&draft.original) {
            return Err("Reload the original theme.".into());
        }
        match operation {
            "save" => {
                if !valid_name(draft.name.trim()) {
                    return Err("Enter a theme name of up to 128 bytes without an equals sign.".into());
                }
                draft.theme()?;
                Ok(Self(Operation::Save(draft)))
            }
            "delete" if !draft.original.is_empty() => Ok(Self(Operation::Delete(draft))),
            "generate" => Ok(Self(Operation::Generate(draft))),
            "standard" => Ok(Self(Operation::Standard(draft))),
            _ => Err("Choose a theme action.".into()),
        }
    }

    pub fn confirmation(&self) -> Option<(&'static str, String, &'static str)> {
        match &self.0 {
            Operation::Save(draft) => {
                let colors = draft.theme().expect("validated color edit");
                let where_to = if colors.is_light() { olo_kit::words::tr("Light colors") } else { olo_kit::words::tr("Dark colors") };
                let message = if draft.original.is_empty() {
                    olo_kit::tr!("Save “{}” and use it for {}?", colors.name, where_to)
                } else {
                    olo_kit::tr!("Replace “{}” with “{}” and use it for {}?", draft.original, colors.name, where_to)
                };
                Some(("Save Theme", format!("{message}\n{}", olo_kit::tr!("Background {} · Text {}", draft.colors[0], draft.colors[1])), "Save"))
            }
            Operation::Delete(draft) => Some(("Delete Theme", olo_kit::tr!("Delete “{}”? If it is in use, the terminal returns to the desktop colors.", draft.original).to_string(), "Delete")),
            _ => None,
        }
    }

    pub(crate) fn apply(self, model: &mut SettingsModel) -> Result<(Effect, Value), String> {
        let generate = matches!(&self.0, Operation::Generate(_));
        match self.0 {
            Operation::Load(source) => Ok((Effect::None, model.open_colors(&source)?)),
            Operation::Generate(mut draft) | Operation::Standard(mut draft) => {
                let theme = draft.theme()?;
                let next = if generate {
                    draft.extended = true;
                    generate_extended_palette(&theme.palette_256(), Some(&draft.kept), theme.background, theme.foreground, draft.harmonious)
                } else {
                    draft.kept.clear();
                    draft.extended = false;
                    default_palette()
                };
                for (index, color) in next.iter().enumerate().skip(16) {
                    draft.colors[ROLES + index] = color.to_hex();
                }
                Ok((Effect::None, json!({"draft":draft, "preview":true})))
            }
            Operation::Delete(draft) => {
                if draft.stamp != model.color_stamp() {
                    return Err("The saved colors changed. Reload them before deleting a theme.".into());
                }
                let removed = model.choices.custom_themes.get(&draft.original).ok_or("Choose a saved theme.")?;
                let source = if removed.colors.is_light() { "light" } else { "dark" };
                model.remove_custom(&draft.original)?;
                Ok((Effect::Palette, model.open_colors(source)?))
            }
            Operation::Save(draft) => {
                let colors = draft.theme()?;
                if draft.stamp != model.color_stamp() {
                    return Err("Another window changed the saved colors. Reload them before saving.".into());
                }
                let name = colors.name.clone();
                model.save_custom(SavedTheme { colors, kept: draft.kept, harmonious: draft.harmonious }, &draft.original)?;
                Ok((Effect::Palette, model.open_colors(&format!("saved:{name}"))?))
            }
        }
    }
}
