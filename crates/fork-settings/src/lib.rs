//! The fork's own settings (FORK.md): what the fork adds that a person
//! chooses, kept in `~/.config/olo/fork.json` beside upstream's
//! `app_server.json` so upstream's `Settings` never change shape (a merge
//! of upstream never meets a field of ours). Preferences writes the file;
//! app_server reads it again whenever it has changed ([`Watched`]).
//!
//! Ben, 2026-12-12: "For all settings that we add to Olo specifically,
//! they should be accessible in the UI, not nix config."

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

/// What the fork lets a person choose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForkSettings {
    /// The fingers that, swiped sideways on the touchpad, change the
    /// workspace: 0 none, 3 or 4. (Swipes of other counts go to the
    /// window: the kit reads them as Back and Forward.)
    pub workspace_swipe: u8,
    /// Keys that open an app, or bring its window forward if it has one
    /// open (Ben, 2026-12-12: Ctrl+` for Kitty).
    pub app_shortcuts: Vec<AppShortcut>,
}

impl Default for ForkSettings {
    fn default() -> Self {
        Self { workspace_swipe: 3, app_shortcuts: Vec::new() }
    }
}

/// Keys and the app they bring up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppShortcut {
    /// As shortcuts are written ("Ctrl+Grave": `olo_protocol::Chord`).
    pub keys: String,
    /// The app's desktop id ("kitty", "org.mozilla.firefox").
    pub app: String,
}

/// The fingers a workspace swipe can be made with, and their words.
pub const SWIPES: [(u8, &str); 3] = [(0, "Off"), (3, "Three fingers"), (4, "Four fingers")];

impl ForkSettings {
    /// The settings in `path`, or the defaults (no file, or one that
    /// can't be read: the defaults rather than nothing working).
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).map(Self::normalized).unwrap_or_default()
    }

    /// Written whole, through a file beside it (never half a file read).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)
    }

    /// A finger count that isn't one of [`SWIPES`] is three (the default).
    fn normalized(mut self) -> Self {
        if !SWIPES.iter().any(|(n, _)| *n == self.workspace_swipe) {
            self.workspace_swipe = 3;
        }
        self
    }

    /// The app `keys` (as written) bring up, if any.
    pub fn app_for(&self, keys: &str) -> Option<&str> {
        self.app_shortcuts.iter().find(|s| s.keys.eq_ignore_ascii_case(keys)).map(|s| s.app.as_str())
    }
}

/// Where the settings are: `$OLO_FORK_SETTINGS` (tests, an agent's
/// screen), else `fork.json` beside `app_server.json`.
pub fn path() -> PathBuf {
    if let Some(path) = std::env::var_os("OLO_FORK_SETTINGS") {
        return PathBuf::from(path);
    }
    if let Some(settings) = std::env::var_os("OLO_APP_SERVER_SETTINGS") {
        return PathBuf::from(settings).with_file_name("fork.json");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))).unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("olo").join("fork.json")
}

/// The settings as last read, read again when the file has changed
/// (a `stat` per call: called per gesture and per chord, not per frame).
#[derive(Debug)]
pub struct Watched {
    path: PathBuf,
    seen: Option<SystemTime>,
    settings: ForkSettings,
}

impl Watched {
    pub fn new(path: PathBuf) -> Self {
        let seen = modified(&path);
        let settings = ForkSettings::load(&path);
        Self { path, seen, settings }
    }

    pub fn get(&mut self) -> &ForkSettings {
        let now = modified(&self.path);
        if now != self.seen {
            self.seen = now;
            self.settings = ForkSettings::load(&self.path);
        }
        &self.settings
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_file_is_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(ForkSettings::load(&dir.path().join("fork.json")), ForkSettings::default());
        assert_eq!(ForkSettings::default().workspace_swipe, 3);
    }

    #[test]
    fn saved_is_loaded_and_a_strange_count_is_three() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("olo/fork.json");
        let mut s = ForkSettings { workspace_swipe: 4, ..Default::default() };
        s.app_shortcuts.push(AppShortcut { keys: "Ctrl+Grave".into(), app: "kitty".into() });
        s.save(&path).unwrap();
        assert_eq!(ForkSettings::load(&path), s);
        assert_eq!(ForkSettings::load(&path).app_for("ctrl+grave"), Some("kitty"));
        std::fs::write(&path, r#"{"workspace_swipe": 7}"#).unwrap();
        assert_eq!(ForkSettings::load(&path).workspace_swipe, 3);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(ForkSettings::load(&path), ForkSettings::default());
    }

    #[test]
    fn a_change_on_disk_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fork.json");
        let mut watched = Watched::new(path.clone());
        assert_eq!(watched.get().workspace_swipe, 3);
        ForkSettings { workspace_swipe: 0, ..Default::default() }.save(&path).unwrap();
        assert_eq!(watched.get().workspace_swipe, 0);
    }
}
