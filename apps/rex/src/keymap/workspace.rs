//! The hosted workspace supplies the defaults for its local Rex client.
//! Validate the whole view before publishing it to a connection.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use olo_protocol::{KeyboardProfile, Platform, Shortcut, app_keys, shortcuts};
use olo_rex_client::KeymapBinding;

use super::{decode_action, desktop::key_name, parse_keys};

mod extra;

/// One evaluated KeyBinding from the workspace. A sequence joins its
/// chords with >. Nonempty args must hold a JSON object.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct WorkspaceKey {
    pub action: String,
    pub keys: String,
    pub mode: String,
    pub args: String,
    pub profile: String,
    /// A spare command key on this platform. The optional profile ID
    /// links it to a customizable menu entry.
    pub platform: String,
}

pub(super) struct WorkspaceKeys {
    rows: Vec<WorkspaceKey>,
    pub menus: HashSet<&'static str>,
    tabs: [Option<Tab>; 2],
    bindings: Vec<(usize, KeymapBinding)>,
    extras: Vec<extra::Extra>,
}

struct Tab {
    profile: &'static str,
    inherited: bool,
    event: KeymapBinding,
}

static CURRENT: Mutex<Option<Arc<WorkspaceKeys>>> = Mutex::new(None);

pub(super) fn current() -> Option<Arc<WorkspaceKeys>> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(super) fn unchanged(before: &Option<Arc<WorkspaceKeys>>) -> bool {
    match (before, current()) {
        (Some(before), Some(now)) => Arc::ptr_eq(before, &now),
        (None, None) => true,
        _ => false,
    }
}

/// Install the accepted workspace's defaults. Repeated views with the
/// same choices leave the active mode and any pending sequence alone.
pub fn set_workspace_keys(rows: Vec<WorkspaceKey>) -> Result<bool, String> {
    if crate::alternate::profile().is_none() {
        return Err("Workspace shortcuts require the hosted Rex client.".into());
    }
    let changed = WorkspaceKeys::replace(&mut CURRENT.lock().unwrap_or_else(|e| e.into_inner()), rows)?;
    if changed {
        super::desktop::refresh_if_connected();
    }
    Ok(changed)
}

impl WorkspaceKeys {
    pub(super) fn replace(accepted: &mut Option<Arc<Self>>, rows: Vec<WorkspaceKey>) -> Result<bool, String> {
        if accepted.as_ref().is_some_and(|old| old.rows == rows) {
            return Ok(false);
        }
        *accepted = Some(Arc::new(Self::parse(rows)?));
        Ok(true)
    }

    pub(super) fn tabs(&self, profile: &KeyboardProfile) -> impl Iterator<Item = (usize, &KeymapBinding)> {
        self.tabs.iter().enumerate().filter_map(move |(slot, tab)| {
            let tab = tab.as_ref()?;
            let enabled = profile.shortcuts.get(tab.profile).map_or(tab.inherited, |keys| !keys.is_empty());
            enabled.then_some((slot, &tab.event))
        })
    }

    pub(super) fn authored(&self, profile: &KeyboardProfile) -> Vec<KeymapBinding> {
        let mut bindings = self
            .bindings
            .iter()
            .filter_map(|(index, binding)| {
                let id = &self.rows[*index].profile;
                (id.is_empty() || !profile.shortcuts.contains_key(id)).then_some(binding.clone())
            })
            .collect();
        extra::append(&self.extras, profile, &mut bindings);
        bindings
    }

    pub(super) fn parse(rows: Vec<WorkspaceKey>) -> Result<Self, String> {
        let mut result = Self { rows, menus: HashSet::new(), tabs: [None, None], bindings: Vec::new(), extras: Vec::new() };
        let mut profiles = HashSet::new();
        let mac = KeyboardProfile::builtin(Platform::Mac);
        for (i, row) in result.rows.iter().enumerate() {
            let (keys, wire) = parse_keys(std::slice::from_ref(&row.keys)).ok_or_else(|| format!("Invalid shortcut for {}.", row.action))?;
            let args = if row.args.is_empty() { None } else { Some(serde_json::from_str(&row.args).map_err(|error| format!("Invalid arguments for {}. {error}", row.action))?) };
            if !row.mode.is_empty() && row.mode.trim().is_empty() {
                return Err(format!("Enter a key mode name for {}.", row.action));
            }
            let command = decode_action(&row.action, args.clone())?;
            let binding = KeymapBinding { keys: wire, action: row.action.clone(), args, mode: (!row.mode.is_empty()).then(|| row.mode.clone()), ..Default::default() };
            if !row.platform.is_empty() {
                result.extras.push(extra::Extra::parse(row, &keys[0], binding)?);
                continue;
            }
            if row.profile.is_empty() {
                result.bindings.push((i, binding));
                continue;
            }
            if !row.mode.is_empty() || !profiles.insert(row.profile.as_str()) {
                return Err(format!("Use {} once, outside a named mode.", row.profile));
            }
            // The Mac spelling names the portable Olo command. If it
            // matches, use the actual profile, including custom groups.
            // Changing that spelling supplies an app-specific shortcut.
            let entry = shortcuts::entry(&row.profile).ok_or_else(|| format!("Unknown keyboard shortcut {}.", row.profile))?;
            let original = entry.default_keys(Platform::Mac).first().and_then(|key| key.single()).and_then(|key| key_name(key, &mac));
            let original = original.and_then(|key| parse_keys(&[key]));
            let follows_profile = original.as_ref().is_some_and(|(default, _)| *default == keys);
            if let Some(menu) = app_keys::by_id(entry.id).filter(|menu| menu.app == Some(crate::ui::APP_ID)) {
                if decode_action(menu.command, None)? != command {
                    return Err(format!("{} does not run {}.", row.profile, row.action));
                }
                if follows_profile {
                    result.menus.insert(menu.id);
                    continue;
                }
            } else {
                // app_server translates these two window commands before
                // the terminal sees them, even on a customized keyboard.
                let shortcut = shortcuts::SHORTCUTS.iter().find(|s| s.id == entry.id).map(|s| s.action);
                let slot = match (shortcut, command.id) {
                    (Some(Shortcut::NextTab), "client.tab.next") => 0,
                    (Some(Shortcut::PreviousTab), "client.tab.previous") => 1,
                    _ => return Err(format!("{} is not a Rex shortcut for {}.", row.profile, row.action)),
                };
                let (_, keys) = original.ok_or("The desktop has no key for this tab command.")?;
                result.tabs[slot] = Some(Tab { profile: entry.id, inherited: follows_profile, event: KeymapBinding { keys, ..binding.clone() } });
                if follows_profile {
                    continue;
                }
            }
            result.bindings.push((i, binding));
        }
        Ok(result)
    }
}
