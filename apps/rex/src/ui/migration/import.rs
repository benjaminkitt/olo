//! Read literal appearance settings. Commands, imports, shell options and shortcuts stay in the source file.
use crate::settings::otalk::{self, Effect, SettingsModel};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs::File, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

const LIMIT: u64 = 2 * 1024 * 1024;
pub(crate) const SOURCES: [&str; 8] = ["Ghostty", "Alacritty", "Kitty", "iTerm2", "WezTerm", "tmux", "Zellij", "Herdr"];

#[derive(Debug, Clone)]
pub(super) struct Change {
    pub setting: &'static otalk::Setting,
    pub before: Value,
    pub after: Value,
    pub take: bool,
}

impl Change {
    pub fn conflict(&self) -> bool {
        self.before != self.setting.default_value()
    }
}

pub(super) fn apply(model: &mut SettingsModel, changes: &[Change], undo: bool) -> Result<(Effect, Value), String> {
    for change in changes {
        let expected = if undo { &change.after } else { &change.before };
        if model.read(change.setting.id).as_ref() != Some(expected) {
            return Err(olo_kit::tr!("{} changed since the review. Choose the file again.", olo_kit::words::tr(change.setting.title)));
        }
    }
    for change in changes {
        let value = if undo { &change.before } else { &change.after };
        model.apply(change.setting.id, &json!({"value":value}))?;
    }
    Ok((if changes.is_empty() { Effect::None } else { Effect::All }, Value::Null))
}

pub(super) fn review(path: &Path, source: &str) -> Result<Vec<Change>, String> {
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err("Choose a regular configuration file up to 2 MiB.".into());
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("The configuration exceeds 2 MiB.".into());
    }
    read(source, &bytes, &otalk::current())
}

