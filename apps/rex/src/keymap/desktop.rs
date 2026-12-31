//! Rex resolves workspace defaults below scripts and user edits. The
//! kit still checks whether a menu item can run at the time of the press.

use std::sync::atomic::{AtomicU64, Ordering};

use olo_kit::{Menu, MenuItem};
use olo_protocol::{Chord, CommandKey, KeyboardProfile, app_keys, shortcuts};
use olo_rex_client::{ControlClient, KeymapAction, KeymapBinding, KeymapLayer, KeymapResponse, RexError};
use serde_json::json;

use super::{
    KeymapEngine, action_spec, parse_keys,
    workspace::{self, WorkspaceKeys},
};

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "platform_tests.rs"]
mod platform_tests;

const LAYER: &str = "olo-desktop";
static REQUESTED: AtomicU64 = AtomicU64::new(u64::MAX);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Desktop {
    generation: Option<u64>,
    workspace: Option<String>,
    removed: Vec<&'static str>,
    removed_tabs: [bool; 2],
}

pub(super) fn key_name(chord: Chord, profile: &KeyboardProfile) -> Option<String> {
    let (cmd, alt) = match profile.command_key {
        CommandKey::Command => (chord.cmd, chord.alt),
        CommandKey::Alt => (chord.alt, chord.cmd),
        CommandKey::Control if chord.cmd => return None,
        CommandKey::Control => (false, chord.alt),
    };
    let mut key = String::new();
    for (held, prefix) in [(chord.ctrl, "ctrl+"), (alt, "alt+"), (chord.shift, "shift+"), (cmd, "cmd+")] {
        if held {
            key.push_str(prefix);
        }
    }
    key.push_str(olo_kit::keys::key_name(chord.key)?);
    Some(key)
}

#[derive(Clone, Copy)]
enum Native {
    Menu(&'static str),
    Tab(usize),
}

struct Request {
    layers: Vec<KeymapLayer>,
    commands: Vec<Native>,
    desktop: Desktop,
}

impl Request {
    fn with_workspace(profile: &KeyboardProfile, generation: u64, workspace: Option<&WorkspaceKeys>) -> Self {
        let mut layer = KeymapLayer { name: LAYER.into(), ..Default::default() };
        let mut commands = Vec::new();
        let mut desktop = Desktop { generation: Some(generation), removed_tabs: [workspace.is_some(); 2], ..Default::default() };
        for entry in app_keys::APP_KEYS.iter().filter(|e| e.app == Some(crate::ui::APP_ID)) {
            let Some(spec) = action_spec(entry.command).filter(|spec| spec.supported) else { continue };
            // Native two-part groups belong to the kit. Keep a person's
            // explicit shortcut even for a command the app left unbound.
            let Some(chord) = shortcuts::hosted_keys(entry.id, profile).first().and_then(|k| k.single()) else { continue };
            if workspace.is_some_and(|keys| !keys.menus.contains(entry.id)) && !profile.shortcuts.contains_key(entry.id) {
                desktop.removed.push(entry.command);
                continue;
            }
            let Some(key) = key_name(chord, profile) else { continue };
            let args = entry.command.strip_prefix("window.select_").and_then(|s| s.parse::<u32>().ok()).map(|n| json!({"index":n}));
            commands.push(Native::Menu(entry.command));
            layer.bindings.push(KeymapBinding { keys: vec![key], action: spec.id.into(), args, ..Default::default() });
        }
        let mut layers = vec![layer];
        if let Some(workspace) = workspace {
            for (slot, tab) in workspace.tabs(profile) {
                commands.push(Native::Tab(slot));
                layers[0].bindings.push(tab.clone());
            }
            let bindings = workspace.authored(profile);
            if !bindings.is_empty() {
                layers.push(KeymapLayer { name: "olo-workspace".into(), bindings, ..Default::default() });
            }
        }
        Self { layers, commands, desktop }
    }

