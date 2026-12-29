//! Load once on startup and serialize subsequent edits on a worker.
//! All windows see a new snapshot only after the file has been replaced.

use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Arc, Mutex, RwLock},
};

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Choices, Kind, Settings, SettingsModel, setting, supported};

const FILE: &str = "preferences.json";
const PALETTE_VERSION: u32 = 2;
const SOCKET_VERSION: u32 = 3;
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    version: u32,
    choices: Choices,
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

pub(super) fn read_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() > limit {
        return Err(invalid("Choose a regular file within the size limit."));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("The file exceeds the size limit."));
    }
    Ok(bytes)
}

impl SettingsModel {
    pub fn load(profile: &Path, native: &Settings) -> io::Result<Self> {
        let mut model = Self::from_native(native);
        let bytes = match read_file(&profile.join(FILE), MAX_BYTES) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(model),
            Err(e) => return Err(e),
        };
        let saved: Profile = serde_json::from_slice(&bytes)?;
        if !matches!(saved.version, 1 | PALETTE_VERSION | SOCKET_VERSION) || (saved.version < SOCKET_VERSION && !saved.choices.agent_sockets.is_empty()) {
            return Err(invalid("This version of Olo Rex Client cannot read the preferences file."));
        }
        for (id, value) in saved.choices.values {
            let spec = setting(&id).map_err(invalid)?;
            let args = if matches!(spec.kind, Kind::Status(_)) {
                serde_json::from_value::<super::Channels>(value.clone())?;
                value
            } else {
                json!({"value":value})
            };
            let value = spec.proposed(&spec.default_value(), &args).map_err(invalid)?;
            // Version 1 wrote the old indexed palette switch even at its
            // default. Neither value requested remapping program text.
            if saved.version == 1 && id == "client.setting.terminal.colors.palette" {
                continue;
            }
            model.choices.values.insert(id, value);
        }
        model.load_sockets(saved.choices.agent_sockets).map_err(invalid)?;
        for (id, theme) in saved.choices.palettes {
            if !matches!(id.as_str(), "client.setting.themes.light.palette" | "client.setting.themes.dark.palette") || theme.palette.len() != 256 || theme.name != model.text(&id) {
                return Err(invalid("The saved terminal palette is invalid."));
            }
            model.choices.palettes.insert(id, theme);
        }
        model.choices.custom_themes = saved.choices.custom_themes;
        model.check_library().map_err(invalid)?;
        model.choices.last_right = saved.choices.last_right;
        model.begin_edit();
        model.hosted = model.opened.clone();
        Ok(model)
    }

    pub fn save(&self, profile: &Path) -> io::Result<()> {
        let mut choices = self.choices.clone();
        choices.values.retain(|id, _| supported(id));
        let version = if choices.agent_sockets.is_empty() { PALETTE_VERSION } else { SOCKET_VERSION };
        let bytes = serde_json::to_vec_pretty(&Profile { version, choices })?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("The preferences file exceeds the size limit."));
        }
        olo_kit::store::write_private(&profile.join(FILE), &bytes)
    }
}

static CURRENT: RwLock<Option<Arc<SettingsModel>>> = RwLock::new(None);
static WRITER: Mutex<()> = Mutex::new(());

pub fn initialize(profile: &Path, native: &Settings) -> io::Result<()> {
    let _write = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let model = SettingsModel::load(profile, native)?;
    if !profile.join(FILE).try_exists()? {
        model.save(profile)?;
    }
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(model));
    Ok(())
}

pub(crate) fn initialized() -> Option<Arc<SettingsModel>> {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn current() -> Arc<SettingsModel> {
    static DEFAULT: std::sync::LazyLock<Arc<SettingsModel>> = std::sync::LazyLock::new(|| Arc::new(SettingsModel::from_native(&Settings::default())));
    initialized().unwrap_or_else(|| DEFAULT.clone())
}

/// Reuse the desktop settings feed. Keep the latest size even while a
/// custom size is active so an individual reset takes effect immediately.
pub(crate) fn follow_title_size(points: f32) -> bool {
    let size = json!(if points.is_finite() { points.clamp(10., 16.) } else { olo_kit::style::PLAIN_SIZE });
    let _write = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(current) = initialized() else { return false };
    if current.desktop_sidebar == size {
        return false;
    }
    let redraw = !current.choices.values.contains_key(super::SIDEBAR);
    let mut next = (*current).clone();
    next.desktop_sidebar = size;
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(next));
    redraw
}

/// Run on the action worker. Re-read the latest snapshot under the write
/// lock so toggles in two windows cannot lose one another's changes.
pub fn update<T>(edit: impl FnOnce(&mut SettingsModel) -> Result<T, String>) -> Result<T, String> {
    let profile = crate::alternate::profile().ok_or("The alternate client is not running.")?;
    let _write = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let previous = initialized().ok_or("The preferences file has not been loaded.")?;
    let mut next = (*previous).clone();
    let result = edit(&mut next)?;
    if next.choices != previous.choices {
        next.save(profile).map_err(|e| e.to_string())?;
    }
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(next));
    Ok(result)
}