#[derive(Default)]
struct Values(BTreeMap<&'static str, Value>);

impl Values {
    fn insert(&mut self, id: &'static str, value: impl Into<Value>) {
        self.0.insert(id, value.into());
    }

    fn number(&mut self, key: &'static str, value: &str) {
        if let Ok(n) = value.parse::<f64>()
            && n.is_finite()
            && n >= 0.
        {
            self.insert(key, n);
        }
    }

    fn font(&mut self, s: &str) {
        let s = s.trim();
        if !s.is_empty() && s.len() <= 128 && !s.chars().any(|ch| ch.is_control() || matches!(ch, '$' | '(' | ')' | '{' | '}' | ';' | '`' | '\\')) {
            self.insert("terminal.typography.font", s);
        }
    }

    fn cursor(&mut self, value: &str) {
        let value = value.to_ascii_lowercase();
        let shape = value.trim_start_matches("blinking").trim_start_matches("steady").trim_start_matches('-');
        let shape = match shape {
            "bar" | "beam" | "ibeam" => "bar",
            "underline" => "underline",
            "block" => "block",
            _ => return,
        };
        self.insert("terminal.cursor.style", shape);
        if value.starts_with("blinking") || value.starts_with("steady") {
            self.insert("terminal.cursor.blink", if value.starts_with("blinking") { "normal" } else { "off" });
        }
    }

    fn copy(&mut self, value: &str) {
        match value {
            "true" | "yes" | "clipboard" => self.insert("terminal.selection.copy_on_select", true),
            "false" | "no" => self.insert("terminal.selection.copy_on_select", false),
            _ => {}
        }
    }

    fn simple(&mut self, key: &str, raw: &str) {
        let Some(value) = literal(raw) else { return };
        match key {
            "font-family" | "font_family" => self.font(value),
            "font-size" | "font_size" => self.number("terminal.typography.size", value),
            "line_height" => self.number("terminal.typography.line_height", value),
            "cursor-style" | "cursor_style" | "cursor_shape" | "default_cursor_style" => self.cursor(value),
            "cursor-style-blink" => match value {
                "true" => self.insert("terminal.cursor.blink", "normal"),
                "false" => self.insert("terminal.cursor.blink", "off"),
                _ => {}
            },
            "copy-on-select" | "copy_on_select" => self.copy(value),
            "window-padding-x" => self.number("interface.pane_padding.horizontal", value),
            "window-padding-y" => self.number("interface.pane_padding.vertical", value),
            "window_padding_width" => {
                let mut fields = value.split_whitespace();
                let Some(vertical) = fields.next() else { return };
                let horizontal = fields.next().unwrap_or(vertical);
                if fields.next().is_none() {
                    self.number("interface.pane_padding.horizontal", horizontal);
                    self.number("interface.pane_padding.vertical", vertical);
                }
            }
            _ => {}
        }
    }

    fn structured(&mut self, config: &Value) {
        if let Some(font) = config.pointer("/font/normal/family").and_then(Value::as_str) {
            self.font(font);
        }
        if let Some(s) = config.pointer("/font/normal/style").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 80) {
            self.insert("terminal.typography.style", s);
        }
        for (path, key) in [("/font/size", "terminal.typography.size"), ("/window/padding/x", "interface.pane_padding.horizontal"), ("/window/padding/y", "interface.pane_padding.vertical")] {
            if let Some(n) = config.pointer(path).and_then(Value::as_f64).filter(|&n| n >= 0.) {
                self.insert(key, n);
            }
        }
        if let Some(shape) = config.pointer("/cursor/style/shape").or_else(|| config.pointer("/cursor/style")).and_then(Value::as_str) {
            self.cursor(shape);
        }
        if let Some(blink) = config.pointer("/cursor/style/blinking").and_then(Value::as_str) {
            match blink {
                "On" | "Always" => self.insert("terminal.cursor.blink", "normal"),
                "Off" | "Never" => self.insert("terminal.cursor.blink", "off"),
                _ => {}
            }
        }
        if let Some(enabled) = config.pointer("/selection/save_to_clipboard").and_then(Value::as_bool) {
            self.insert("terminal.selection.copy_on_select", enabled);
        }
    }

    fn iterm(&mut self, bytes: &[u8]) -> Result<(), String> {
        let file = plist::Value::from_reader(std::io::Cursor::new(bytes)).map_err(|_| "Choose an iTerm2 preferences plist.")?;
        let prefs = file.as_dictionary().ok_or("The iTerm2 file has no preferences.")?;
        let profile = if let Some(profiles) = prefs.get("New Bookmarks").and_then(plist::Value::as_array) {
            let primary = prefs.get("Default Bookmark Guid").and_then(plist::Value::as_string);
            profiles
                .iter()
                .filter_map(plist::Value::as_dictionary)
                .find(|item| profiles.len() == 1 || primary.is_some() && item.get("Guid").and_then(plist::Value::as_string) == primary)
                .ok_or("Choose a single iTerm2 profile or set its default profile.")?
        } else {
            prefs
        };
        if let Some(font) = profile.get("Normal Font").and_then(plist::Value::as_string)
            && let Some((family, size)) = font.rsplit_once(' ')
        {
            self.font(family);
            self.number("terminal.typography.size", size);
        }
        if let Some(blink) = profile.get("Blinking Cursor").and_then(plist::Value::as_boolean) {
            self.insert("terminal.cursor.blink", if blink { "normal" } else { "off" });
        }
        Ok(())
    }

    fn lines(&mut self, source: &str, text: &str) {
        for line in text.lines().map(str::trim).filter(|s| !s.is_empty() && !s.starts_with(['#', '-'])) {
            match source {
                "Ghostty" => {
                    if let Some((name, value)) = line.split_once('=') {
                        self.simple(name.trim(), value.trim());
                    }
                }
                "Kitty" | "Zellij" => {
                    if let Some((name, value)) = line.split_once(char::is_whitespace) {
                        self.simple(name, value.trim().trim_end_matches(';'));
                    }
                }
                "tmux" => {
                    let mut fields = line.split_whitespace();
                    if matches!(fields.next(), Some("set" | "set-option")) {
                        let mut args = fields.skip_while(|s| matches!(*s, "-g" | "-w" | "-gw"));
                        if let (Some("cursor-style"), Some(value), None) = (args.next(), args.next(), args.next()) {
                            self.simple("cursor-style", value);
                        }
                    }
                }
                "WezTerm" => {
                    let Some((key, value)) = line.split_once('=') else { continue };
                    let key = key.trim().trim_start_matches("config.");
                    let value = value.trim().trim_end_matches(',').trim();
                    if key == "font" {
                        if let Some(name) = value.strip_prefix("wezterm.font").map(str::trim)
                            && let Some(name) = quoted(name.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(name).trim())
                        {
                            self.font(name);
                        }
                    } else {
                        self.simple(key, value);
                    }
                }
                _ => {}
            }
        }
    }
}

fn quoted(input: &str) -> Option<&str> {
    let quote = input.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let text = input.strip_prefix(quote)?.strip_suffix(quote)?;
    (!text.contains(quote)).then_some(text)
}

fn literal(input: &str) -> Option<&str> {
    if input.starts_with(['\'', '"']) { quoted(input) } else { Some(input) }
}

