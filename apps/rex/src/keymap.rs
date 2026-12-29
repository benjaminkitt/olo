//! Olo Rex Client commands, keyboard profiles and negotiated bindings.
//! Rex sends bindings in the order to try them, including alternatives
//! for a key whose first command is unavailable in the current pane.

mod bridge;
mod catalog;
mod command;
mod desktop;
pub(crate) use desktop::{Desktop, negotiate, refresh_profile};
mod editor;
mod keys;
mod overrides;
mod switcher;
#[cfg(test)]
mod tests;
mod workspace;

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use olo_kit::{KeyDownEvent, Keystroke};
use olo_rex_client::{KeymapAction, KeymapBinding, KeymapDiagnostic, KeymapMode};
use serde_json::{Value, json};

pub use bridge::bridge_catalog;
#[cfg(test)]
pub(crate) fn all_bridge_commands() -> Vec<bridge::ActionSpec> {
    bridge::catalog_with_panels(true)
}
pub use catalog::{CommandSpec, Permission, Scope, action_catalog, action_spec, register_actions_for};
pub use command::{Command, decode_action};
pub use editor::{CommandBrowser, CommandPage, set_command_browser};
pub(crate) use editor::{open_shortcuts, toggle_palette};
pub use keys::{KeyChord, cmd_held, command_held, configure_terminal, parse_send_key, released_key, terminal_key, to_forwarded_key, to_rex_key_event};
pub use overrides::{load_shortcuts, overrides};
pub(crate) use switcher::{WorkspaceChoice, workspace_choice};
pub use workspace::{WorkspaceKey, set_workspace_keys};

// Both pickers trim and lowercase the query when the search field changes.
fn exact_name(name: &str, query: &str) -> bool {
    let name = name.trim();
    if name.is_ascii() { name.eq_ignore_ascii_case(query) } else { name.to_lowercase() == query }
}

