//! Recording belongs to one shortcut draft. It never grabs keys from
//! another window or starts a command as the user presses its keys.

use super::*;
use crate::keymap::{KeyChord, cmd_held, desktop};
use olo_kit::Keystroke;
use olo_protocol::{KeyboardProfile, shortcuts};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Tool {
    Record,
    Append,
    Add,
    Details,
    CopyPath,
    CopyLua,
    ResetAll,
}

impl Tool {
    pub(super) fn parse(action: &str) -> Option<Self> {
        Some(match action {
            "shortcut.record" => Self::Record,
            "shortcut.append" => Self::Append,
            "shortcut.add" => Self::Add,
            "shortcut.problems" => Self::Details,
            "shortcut.copy_path" => Self::CopyPath,
            "shortcut.copy_lua" => Self::CopyLua,
            "shortcut.reset_all" => Self::ResetAll,
            _ => return None,
        })
    }

    fn title(self, label: &str) -> String {
        let base = match self {
            Self::Record => "Record",
            Self::Append => "Append Key",
            Self::Add => "Add Shortcut",
            Self::Details => "Next Problem",
            Self::CopyPath => "Copy Configuration Path",
            Self::CopyLua => "Copy Shortcuts as Lua",
            Self::ResetAll => "Reset All Shortcuts",
        };
        let title = olo_kit::words::tr(base);
        if label == base || label == title { title.to_owned() } else { format!("{title} · {label}") }
    }
}

#[derive(Default)]
pub(super) struct State {
    record: Option<bool>,
    pub adding: bool,
    pub summary: String,
    reset: bool,
    problem: usize,
    file_version: u64,
    pub changed: bool,
    _watch: Option<olo_kit::watch::Watch>,
}

impl State {
    pub(super) fn new(dir: &'static Path, kind: Browser, cx: &mut Cx<Editor>) -> Self {
        let to = cx.messenger();
        let watch = if kind == Browser::Shortcuts {
            overrides::watch(dir, move || {
                to.send(Msg::ShortcutFile);
            })
        } else {
            None
        };
        Self { _watch: watch, ..Self::default() }
    }

    pub(super) fn cancel(&mut self) {
        self.record = None;
        self.reset = false;
    }