fn read(source: &str, bytes: &[u8], model: &SettingsModel) -> Result<Vec<Change>, String> {
    let mut values = Values::default();
    if source == "iTerm2" {
        values.iterm(bytes)?;
    } else {
        let text = std::str::from_utf8(bytes).map_err(|_| "Choose a UTF-8 configuration file.")?;
        match source {
            "Alacritty" | "Herdr" => {
                let table: Value = toml::from_str(text).map_err(|_| "Choose a TOML configuration file.")?;
                values.structured(&table);
                if source == "Herdr" {
                    let section = table.get("terminal").unwrap_or(&table);
                    if let Some(fields) = section.as_object() {
                        for (key, value) in fields {
                            match value {
                                Value::String(text) => values.simple(key, text),
                                Value::Number(_) | Value::Bool(_) => values.simple(key, &value.to_string()),
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => values.lines(source, text),
        }
    }
    let mut changes = Vec::new();
    for setting in otalk::SETTINGS {
        let Some(raw) = setting.id.strip_prefix("client.setting.").and_then(|key| values.0.get(key)) else { continue };
        if !otalk::supported(setting.id) {
            continue;
        }
        let Some(before) = model.read(setting.id) else { continue };
        let after = setting.proposed(&before, &json!({"value":raw}))?;
        if before != after {
            let take = before == setting.default_value();
            changes.push(Change { setting, before, after, take });
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    fn model() -> SettingsModel {
        SettingsModel::from_native(&Settings::default())
    }

    #[test]
    fn migration_reads_literal_appearance_choices_only() {
        let fixtures: [(&str, &str, &str, Value); 8] = [
            ("Alacritty", "[font.normal]\nfamily = 'Example Mono'\n", "terminal.typography.font", json!("Example Mono")),
            ("Ghostty", "font-size = 15\ncommand = cat\n", "terminal.typography.size", json!(15.)),
            ("Kitty", "cursor_shape underline\nshell cat", "terminal.cursor.style", json!("underline")),
            ("iTerm2", "<plist version=\"1.0\"><dict><key>Normal Font</key><string>Sample Mono 14</string></dict></plist>", "terminal.typography.font", json!("Sample Mono")),
            ("WezTerm", "config.font = wezterm.font('Example Mono')\nconfig.default_prog = {'sh'}", "terminal.typography.font", json!("Example Mono")),
            ("tmux", "set -g cursor-style bar\nrun-shell 'sample'", "terminal.cursor.style", json!("bar")),
            ("Zellij", "copy_on_select true\n", "terminal.selection.copy_on_select", json!(true)),
            ("Herdr", "[terminal]\nfont_family = 'Example Mono'\n", "terminal.typography.font", json!("Example Mono")),
        ];
        let model = model();
        for (source, text, suffix, expected) in fixtures {
            let changes = read(source, text.as_bytes(), &model).unwrap();
            assert_eq!(changes.iter().find(|c| c.setting.id.ends_with(suffix)).map(|c| &c.after), Some(&expected), "{source}");
            assert!(!changes.iter().any(|c| c.setting.id.contains("shell")));
        }
        assert!(read("WezTerm", b"config.font = wezterm.font(os.getenv('FAMILY'))", &model).unwrap().is_empty());
        assert!(read("Ghostty", b"config-file = /var/tmp/private\ncommand = anything\n", &model).unwrap().is_empty());
    }

    #[test]
    fn review_detects_conflicts_and_refuses_stale_changes_or_undo() {
        const FONT: &str = "client.setting.terminal.typography.font";
        let mut model = model();
        model.apply(FONT, &json!({"value":"Mine"})).unwrap();
        let changes = read("Ghostty", b"font-family = Sample Mono\ncursor-style = bar", &model).unwrap();
        assert!(changes.iter().any(|row| row.setting.id == FONT && !row.take && row.conflict()));
        assert!(changes.iter().any(|row| row.take && !row.conflict()));
        apply(&mut model, &changes, false).unwrap();
        assert_eq!(model.read(FONT).unwrap(), "Sample Mono");
        apply(&mut model, &changes, true).unwrap();
        assert_eq!(model.read(FONT).unwrap(), "Mine");
        model.apply(FONT, &json!({"value":"Another"})).unwrap();
        assert!(apply(&mut model, &changes, false).is_err());
        assert!(apply(&mut model, &changes, true).is_err());
        assert_eq!(model.read(FONT).unwrap(), "Another");
    }

    #[test]
    fn choosing_a_link_never_follows_it_into_another_config() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let file = root.path().join("config");
        std::fs::write(&file, "font-size = 16").unwrap();
        let link = root.path().join("config-link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(review(&link, "Ghostty").is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "font-size = 16");
    }
}