/// Inventory for comparing the running client with Rex's action list.
/// Commands include disabled definitions. Only registration goes over
/// the wire, with the fields understood by that connection.
pub fn command_report(revision: u32) -> Value {
    let bridge: Vec<_> = bridge_catalog()
        .into_iter()
        .map(|entry| {
            json!({
                "id":entry.id,
                "provider":"bridge::handle_bridge_request",
                "title":entry.title,
                "category":entry.category,
                "keywords":entry.keywords,
                "args":entry.args_schema,
                "permission":"bridge",
            })
        })
        .collect();
    let commands: Vec<_> = action_catalog()
        .iter()
        .map(|spec| {
            let mut entry = json!(spec);
            if !spec.supports_revision(revision) {
                entry["supported"] = json!(false);
                entry["palette"] = json!(false);
            }
            entry
        })
        .collect();
    json!({
        "revision":revision,
        "alternate":crate::alternate::profile().is_some(),
        "commands":commands,
        "bridge":bridge,
        "registration":register_actions_for(revision),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTarget {
    Client,
    Server,
    Block,
    Forward,
}

#[derive(Debug, Clone)]
pub struct SequenceHint {
    pub next_key: String,
    pub label: String,
    pub is_prefix: bool,
}

#[derive(Debug, Clone)]
pub enum KeyMatch {
    Execute { action: String, args: Option<Value>, target: KeyTarget, prefix: Vec<String> },
    Pending,
    Blocked,
    Passthrough,
}

#[derive(Debug, Clone)]
struct Binding {
    keys: Vec<KeyChord>,
    wire: Vec<String>,
    action: String,
    args: Option<Value>,
    target: KeyTarget,
    block_type: Option<String>,
    enter_mode: Option<String>,
    repeats: bool,
    source: Option<String>,
    desktop: bool,
    workspace_generation: Option<u64>,
}

type Available<'a> = dyn FnMut(&str, Option<&Value>) -> bool + 'a;
type Eligible<'a> = dyn FnMut(&Binding) -> bool + 'a;

impl Binding {
    // A keyboard change reaches the kit before the replacement Rex map.
    // A stale default must not take the new profile's keys in between.
    fn current(&self) -> bool {
        self.workspace_generation.is_none_or(|generation| generation == crate::alternate::keyboard_generation())
    }

    fn available(&self, block_type: Option<&str>, available: &mut Available<'_>) -> bool {
        if self.block_type.as_deref().is_some_and(|scope| block_type != Some(scope)) {
            return false;
        }
        match self.target {
            KeyTarget::Client => available(&self.action, self.args.as_ref()),
            KeyTarget::Block => block_type.is_some_and(|creator| self.action.strip_prefix(creator).is_some_and(|suffix| suffix.starts_with('.'))),
            KeyTarget::Forward => block_type.is_some(),
            KeyTarget::Server => true,
        }
    }

    fn execute(&self) -> KeyMatch {
        let prefix = self.wire[..self.wire.len() - 1].to_vec();
        KeyMatch::Execute { action: self.action.clone(), args: self.args.clone(), target: self.target, prefix }
    }
}

fn parse_keys(keys: &[String]) -> Option<(Vec<KeyChord>, Vec<String>)> {
    parse_binding(keys, false)
}

fn parse_binding(keys: &[String], block: bool) -> Option<(Vec<KeyChord>, Vec<String>)> {
    let wire: Vec<_> = keys.iter().flat_map(|key| key.split('>')).map(|s| s.trim().to_owned()).collect();
    if wire.is_empty() {
        return None;
    }
    let keys = wire.iter().map(|s| KeyChord::parse_binding(s, block)).collect::<Option<_>>()?;
    Some((keys, wire))
}

fn starts_with(sequence: &[KeyChord], input: &[KeyChord]) -> bool {
    sequence.len() >= input.len() && sequence.iter().zip(input).all(|(binding, pressed)| binding.matches(pressed))
}

#[derive(Default)]
struct Mode {
    bindings: Vec<Binding>,
    blocked: Vec<Vec<KeyChord>>,
    exclusive: bool,
}

struct ActiveMode {
    name: String,
    once: bool,
}

struct Prefix {
    keys: Vec<KeyChord>,
    hints: Vec<SequenceHint>,
    since: Instant,
}

impl Prefix {
    fn until(&self) -> Instant {
        self.since + Duration::from_secs(2)
    }

    fn live(&self) -> bool {
        Instant::now() < self.until()
    }
}

/// A held key belongs to the command chosen on its initial press. It
/// mustn't switch to a fallback or leak into the shell on a repeat.
struct Held {
    physical: Option<u32>,
    key: String,
    repeat: Option<Binding>,
    forward: bool,
}

impl Held {
    fn matches(&self, key: &str, physical: Option<u32>) -> bool {
        if let Some(code) = physical { self.physical == Some(code) } else { self.physical.is_none() && self.key == key }
    }
}

#[derive(Default)]
pub struct KeymapEngine {
    pub(crate) generation: u64,
    modes: HashMap<String, Mode>,
    actions: Vec<KeymapAction>,
    mode_stack: Vec<ActiveMode>,
    prefix: Option<Prefix>,
    held: Vec<Held>,
    desktop: Desktop,
    configured: bool,
    pub diagnostics: Vec<KeymapDiagnostic>,
}

impl KeymapEngine {
    pub fn new(bindings: &[KeymapBinding], modes: &[KeymapMode], diagnostics: &[KeymapDiagnostic]) -> Self {
        let mut engine = Self::default();
        engine.rebuild(bindings, modes, diagnostics);
        engine
    }

    pub fn rebuild(&mut self, bindings: &[KeymapBinding], modes: &[KeymapMode], diagnostics: &[KeymapDiagnostic]) {
        self.rebuild_with_actions(bindings, modes, diagnostics, &[]);
    }

    pub fn rebuild_with_actions(&mut self, bindings: &[KeymapBinding], modes: &[KeymapMode], diagnostics: &[KeymapDiagnostic], actions: &[KeymapAction]) {
        self.clear_pending();
        self.generation = self.generation.wrapping_add(1);
        self.modes.clear();
        self.desktop = Desktop::default();
        self.configured = false;
        self.actions = actions.to_vec();
        self.diagnostics = diagnostics.to_vec();
        for mode in modes {
            let blocked = mode.blocked.iter().flatten().filter_map(|keys| parse_keys(keys).map(|(sequence, _)| sequence)).collect();
            self.modes.insert(mode.name.clone(), Mode { blocked, exclusive: mode.exclusive, ..Default::default() });
        }
        // Rex keeps an unknown action in the returned bindings along with
        // its warning. Keep the original wording in Next Problem.
        let unknown: HashSet<_> = diagnostics
            .iter()
            .filter_map(|d| {
                let action = d.action.as_deref()?;
                (d.message.strip_prefix("unknown action \"")?.strip_suffix('"')? == action).then_some((d.source.as_deref()?, d.mode.as_deref(), d.key.as_deref()?, action))
            })
            .collect();
        for binding in bindings {
            if let Err(message) = self.add(binding) {
                let key = binding.keys.join(">");
                if let Some(source) = binding.source.as_deref()
                    && unknown.contains(&(source, binding.mode.as_deref(), key.as_str(), binding.action.as_str()))
                    && message == format!("Unknown command {}.", binding.action)
                {
                    continue;
                }
                self.diagnostics.push(KeymapDiagnostic {
                    severity: "warning".into(),
                    source: binding.source.clone(),
                    mode: binding.mode.clone(),
                    action: Some(binding.action.clone()),
                    key: Some(key),
                    message,
                });
            }
        }
        self.mode_stack.retain(|m| self.modes.contains_key(&m.name));
    }

    fn add(&mut self, binding: &KeymapBinding) -> Result<(), String> {
        let mut mode_name = binding.mode.as_deref().unwrap_or_default();
        let mut original = binding.keys.as_slice();
        let mut split;
        // Config files can store the mode and sequence together. A slash
        // in a chord such as cmd+/ is a key, not a separator.
        if let Some((mode, first)) = original.first().and_then(|key| key.split_once('/'))
            && !mode.is_empty()
            && !mode.contains(['+', '>'])
        {
            if !mode_name.is_empty() && mode_name != mode {
                return Err("The key sequence names two different modes.".into());
            }
            mode_name = mode;
            split = original.to_vec();
            split[0] = first.to_owned();
            original = &split;
        }
        let (keys, wire) = parse_binding(original, binding.block_type.is_some()).ok_or("Invalid key sequence.")?;
        let action = &binding.action;
        let target = if binding.block_type.is_some() { KeyTarget::Forward } else { self.target(action).ok_or_else(|| format!("Unknown command {action}."))? };
        let mut enter_mode = None;
        let repeats = match target {
            KeyTarget::Client => {
                let command = decode_action(action, binding.args.clone())?;
                if command.id == "client.mode.enter" {
                    enter_mode = command.args.as_ref().and_then(|args| args["name"].as_str()).map(str::to_owned);
                }
                action_spec(action).is_some_and(|spec| spec.repeats)
            }
            KeyTarget::Forward => {
                if action == "client.key.forward" {
                    decode_action(action, binding.args.clone())?;
                }
                true
            }
            _ => self.actions.iter().find(|a| a.name == *action).and_then(|a| a.repeats).unwrap_or(false),
        };
        let mode = self.modes.entry(mode_name.to_owned()).or_default();
        mode.bindings.push(Binding {
            keys,
            wire,
            action: action.clone(),
            args: binding.args.clone(),
            target,
            block_type: binding.block_type.clone(),
            enter_mode,
            repeats,
            source: binding.source.clone(),
            desktop: false,
            workspace_generation: None,
        });
        self.configured = true;
        Ok(())
    }

    /// Untitled block methods can be bound without becoming palette rows.
    pub fn server_actions(&self) -> impl Iterator<Item = &KeymapAction> {
        self.actions.iter().filter(|a| !a.no_palette && a.title.as_deref().is_some_and(|t| !t.is_empty()) && matches!(Self::server_target(a), Some(KeyTarget::Server | KeyTarget::Block)))
    }

    fn server_target(action: &KeymapAction) -> Option<KeyTarget> {
        match action.kind.as_deref() {
            Some("client") => None,
            Some("block" | "block_action" | "block_method") => Some(KeyTarget::Block),
            _ if action.name.starts_with("com.superlogical.") => Some(KeyTarget::Block),
            Some("lua" | "server" | "config" | "script") => Some(KeyTarget::Server),
            None if !action.name.contains('.') => Some(KeyTarget::Server),
            _ => None,
        }
    }

    pub fn target(&self, id: &str) -> Option<KeyTarget> {
        if id == "client.key.forward" {
            return Some(KeyTarget::Forward);
        }
        if let Some(spec) = action_spec(id) {
            return spec.supported.then_some(KeyTarget::Client);
        }
        self.actions.iter().find(|a| a.name == id).and_then(Self::server_target)
    }

    pub fn active_mode_name(&self) -> Option<&str> {
        self.mode_stack.last().map(|m| m.name.as_str())
    }

    // Search the most recently entered mode first. Keep the owner's
    // position so a one-shot binding consumes only its own mode.
    fn layers(&self) -> impl Iterator<Item = (Option<usize>, &Mode)> {
        self.mode_stack.iter().enumerate().rev().filter_map(|(index, active)| self.modes.get(&active.name).map(|mode| (Some(index), mode))).chain(self.modes.get("").map(|mode| (None, mode)))
    }

    fn exclusive(&self) -> bool {
        self.layers().any(|(_, mode)| mode.exclusive)
    }

    pub fn has_mode(&self, name: &str) -> bool {
        !name.is_empty() && self.modes.contains_key(name)
    }

    pub fn enter_mode(&mut self, name: String, once: bool) {
        self.clear_pending();
        self.mode_stack.push(ActiveMode { name, once });
    }

    pub fn exit_mode(&mut self) {
        self.clear_pending();
        self.mode_stack.pop();
    }

    pub fn exit_all_modes(&mut self) {
        self.clear_pending();
        self.mode_stack.clear();
    }

    /// Focus or configuration changed. Swallow releases belonging to the
    /// previous context without repeating its commands in a new pane.
    pub fn clear_pending(&mut self) {
        self.prefix = None;
        for held in &mut self.held {
            held.repeat = None;
            held.forward = false;
        }
    }

    pub fn pending(&self) -> bool {
        self.prefix.as_ref().is_some_and(Prefix::live)
    }

    pub fn pending_until(&self) -> Option<Instant> {
        self.prefix.as_ref().filter(|p| p.live()).map(Prefix::until)
    }

    pub fn pending_hints(&self) -> Option<(String, Vec<SequenceHint>)> {
        let prefix = self.prefix.as_ref().filter(|p| p.live())?;
        Some((prefix.keys.iter().map(KeyChord::format_human).collect::<Vec<_>>().join(" › "), prefix.hints.clone()))
    }

    pub fn engaged(&mut self) -> bool {
        if self.prefix.as_ref().is_some_and(|p| !p.live()) {
            self.prefix = None;
        }
        !self.mode_stack.is_empty() || self.prefix.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty() && !self.configured
    }

    pub fn holds(&self, k: &Keystroke, physical: Option<u32>) -> bool {
        self.held.iter().any(|held| held.matches(&k.key, physical))
    }

    pub fn release(&mut self, k: &Keystroke, physical: Option<u32>) -> bool {
        let Some(index) = self.held.iter().position(|held| held.matches(&k.key, physical)) else { return false };
        !self.held.swap_remove(index).forward
    }

    /// A picker owns the keyboard while open. Only an explicit, complete
    /// navigation chord can run here. It leaves terminal modes untouched.
    pub fn picker_step(&self, event: &KeyDownEvent, cmd: bool, physical: Option<u32>) -> Option<bool> {
        let key = &event.keystroke;
        let mods = key.modifiers;
        let function_key = key.key.strip_prefix('f').and_then(|s| s.parse::<u8>().ok()).is_some_and(|n| (1..=24).contains(&n));
        if key.composing
            || (mods.alt && key.key_char.is_some())
            || !(mods.control || mods.platform || cmd || function_key)
            || matches!(key.key.as_str(), "escape" | "enter" | "tab" | "space" | "backspace" | "delete" | "left" | "right" | "up" | "down" | "home" | "end")
            || matches!(key.key.as_str(), "a" | "c" | "v" | "x" | "y" | "z")
        {
            return None;
        }
        let chord = KeyChord::from_keystroke(key, cmd, physical);
        for (_, mode) in self.layers() {
            for binding in &mode.bindings {
                if binding.target != KeyTarget::Client || !binding.current() || !matches!(binding.keys.as_slice(), [key] if key.matches(&chord)) {
                    continue;
                }
                match binding.action.as_str() {
                    "client.list.next" => return Some(true),
                    "client.list.previous" => return Some(false),
                    _ => {}
                }
            }
            if mode.exclusive || mode.blocked.iter().any(|seq| matches!(seq.as_slice(), [key] if key.matches(&chord))) {
                break;
            }
        }
        None
    }

    /// The Find field accepts a dedicated command chord for navigating
    /// matches. Leave text, modes, prefixes and unrelated actions alone.
    pub(crate) fn find_step(&self, event: &KeyDownEvent, cmd: bool, physical: Option<u32>) -> Option<bool> {
        if !cmd || event.keystroke.composing || self.active_mode_name().is_some() || self.pending() {
            return None;
        }
        let pressed = KeyChord::from_keystroke(&event.keystroke, cmd, physical);
        let first = self.modes.get("")?.bindings.iter().find(|b| !b.desktop && b.keys[0].matches(&pressed) && b.current())?;
        if first.keys.len() != 1 || first.target != KeyTarget::Client {
            return None;
        }
        match action_spec(&first.action)?.id {
            "client.find.previous" => Some(true),
            "client.find.next" => Some(false),
            _ => None,
        }
    }

    /// A search field gives configured picker commands priority. Keep
    /// Ctrl+J and Ctrl+K local to the field, leaving plain text alone.
    pub fn search_step(&self, e: &KeyDownEvent, cmd: bool, physical: Option<u32>) -> Option<bool> {
        self.picker_step(e, cmd, physical).or_else(|| {
            let key = &e.keystroke;
            let mods = key.modifiers;
            if !mods.control || cmd || mods.alt || mods.shift || mods.platform || key.composing || self.active_mode_name().is_some() || self.pending() {
                return None;
            }
            match key.key.as_str() {
                "j" => Some(true),
                "k" => Some(false),
                _ => None,
            }
        })
    }

    pub fn handle_event(&mut self, e: &KeyDownEvent, cmd: bool, physical: Option<u32>, block_type: Option<&str>, mut available: impl FnMut(&str, Option<&Value>) -> bool) -> KeyMatch {
        self.handle_eligible(e, cmd, physical, &mut |binding| binding.available(block_type, &mut available))
    }

    /// Copy mode has its own cursor and letter commands. A competing
    /// shell or menu shortcut must not take a key from that cursor.
    pub(crate) fn copy_key(&mut self, e: &KeyDownEvent, cmd: bool, physical: Option<u32>) -> KeyMatch {
        let showing = self.pending();
        self.handle_eligible(e, cmd, physical, &mut |binding| {
            binding.target == KeyTarget::Client && action_spec(&binding.action).is_some_and(|spec| spec.scope == Scope::CopyMode || showing && spec.scope == Scope::Prefix)
        })
    }

    fn handle_eligible(&mut self, e: &KeyDownEvent, cmd: bool, physical: Option<u32>, eligible: &mut Eligible<'_>) -> KeyMatch {
        let k = &e.keystroke;
        let previous = self.held.iter().position(|held| held.matches(&k.key, physical));
        if k.composing {
            self.prefix = None;
            if let Some(index) = previous {
                if e.is_held {
                    return KeyMatch::Blocked;
                }
                self.held.swap_remove(index);
            }
            return KeyMatch::Passthrough;
        }
        if e.is_held {
            let Some(index) = previous else {
                return if self.pending() || self.exclusive() { KeyMatch::Blocked } else { KeyMatch::Passthrough };
            };
            return match &self.held[index].repeat {
                Some(binding) if binding.current() && eligible(binding) => binding.execute(),
                _ => KeyMatch::Blocked,
            };
        }
        if let Some(index) = previous {
            self.held.swap_remove(index);
        }
        let chord = KeyChord::from_keystroke(k, cmd, physical);
        let mut held = Held { physical, key: k.key.clone(), repeat: None, forward: false };
        let result = self.press(chord, eligible, &mut held);
        if !matches!(result, KeyMatch::Passthrough) {
            self.held.push(held);
        }
        result
    }

    #[cfg(test)]
    fn handle_key(&mut self, ks: &Keystroke, cmd: bool) -> KeyMatch {
        self.handle_event(&KeyDownEvent { keystroke: ks.clone(), is_held: false }, cmd, None, Some("terminal"), |_, _| true)
    }

    fn press(&mut self, chord: KeyChord, eligible: &mut Eligible<'_>, held: &mut Held) -> KeyMatch {
        let prefix = self.prefix.take().filter(|p| p.live());
        if prefix.is_some() && chord.escape() {
            return KeyMatch::Blocked;
        }
        let mut prefix = prefix;
        let continuation = prefix.as_mut().and_then(|p| {
            p.keys.push(chord.clone());
            let result = self.match_keys(&p.keys, eligible, held);
            p.keys.pop();
            result
        });
        // An unmatched continuation can begin a fresh binding. Only that
        // final key may pass to the terminal.
        if let Some(result) = continuation.or_else(|| self.match_keys(std::slice::from_ref(&chord), eligible, held)) {
            if matches!(&result, KeyMatch::Execute { action, .. } if action == "client.key_hints.show")
                && let Some(mut p) = prefix
            {
                p.since = Instant::now();
                self.prefix = Some(p);
            }
            return result;
        }
        if chord.escape() && self.mode_stack.pop().is_some() {
            return KeyMatch::Blocked;
        }
        if self.exclusive() {
            return KeyMatch::Blocked;
        }
        KeyMatch::Passthrough
    }

    fn match_keys(&mut self, keys: &[KeyChord], eligible: &mut Eligible<'_>, held: &mut Held) -> Option<KeyMatch> {
        let mut hints: Vec<SequenceHint> = Vec::new();
        let mut blocked = false;
        let mut removed: Vec<&[KeyChord]> = Vec::new();
        let escape = matches!(keys, [key] if key.escape()) && !self.mode_stack.is_empty();
        let mut selected = None;
        'layers: for (owner, mode) in self.layers() {
            // Only the current mode can replace Escape's usual exit.
            if escape && owner != self.mode_stack.len().checked_sub(1) {
                break;
            }
            for binding in &mode.bindings {
                if binding.desktop
                    || !starts_with(&binding.keys, keys)
                    || !binding.current()
                    || removed.contains(&binding.keys.as_slice())
                    || binding.enter_mode.as_deref().is_some_and(|name| !self.has_mode(name))
                    || !eligible(binding)
                {
                    continue;
                }
                if binding.keys.len() == keys.len() {
                    if !hints.is_empty() {
                        continue;
                    }
                    selected = Some((owner, binding));
                    break 'layers;
                }
                let next_key = binding.keys[keys.len()].format_human();
                if hints.iter().any(|hint| hint.next_key == next_key) {
                    continue;
                }
                let is_prefix = binding.keys.len() > keys.len() + 1;
                let label = if is_prefix {
                    "More…".to_owned()
                } else if let Some(spec) = action_spec(&binding.action) {
                    spec.title.to_owned()
                } else {
                    self.actions.iter().find(|a| a.name == binding.action).and_then(|a| a.title.clone()).unwrap_or_else(|| binding.action.clone())
                };
                hints.push(SequenceHint { next_key, label, is_prefix });
            }
            for seq in &mode.blocked {
                if starts_with(seq, keys) {
                    if seq.len() == keys.len() {
                        blocked = true;
                    } else {
                        removed.push(seq);
                    }
                }
            }
            if blocked || mode.exclusive {
                break;
            }
        }
        if let Some((owner, binding)) = selected {
            let once = owner.filter(|&index| self.mode_stack[index].once);
            held.forward = binding.target == KeyTarget::Forward;
            if binding.repeats && once.is_none() {
                held.repeat = Some(binding.clone());
            }
            let result = binding.execute();
            if let Some(index) = once
                && binding.action != "client.mode.exit"
            {
                self.mode_stack.remove(index);
            }
            return Some(result);
        }
        if hints.is_empty() && (removed.is_empty() || blocked) {
            return blocked.then_some(KeyMatch::Blocked);
        }
        self.prefix = Some(Prefix { keys: keys.to_vec(), hints, since: Instant::now() });
        Some(KeyMatch::Pending)
    }
}