    fn resolved(&self, response: &[KeymapBinding]) -> Desktop {
        let mut desktop = self.desktop.clone();
        desktop.workspace = self.layers.get(1).map(|layer| layer.name.clone());
        for (&command, sent) in self.commands.iter().zip(&self.layers[0].bindings) {
            let remains = response.iter().any(|b| {
                b.source.as_deref() == Some(LAYER) && b.action == sent.action && b.args == sent.args && parse_keys(&b.keys).map(|(keys, _)| keys) == parse_keys(&sent.keys).map(|(keys, _)| keys)
            });
            match command {
                Native::Menu(command) if !remains => desktop.removed.push(command),
                Native::Tab(slot) => desktop.removed_tabs[slot] = !remains,
                _ => {}
            }
        }
        desktop
    }
}

fn wants_defaults(local: bool, hosted: bool, revision: u32, overrides: &[KeymapLayer]) -> bool {
    hosted && local && revision >= 31 && !overrides.iter().any(|layer| layer.name == LAYER)
}

pub(crate) async fn negotiate(control: &ControlClient, host: &str, actions: &[KeymapAction], overrides: &[KeymapLayer]) -> Result<(KeymapResponse, Desktop), RexError> {
    if wants_defaults(host == "local", crate::alternate::profile().is_some(), control.api_revision(), overrides) {
        loop {
            let generation = crate::alternate::keyboard_generation();
            REQUESTED.store(generation, Ordering::Release);
            let workspace = workspace::current();
            let mut request = Request::with_workspace(&olo_kit_base::keys::profile(), generation, workspace.as_deref());
            if let Some(authored) = request.layers.get_mut(1) {
                authored.bindings.retain(|b| action_spec(&b.action).is_some_and(|spec| spec.supports_revision(control.api_revision())));
                while overrides.iter().any(|layer| layer.name == authored.name) {
                    authored.name.push('_');
                }
            }
            let reply = control.client_keymap(actions, &request.layers, overrides).await;
            // An edit can land while the first connection is opening.
            // The old reply must not overwrite the new defaults.
            if !workspace::unchanged(&workspace) || generation != crate::alternate::keyboard_generation() {
                continue;
            }
            match reply {
                Ok(reply) => {
                    let desktop = request.resolved(&reply.payload.bindings);
                    return Ok((reply.payload, desktop));
                }
                Err(RexError::Api(e)) if matches!(e.code.as_str(), "bad_request" | "not_supported") => break,
                Err(error) => return Err(error),
            }
        }
    }
    Ok((control.client_keymap(actions, &[], overrides).await?.payload, Desktop::default()))
}

pub(super) fn refresh_if_connected() {
    if REQUESTED.load(Ordering::Acquire) != u64::MAX
        && let Some(hub) = crate::ui::app_hub()
    {
        hub.rt.spawn(async {
            if let Err(error) = super::overrides::refresh(false).await {
                tracing::warn!("Could not refresh Rex keyboard shortcuts: {error}");
            }
        });
    }
}

pub(crate) fn refresh_profile() {
    let old = REQUESTED.load(Ordering::Acquire);
    let now = crate::alternate::keyboard_generation();
    if old != u64::MAX && old != now && REQUESTED.compare_exchange(old, now, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        refresh_if_connected();
    }
}

impl KeymapEngine {
    pub(crate) fn use_desktop(&mut self, desktop: &Desktop) {
        self.desktop = desktop.clone();
        if desktop.generation.is_none() {
            return;
        }
        self.configured = false;
        for mode in self.modes.values_mut() {
            for binding in &mut mode.bindings {
                binding.desktop = binding.source.as_deref() == Some(LAYER);
                binding.workspace_generation = desktop.generation.filter(|_| binding.source.is_some() && binding.source == desktop.workspace);
                self.configured |= !binding.desktop;
            }
        }
    }

    // A short tip can show one unambiguous chord. The shortcut editor
    // handles modes, sequences, arguments and block-specific overrides.
    pub(crate) fn shortcut_label(&self, action: &str, profile: &KeyboardProfile) -> Option<String> {
        if self.desktop.generation.is_some_and(|g| g != crate::alternate::keyboard_generation()) {
            return None;
        }
        let root = self.modes.get("")?;
        let letters = olo_protocol::letters::current();
        let first = |keys: &[super::KeyChord]| keys.first()?.position(profile.command_key, &letters);
        root.bindings.iter().find_map(|binding| {
            if binding.target != super::KeyTarget::Client || binding.action != action || binding.args.is_some() || binding.keys.len() != 1 || binding.desktop || !binding.current() {
                return None;
            }
            let chord = first(&binding.keys)?;
            if root.blocked.iter().any(|keys| first(keys) == Some(chord)) || root.bindings.iter().any(|other| !std::ptr::eq(other, binding) && first(&other.keys) == Some(chord)) {
                return None;
            }
            if shortcuts::entries().filter(|entry| entry.scope.is_none()).any(|entry| entry.keys(profile).iter().any(|keys| letters.press(keys.first) == Some(chord))) {
                return None;
            }
            Some(letters.read(chord).first.label_in(profile))
        })
    }

    pub(crate) fn tab_removed(&self, step: i32) -> bool {
        matches!(step, -1 | 1) && self.desktop.generation == Some(crate::alternate::keyboard_generation()) && self.desktop.removed_tabs[usize::from(step < 0)]
    }

    pub(crate) fn apply_desktop(&self, menus: &mut [Menu]) {
        if self.desktop.generation != Some(crate::alternate::keyboard_generation()) || (self.desktop.removed.is_empty() && self.desktop.workspace.is_none()) {
            return;
        }
        fn update(menu: &mut Menu, map: &KeymapEngine) {
            for item in &mut menu.items {
                match item {
                    MenuItem::Action(a) if map.desktop.removed.contains(&a.keyed_as.unwrap_or(&a.command)) => {
                        // Keep the command clickable. An empty profile key
                        // prevents MenuBar::resolve from adding it back.
                        a.keyed_as = Some("");
                        a.shortcut = None;
                        a.keys = None;
                    }
                    MenuItem::Action(a) if a.command.as_ref() == "close" && a.keyed_as.is_none() && a.shortcut.is_none() && a.keys.is_none() => {
                        // Rex handles the workspace chord. Show its label
                        // without also installing a menu accelerator.
                        a.keys = map.shortcut_label("client.window.close", &olo_kit_base::keys::profile()).map(Into::into);
                    }
                    MenuItem::Submenu(m) => update(m, map),
                    _ => {}
                }
            }
        }
        for menu in menus {
            update(menu, self);
        }
    }
}