    pub(super) fn select(&mut self) {
        self.cancel();
        self.adding = false;
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    EditsText,
    NeedsModifier,
    NeedsAnyModifier,
    ModifierOnly,
    Unsupported,
}

impl Refusal {
    fn explanation(self) -> &'static str {
        match self {
            Self::EditsText => "That shortcut edits text. Choose another combination.",
            Self::NeedsModifier => "Add Control, Alt or the command key to a typing key.",
            Self::NeedsAnyModifier => "Hold a modifier with this key.",
            Self::ModifierOnly => "Keep holding the modifier and press another key.",
            Self::Unsupported => "Rex cannot record this key.",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Capture {
    Recorded(String),
    Refused(Refusal),
    Cancel,
    Clear,
}

pub(super) fn capture(k: &Keystroke, cmd: bool, physical: Option<u32>, continuation: bool) -> Capture {
    use Capture::*;
    use Refusal::*;
    if physical.is_some_and(|code| shortcuts::MODIFIER_KEYS.contains(&code)) || matches!(k.key.as_str(), "shift" | "control" | "ctrl" | "alt" | "super" | "meta" | "cmd") {
        return Refused(ModifierOnly);
    }
    if !k.modifiers.modified() {
        match k.key.as_str() {
            "escape" => return Cancel,
            "backspace" | "delete" => return Clear,
            _ => {}
        }
    }
    let mods = k.modifiers;
    let (key, shifted) = olo_kit::keys::named(k);
    if k.composing || mods.function || key.is_empty() || key.contains(['>', '+']) || key.chars().any(char::is_control) {
        return Refused(Unsupported);
    }
    let shifted = shifted && crate::keymap::keys::keep_shift(cmd);
    let command = cmd || mods.platform;
    let control = mods.control && !cmd;
    if !continuation && !mods.alt && (command || control && !olo_kit_base::keys::command_key()) && matches!(&*key, "a" | "c" | "v" | "x" | "y" | "z") && !(command && shifted && key == "c") {
        return Refused(EditsText);
    }
    let mut wire = String::new();
    for (set, prefix) in [(control, "ctrl+"), (mods.alt, "alt+"), (shifted, "shift+"), (command, "cmd+")] {
        if set {
            wire.push_str(prefix);
        }
    }
    wire.push_str(&key);
    if KeyChord::parse(&wire).is_none() {
        return Refused(Unsupported);
    }
    if !continuation && !(control || command || mods.alt) {
        if key.chars().count() == 1 || key == "space" {
            return Refused(NeedsModifier);
        }
        let code = physical.unwrap_or_else(|| olo_kit::keys::evdev(&key));
        if !shifted && !shortcuts::assignable_alone(code) {
            return Refused(NeedsAnyModifier);
        }
    }
    Recorded(wire)
}

pub(super) fn recorded(previous: &str, append: bool, key: &str) -> String {
    let (mode, path) = split(previous.trim());
    let next = if append && !path.is_empty() { format!("{path}>{key}") } else { key.to_owned() };
    sequence(mode, &[next])
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Taken {
    System(&'static str),
    Menu(&'static str),
}

pub(super) fn taken(input: &str, profile: &KeyboardProfile) -> Option<Taken> {
    let pressed = KeyChord::parse(input)?;
    for entry in shortcuts::entries() {
        if entry.scope.flatten().is_some_and(|app| app != ui::APP_ID) {
            continue;
        }
        for keys in entry.keys(profile) {
            let Some(name) = desktop::key_name(keys.first, profile) else { continue };
            if KeyChord::parse(&name).as_ref() == Some(&pressed) && shortcuts::hosted_keys(entry.id, profile).contains(&keys) {
                return Some(if entry.scope.is_none() { Taken::System(entry.title) } else { Taken::Menu(entry.title) });
            }
        }
    }
    None
}

fn caps(path: &[KeyChord]) -> String {
    path.iter().map(|key| key.hint(true)).collect::<Vec<_>>().join(" › ")
}

pub(super) fn detail(row: &Row, engine: &KeymapEngine, layer: &KeymapLayer) -> String {
    let mut parts = Vec::new();
    let (mode, path) = split(&row.sequence);
    if row.sequence.is_empty() && layer.removals.iter().any(|r| r.action.as_deref() == Some(&row.action)) {
        parts.push("Removed here. Use Reset to restore it.".to_string());
    } else if conflicts::recorded(layer, row) {
        parts.push("Recorded here".into());
    } else if matches!(row.source.as_str(), "olo-desktop" | "olo-workspace") {
        parts.push("Default shortcut".into());
    } else {
        parts.push(row.source.clone());
    }
    if let Some((keys, _)) = parse_keys(&[path.to_owned()]) {
        parts.push(caps(&keys));
    }
    if let Some(name) = mode {
        parts.push(name.to_owned());
        if let Some(layer) = engine.modes.get(name) {
            parts.push(if layer.exclusive { "Exclusive".into() } else { "Inherits other shortcuts".into() });
            if !layer.blocked.is_empty() {
                let blocked = layer.blocked.iter().map(|path| caps(path)).collect::<Vec<_>>().join(", ");
                parts.push(format!("Blocks {blocked}"));
            }
        } else {
            parts.push("The current configuration has no such mode.".into());
        }
    }
    if let Some(spec) = action_spec(&row.action) {
        parts.push(spec.category.to_owned());
    }
    let hint = argument_hint(engine, &row.action);
    if hint != "No arguments" {
        parts.push(hint);
    }
    parts.join(" · ")
}

impl Editor {
    fn extra_enabled(&self, tool: Tool) -> bool {
        if self.kind != Browser::Shortcuts || self.busy || !self.browser.tools.iter().any(|(_, id)| Tool::parse(id) == Some(tool)) {
            return false;
        }
        match tool {
            Tool::CopyPath | Tool::Details => true,
            Tool::CopyLua | Tool::ResetAll => {
                let layer = &self.stored.layer;
                self.stored.error.is_none()
                    && !self.recorder.changed
                    && (!layer.bindings.is_empty() || !layer.removals.is_empty())
                    && (tool == Tool::CopyLua || self.browser.offers(super::Tool::Reset))
            }
            _ => self.enabled(super::Tool::Save),
        }
    }

    pub(super) fn shortcut_tools(&self, width: f32, cx: &mut Cx<Self>) -> Option<Element> {
        if self.kind != Browser::Shortcuts {
            return None;
        }
        let revision = self.revision;
        let selected = self.list.selected_row();
        let mut menu = olo_kit::Menu::new("");
        let mut record = None;
        for (name, action) in &self.browser.tools {
            let Some(tool) = Tool::parse(action) else { continue };
            if tool == Tool::Record {
                record = Some(tool.title(name));
            } else {
                menu = menu.item(tool.title(name), action.clone()).enabled(self.extra_enabled(tool));
            }
        }
        if record.is_none() && menu.items.is_empty() {
            return None;
        }
        let text = self.recorder.summary.clone();
        let mut row = div().flex().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(text).cut(true).dim(true)));
        if let Some(title) = record {
            row = row.child(Button::new(title).id("rex-record").pushed(self.recorder.record.is_some()).min_width(0.).max_width(width / 3.).enabled(self.extra_enabled(Tool::Record)).on_click(
                cx.listener(move |v: &mut Self, _, cx| {
                    if v.revision == revision && v.list.selected_row() == selected {
                        v.shortcut_action(Tool::Record, cx);
                    }
                }),
            ));
        }
        if !menu.items.is_empty() {
            let choose = cx.listener(move |v: &mut Self, action: &str, cx| {
                if v.revision == revision
                    && v.list.selected_row() == selected
                    && let Some(tool) = Tool::parse(action)
                {
                    v.shortcut_action(tool, cx);
                }
            });
            let choose = std::rc::Rc::new(choose);
            row = row.child(Button::new("More").id("rex-shortcut-tools").menu().enabled(!self.busy).min_width(0.).max_width(width / 3.).on_click(move |_, cx| {
                let at = cx.listener_shown();
                let choose = choose.clone();
                olo_kit::menu::popup(cx, menu.clone(), at, olo_kit::Corner::BottomLeft, move |command, cx| choose(command, cx));
            }));
        }
        Some(row)
    }

    fn shortcut_action(&mut self, tool: Tool, cx: &mut Cx<Self>) {
        if !self.extra_enabled(tool) || !EDITORS.lock().unwrap_or_else(|e| e.into_inner()).accepts(&self.browser) || self.query != self.filter.read(cx).text().trim().to_lowercase() {
            return;
        }
        let recording = self.recorder.record.is_some();
        let reset = self.recorder.reset;
        self.recorder.cancel();
        self.pending = None;
        match tool {
            Tool::Record if recording => self.status = "Recording cancelled.".into(),
            Tool::Record | Tool::Append => {
                let append = tool == Tool::Append;
                let draft = self.shortcut.read(cx).text().to_owned();
                let (_, keys) = split(draft.trim());
                if append && parse_keys(&[keys.to_owned()]).is_none() {
                    self.status = "Record or enter the first key before adding another.".into();
                } else {
                    self.shortcut.focus(cx);
                    self.recorder.record = Some(append);
                    self.status = "Press a shortcut. Escape cancels. Backspace clears the field.".into();
                }
            }
            Tool::Add => {
                self.recorder.adding = true;
                self.shortcut.update(cx, |f, cx| f.set_text(String::new(), cx));
                self.shortcut.focus(cx);
                self.status = "Enter another shortcut and choose Save to keep both.".into();
            }
            Tool::ResetAll if !reset => {
                self.recorder.reset = true;
                self.status = "Choose Reset All Shortcuts again to remove all recorded changes.".into();
            }
            Tool::ResetAll => {
                self.write(Some(KeymapLayer { name: self.stored.layer.name.clone(), ..Default::default() }), cx);
                return;
            }
            Tool::CopyPath => {
                let state = ui::the_hub().state.lock().unwrap_or_else(|e| e.into_inner());
                let path = state.hosts.get("local").and_then(|h| h.keymap_config.as_ref()).map(|c| c.path.clone());
                drop(state);
                if let Some(path) = path.filter(|s| !s.is_empty()) {
                    self.copy_shortcuts(path, "Copied the configuration path.", cx);
                } else {
                    self.status = "Connect to the local server to get its configuration path.".into();
                }
            }
            Tool::CopyLua => match lua::export(&self.stored.layer) {
                Ok(text) => self.copy_shortcuts(text, "Copied the shortcuts. Review them before adding them to init.lua.", cx),
                Err(reason) => self.status = reason.to_owned(),
            },
            Tool::Details => {
                let app = ui::app();
                let issues = &app.keymap.diagnostics;
                self.status = if issues.is_empty() {
                    "The current keymap has no reported problems.".into()
                } else {
                    let i = self.recorder.problem % issues.len();
                    self.recorder.problem = i + 1;
                    let issue = &issues[i];
                    let mut parts = vec![format!("{} / {}", i + 1, issues.len()), issue.severity.clone()];
                    parts.extend([&issue.source, &issue.mode, &issue.key, &issue.action].into_iter().flatten().cloned());
                    parts.push(issue.message.clone());
                    parts.join(" · ")
                };
            }
        }
        cx.invalidate();
    }

    fn copy_shortcuts(&mut self, text: String, success: &'static str, cx: &mut Cx<Self>) {
        let to = cx.messenger();
        let revision = self.revision;
        self.status = "Copying…".into();
        olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string(text), move |accepted| {
            to.send(Msg::Copied(revision, if accepted { success } else { "The clipboard did not accept the copy." }));
        });
    }

    pub(super) fn capture_shortcut(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) -> bool {
        let Some(append) = self.recorder.record else { return false };
        let k = &event.keystroke;
        if !self.shortcut.is_focused(cx)
            || !self.enabled(super::Tool::Save)
            || k.composing
            || self.shortcut.read(cx).is_composing()
            || !EDITORS.lock().unwrap_or_else(|e| e.into_inner()).accepts(&self.browser)
        {
            self.recorder.cancel();
            cx.invalidate();
            return false;
        }
        cx.capture_press(event);
        if event.is_held {
            return true;
        }
        let previous = self.shortcut.read(cx).text().to_owned();
        let (mode, _) = split(previous.trim());
        match capture(k, cmd_held(k), cx.physical_keycode(), append || mode.is_some()) {
            Capture::Recorded(key) => {
                let next = recorded(&previous, append, &key);
                self.shortcut.update(cx, |field, cx| field.set_text(next, cx));
                self.status = match taken(&key, &olo_kit_base::keys::profile()) {
                    Some(Taken::System(title)) => format!("Olo uses this shortcut for {title}. It may not reach this window."),
                    Some(Taken::Menu(title)) if !append => format!("The {title} menu item uses this shortcut. Review it before saving."),
                    _ => "Choose Save to keep this shortcut.".into(),
                };
                self.recorder.cancel();
            }
            Capture::Refused(reason) => self.status = reason.explanation().into(),
            Capture::Cancel => {
                self.status = "Recording cancelled.".into();
                self.recorder.cancel();
            }
            Capture::Clear => {
                self.shortcut.update(cx, |field, cx| field.set_text(String::new(), cx));
                self.status = "Shortcut field cleared. Remove deletes the current shortcut.".into();
                self.recorder.cancel();
            }
        }
        cx.invalidate();
        true
    }

    pub(super) fn inspect_file(&mut self, cx: &mut Cx<Self>) {
        if self.kind != Browser::Shortcuts || self.busy || self.stored.error.is_some() {
            return;
        }
        self.recorder.file_version = self.recorder.file_version.wrapping_add(1);
        let version = self.recorder.file_version;
        let to = cx.messenger();
        let old = self.stored.clone();
        let dir = self.dir;
        ui::the_hub().rt.spawn_blocking(move || {
            to.send(Msg::ShortcutFileRead(version, !overrides::unchanged(dir, &old)));
        });
    }

    pub(super) fn file_read(&mut self, version: u64, changed: bool, cx: &mut Cx<Self>) {
        if self.busy || version != self.recorder.file_version || self.recorder.changed == changed {
            return;
        }
        self.recorder.changed = changed;
        self.recorder.cancel();
        self.pending = None;
        self.status = if changed { "Shortcuts changed on disk. Reload to use them and discard your draft." } else { "The original shortcuts are back on disk." }.into();
        self.update_fields(cx);
        cx.invalidate();
    }

    pub(super) fn stop_recording(&mut self, cx: &mut Cx<Self>) {
        if self.recorder.record.take().is_some() {
            self.status = "Recording cancelled.".into();
            cx.invalidate();
        }
    }
}
