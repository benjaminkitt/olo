//! Preferences for Browser. No setting grants access to a device.
//! The desktop's handler for links belongs to Default Apps.

use super::OmittedFlag;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    #[default]
    Ask,
    Ladybird,
    Chromium,
}

impl Engine {
    pub const ALL: [Self; 3] = [Self::Ask, Self::Ladybird, Self::Chromium];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Ask => "Ask when Browser opens",
            Self::Ladybird => "Ladybird",
            Self::Chromium => "Chromium",
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Search {
    #[default]
    DuckDuckGo,
    Google,
    Bing,
    Brave,
}

impl Search {
    pub const ALL: [Self; 4] = [Self::DuckDuckGo, Self::Google, Self::Bing, Self::Brave];

    pub fn name(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Google => "Google",
            Self::Bing => "Bing",
            Self::Brave => "Brave Search",
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sleep {
    OneMinute,
    #[default]
    FiveMinutes,
    FifteenMinutes,
}

impl Sleep {
    pub const ALL: [Self; 3] = [Self::OneMinute, Self::FiveMinutes, Self::FifteenMinutes];

    pub fn minutes(self) -> u64 {
        match self {
            Self::OneMinute => 1,
            Self::FiveMinutes => 5,
            Self::FifteenMinutes => 15,
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Blocks {
    pub camera: bool,
    pub microphone: bool,
    pub location: bool,
    pub notifications: bool,
    pub clipboard: bool,
    pub display: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserSettings {
    /// Older clients omit the engine. The Defaults button tells Browser to ask again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    pub search: Search,
    pub local_suggestions: bool,
    pub sleep: Sleep,
    pub release_sleepers: bool,
    /// Zero means Automatic. Older clients send no page limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_limit_mib: Option<u32>,
    /// Darken pages that have no dark style when Olo uses its dark theme.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_dark: Option<bool>,
    pub visits: bool,
    pub accounts: bool,
    pub save_logins: bool,
    pub blocks: Blocks,
    pub show_downloads: bool,
    pub download_notifications: bool,
    #[serde(skip)]
    #[doc(hidden)]
    pub omitted: OmittedFlag,
}

impl Default for BrowserSettings {
    fn default() -> Self {
        Self {
            engine: Some(Engine::default()),
            search: Search::default(),
            local_suggestions: true,
            sleep: Sleep::default(),
            release_sleepers: true,
            page_limit_mib: Some(0),
            auto_dark: Some(true),
            visits: true,
            accounts: true,
            save_logins: true,
            blocks: Blocks::default(),
            show_downloads: false,
            download_notifications: true,
            omitted: OmittedFlag(false),
        }
    }
}

impl BrowserSettings {
    pub(crate) fn omitted() -> Self {
        // A desktop predating Browser settings cannot save an engine
        // choice. The server supplies Ask when it loads an old file.
        Self { engine: None, omitted: OmittedFlag(true), ..Self::default() }
    }
}

/// Browser and Preferences use the same ceiling. Only the engine group
/// can be stopped by the kernel, so leave room to display and reload a page.
#[derive(Clone, Copy, Debug)]
pub struct MemoryLimits {
    pub browser_bytes: u64,
    pub page_mib: u32,
    pub maximum_mib: u32,
}

impl MemoryLimits {
    pub const UI_BYTES: u64 = 96 << 20;
    pub const RECOVERY_BYTES: u64 = 64 << 20;

    /// The ceiling includes any tighter limit on the login session.
    pub fn new(ceiling_bytes: u64, choice_mib: Option<u32>) -> Self {
        let browser_bytes = (ceiling_bytes / 2).min(32 << 30);
        let content_mib = browser_bytes.saturating_sub(Self::UI_BYTES + Self::RECOVERY_BYTES) >> 20;
        let maximum_mib = (content_mib * 3 / 4).clamp(96, 16 * 1024) as u32;
        let automatic = ((browser_bytes / 2) >> 20).min(8 * 1024) as u32;
        let page_mib = choice_mib.filter(|&mib| mib != 0).unwrap_or(automatic).clamp(96, maximum_mib);
        Self { browser_bytes, page_mib, maximum_mib }
    }

    /// Browser holds a lock on this display's reading until it exits.
    pub fn path() -> std::path::PathBuf {
        crate::runtime::state_dir().join(format!("browser-{}.limit", olo_xdg::display_name()))
    }

    pub fn display(mib: u32, decimal: fn(f64) -> String) -> String {
        if mib < 1024 {
            format!("{mib} MiB")
        } else if mib.is_multiple_of(1024) {
            format!("{} GiB", mib / 1024)
        } else {
            format!("{} GiB", decimal(f64::from(mib) / 1024.))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_and_saved_page_limits_leave_room_for_other_apps() {
        for (ram, browser, page) in [(4, 2, 1), (8, 4, 2), (16, 8, 4), (32, 16, 8), (64, 32, 8), (256, 32, 8)] {
            for choice in [None, BrowserSettings::default().page_limit_mib] {
                let limits = MemoryLimits::new(ram << 30, choice);
                assert_eq!(limits.browser_bytes, browser << 30);
                assert_eq!(limits.page_mib, page * 1024);
            }
        }
        // A saved choice from a larger computer follows the new ceiling.
        let choice = Some(16 * 1024);
        assert_eq!(MemoryLimits::new(64 << 30, choice).page_mib, 16 * 1024);
        assert_eq!(MemoryLimits::new(16 << 30, choice).page_mib, 6024);
        assert_eq!(MemoryLimits::new(16 << 30, Some(512)).page_mib, 512);
    }
}
