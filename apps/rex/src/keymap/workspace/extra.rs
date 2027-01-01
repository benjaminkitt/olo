//! Optional platform shortcuts take only spare keys. They join the
//! usual default layer, so Rex still applies scripts and recorded edits.

use std::collections::HashMap;

use olo_protocol::{Chord, Keys, letters};

use super::*;
use crate::keymap::{KeyChord, action_spec};

pub(super) struct Extra {
    platform: Platform,
    owner: Option<&'static str>,
    first: Chord,
    pub binding: KeymapBinding,
}

impl Extra {
    pub fn parse(row: &WorkspaceKey, key: &KeyChord, binding: KeymapBinding) -> Result<Self, String> {
        let platform = Platform::ALL.into_iter().find(|p| p.name().eq_ignore_ascii_case(&row.platform)).ok_or_else(|| format!("Unknown keyboard platform “{}”.", row.platform))?;
        let owner = if row.profile.is_empty() {
            None
        } else {
            let entry = shortcuts::entry(&row.profile).filter(|e| e.scope.is_some() && e.scope.flatten().is_none_or(|id| id == crate::ui::APP_ID));
            Some(entry.ok_or_else(|| format!("Unknown menu shortcut “{}”.", row.profile))?.id)
        };
        let command = KeyboardProfile::builtin(platform).command_key;
        let first = key.position(command, &letters::Letters::default()).ok_or("Use a key from the keyboard profile.")?;
        let by_command = match command {
            olo_protocol::CommandKey::Command => first.cmd && !first.ctrl,
            olo_protocol::CommandKey::Alt => first.alt && !first.ctrl,
            olo_protocol::CommandKey::Control => first.ctrl && !first.cmd,
        };
        if !by_command || !row.mode.is_empty() || binding.keys.len() != 1 {
            return Err("Use a single command shortcut outside a named mode for a platform alternative.".into());
        }
        Ok(Self { platform, owner, first, binding })
    }

    fn fits(&self, profile: &KeyboardProfile, used: &HashMap<Chord, Option<&'static str>>, first: Chord) -> bool {
        // A shared default such as Find Previous can be the alternative
        // for the corresponding Rex command. Even clearing either entry
        // in Keyboard preferences counts as an explicit choice.
        // Older workspaces used Close for Close Window and abbreviated
        // Previous Tab. Both have since gained their own shared commands.
        let shared = match self.owner {
            Some("app.close" | "app.close-window") => Some("app.close-window".to_owned()),
            Some("rex.prev-tab") => Some("app.previous-tab".to_owned()),
            owner => owner.and_then(|id| id.strip_prefix("rex.")).map(|suffix| format!("app.{suffix}")),
        };
        if self.owner.is_some_and(|id| profile.shortcuts.contains_key(id)) || shared.as_ref().is_some_and(|id| profile.shortcuts.contains_key(id)) {
            return false;
        }
        match used.get(&first) {
            None => true,
            Some(Some(id)) if Some(*id) == shared.as_deref() => {
                let menu = match *id {
                    "app.close-window" => action_spec("client.window.close"),
                    _ => self.owner.and_then(app_keys::by_id).and_then(|entry| action_spec(entry.command)),
                };
                menu.is_some_and(|spec| action_spec(&self.binding.action).is_some_and(|other| spec.id == other.id))
            }
            Some(_) => false,
        }
    }
}

pub(super) fn append(extras: &[Extra], profile: &KeyboardProfile, bindings: &mut Vec<KeymapBinding>) {
    if !extras.iter().any(|e| e.platform == profile.platform) || profile.command_key != KeyboardProfile::builtin(profile.platform).command_key {
        return;
    }
    // An explicitly designated terminal receives the same key for
    // Command and Shift+Command. Keep its Olo menu chords unambiguous.
    if crate::HostedRex::terminal_keys() && profile.command_key != olo_protocol::CommandKey::Control {
        return;
    }
    let letters = letters::current();
    let mut used = HashMap::new();
    for entry in shortcuts::entries().filter(|e| e.scope.flatten().is_none_or(|id| id == crate::ui::APP_ID)) {
        for keys in entry.keys(profile) {
            if let Some(first) = letters.press(keys.first) {
                let shared = (entry.scope == Some(None) && keys.then.is_none() && !profile.shortcuts.contains_key(entry.id)).then_some(entry.id);
                used.entry(first).and_modify(|owner| *owner = None).or_insert(shared);
            }
        }
    }
    for binding in bindings.iter().filter(|b| b.mode.is_none()) {
        if let Some((keys, _)) = parse_keys(&binding.keys)
            && let Some(first) = keys[0].position(profile.command_key, &letters)
        {
            used.insert(first, None);
        }
    }
    for extra in extras.iter().filter(|e| e.platform == profile.platform) {
        let Some(first) = letters.press(extra.first) else { continue };
        if extra.fits(profile, &used, first) && shortcuts::refuse_keys("", Some(Keys { first: extra.first, then: None }), profile).is_none() {
            used.insert(first, None);
            bindings.push(extra.binding.clone());
        }
    }
}
