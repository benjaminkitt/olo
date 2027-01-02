//! The hosted client's editable layer lives above existing rex.json
//! overrides. A damaged document stays on disk until its owner fixes it.

use std::{
    fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Mutex,
};

use olo_rex_client::KeymapLayer;
use serde::{Deserialize, Serialize};

const FILE: &str = "shortcuts.json";
const LAYER: &str = "olo-user";
const LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    layer: KeymapLayer,
}

#[derive(Clone, Default)]
pub(super) struct Stored {
    pub layer: KeymapLayer,
    pub error: Option<String>,
    original: Option<Vec<u8>>,
}

static CURRENT: Mutex<Option<Stored>> = Mutex::new(None);

fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("The shortcuts path is not a regular file.".into());
    }
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err("The shortcuts file exceeds 1 MiB.".into());
    }
    Ok(Some(bytes))
}

pub(super) fn watch(dir: &Path, changed: impl Fn() + Send + Sync + 'static) -> Option<olo_kit::watch::Watch> {
    olo_kit::watch::watch([dir.join(FILE)], move |_| changed())
}

pub(super) fn unchanged(dir: &Path, expected: &Stored) -> bool {
    read(&dir.join(FILE)).is_ok_and(|bytes| bytes == expected.original)
}

pub(super) fn load(dir: &Path) -> Result<Stored, String> {
    let original = read(&dir.join(FILE))?;
    let layer = match &original {
        Some(bytes) => {
            let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| format!("Cannot read {FILE}. {e}"))?;
            // The shared protocol allows new fields on old clients. A
            // local editor would discard those fields on the next Save.
            let check = |row: &serde_json::Value, names: &[&str]| {
                if !row.as_object().is_some_and(|o| o.keys().all(|key| names.contains(&key.as_str()))) {
                    return Err("Unknown field in the shortcuts file.");
                }
                Ok(())
            };
            check(&value["layer"], &["name", "bindings", "removals"])?;
            for binding in value["layer"]["bindings"].as_array().into_iter().flatten() {
                check(binding, &["keys", "action", "mode", "args"])?;
            }
            for removal in value["layer"]["removals"].as_array().into_iter().flatten() {
                check(removal, &["keys", "action", "mode"])?;
            }
            let doc: Document = serde_json::from_value(value).map_err(|e| format!("Cannot read {FILE}. {e}"))?;
            if doc.version != 1 || doc.layer.name != LAYER {
                return Err("Unknown shortcut format or layer.".into());
            }
            doc.layer
        }
        None => KeymapLayer { name: LAYER.into(), ..Default::default() },
    };
    for row in &layer.bindings {
        if row.action.trim().is_empty() || row.keys.is_empty() || super::parse_keys(&row.keys).is_none() || row.args.as_ref().is_some_and(|args| !args.is_object()) {
            return Err(format!("Invalid shortcut for {}.", row.action));
        }
    }
    Ok(Stored { layer, original, error: None })
}

pub fn load_shortcuts(dir: &Path) {
    let loaded = load(dir).unwrap_or_else(|reason| {
        tracing::warn!("Could not load Rex shortcuts: {reason}");
        Stored { error: Some(reason), ..Default::default() }
    });
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(loaded);
}

pub(super) fn current() -> Stored {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

pub fn overrides(host: &str, base: &[KeymapLayer]) -> Vec<KeymapLayer> {
    let current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    merge(host, base, current.as_ref())
}

pub(super) fn merge(host: &str, base: &[KeymapLayer], stored: Option<&Stored>) -> Vec<KeymapLayer> {
    let mut result = base.to_vec();
    // A shortcut can contain a desktop path, a macro or a setting. Only
    // the local server supplies this client's effective keymap.
    if host != "local" {
        return result;
    }
    let Some(stored) = stored else { return result };
    if stored.error.is_some() || stored.layer.bindings.is_empty() && stored.layer.removals.is_empty() {
        return result;
    }
    // A profile imported from Rex can already have an olo-user layer.
    let mut layer = stored.layer.clone();
    let mut suffix = 1;
    while base.iter().any(|other| other.name == layer.name) {
        suffix += 1;
        layer.name = format!("{LAYER}-{suffix}");
    }
    result.push(layer);
    result
}

pub(super) fn update(dir: &Path, expected: &Stored, layer: Option<KeymapLayer>) -> Result<Stored, String> {
    let stored = match layer {
        Some(layer) => save(dir, expected, layer)?,
        None => load(dir)?,
    };
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(stored.clone());
    Ok(stored)
}

pub(super) fn save(dir: &Path, expected: &Stored, layer: KeymapLayer) -> Result<Stored, String> {
    if let Some(reason) = &expected.error {
        return Err(reason.clone());
    }
    let folder = fs::File::open(dir).map_err(|e| e.to_string())?;
    if !olo_kit::store::lock_folder(&folder, std::time::Duration::from_secs(2)).map_err(|e| e.to_string())? {
        return Err("Another window is saving shortcuts.".into());
    }
    let path = dir.join(FILE);
    if read(&path)? != expected.original {
        return Err("Shortcuts changed elsewhere. Reload before saving.".into());
    }
    let bytes = serde_json::to_vec_pretty(&Document { version: 1, layer: layer.clone() }).map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err("The shortcuts file exceeds 1 MiB.".into());
    }
    olo_kit::store::write_private(&path, &bytes).map_err(|e| e.to_string())?;
    Ok(Stored { layer, original: Some(bytes), error: None })
}

/// A late reply cannot replace a newer config after a reconnect.
pub(super) async fn refresh(wrote_file: bool) -> Result<(), String> {
    use crate::{hub::client::Source, ui};
    let hub = ui::app_hub().ok_or("The workspace closed.")?;
    let (source, layers) = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(source) = Source::capture(&state, "local") else {
            let notice = if wrote_file { olo_kit::words::tr("Saved locally. Shortcuts will apply when Rex reconnects.") } else { olo_kit::words::tr("Shortcuts will apply when Rex reconnects.") };
            return Err(notice.into());
        };
        (source, overrides("local", &state.settings.keymap_overrides))
    };
    let control = &source.control;
    let actions = crate::hub::desktop::declared(control.api_revision());
    let keymap = super::negotiate(control, "local", &actions, &layers);
    let (reply, desktop) = tokio::time::timeout(std::time::Duration::from_secs(6), keymap).await.map_err(|_| "Rex did not confirm the new shortcuts.")?.map_err(|e| e.to_string())?;
    {
        let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        if !source.current(&state) {
            return Err("Rex reconnected. Reload to check your shortcuts.".into());
        }
        let host = state.hosts.get_mut(&source.host).unwrap();
        if host.keymap_config.as_ref().is_some_and(|c| c.generation > reply.config.generation) {
            return Err("The Rex configuration changed. Reload the shortcuts.".into());
        }
        host.desktop_keys = desktop;
        host.keymap_config = Some(reply.config);
        host.keymap_bindings = reply.bindings;
        host.keymap_modes = reply.modes.unwrap_or_default();
        host.keymap_actions = reply.actions.unwrap_or_default();
        host.keymap_diagnostics = reply.diagnostics;
    }
    ui::automation::shortcuts_changed();
    Ok(())
}
