//! Native input identity outlasts a VM render. The revision of the latest
//! local edit protects text typed while a worker was answering.

mod date_picker;
mod stepper;

use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    ops::Range,
    time::Duration,
};

use olo_kit::{
    Child, ClipboardItem, Cx, Element, IntoElement as _, Menu, ParentElement as _, Styled as _, TextInput as _, View as _, WindowCx,
    app_kit::TimerId,
    clipboard, div, style, undo,
    widgets::{TextControl, TextField, TextFieldEvent, text_field},
};
use otalk_runtime::{Node, View};
use serde::{Deserialize, Serialize};

use crate::{
    bridge::{QUEUED_TEXT, Snapshot, Window},
    controls::Props as _,
    editor::{Edited, Page},
    worker::input_origin,
};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Role {
    Field,
    Editor,
    Readout,
    Stepper,
    DatePicker,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Identity {
    origin: Option<(u32, u32)>,
    role: Role,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct SavedInput {
    #[serde(flatten)]
    active: SavedField,
    // Several branches can share one generated key. The rank keeps the
    // newest drafts first across all keys when the window reopens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    detached: Vec<(usize, SavedField)>,
}

impl SavedInput {
    fn matches(&self, identity: Identity, secret: bool) -> bool {
        if secret || self.active.date.is_some() != (identity.role == Role::DatePicker) {
            return false;
        }
        // A generated key alone cannot tell which record owned a date.
        let legacy = self.detached.is_empty() && (self.active.date.is_none() || identity.origin.is_none());
        self.active.identity.map_or(legacy, |id| id == identity)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SavedField {
    // Older snapshots identified fields by key alone.
    #[serde(default)]
    identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    date: Option<Box<date_picker::SavedDate>>,
    draft: Option<String>,
    // The count's spelling alone cannot tell us whether the app saw the edit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retry_count: bool,
    selection: Range<usize>,
    offset: Option<(usize, f32)>,
    focused: bool,
}

const MAX_DETACHED: usize = 64;

struct Detached {
    key: String,
    serial: u64,
    edited_at: u64,
    field: SavedField,
    // An edit such as 009 can keep its spelling while the change to 9 is pending.
    stepper: Option<Box<stepper::Stepper>>,
}

#[derive(Default)]
struct Drafts {
    entries: VecDeque<Detached>,
    lost: bool,
}

impl Drafts {
    fn take(&mut self, key: &str, identity: Identity) -> Option<Detached> {
        let at = self.entries.iter().position(|d| d.key == key && d.field.identity == Some(identity))?;
        self.entries.remove(at)
    }

    fn keep(&mut self, key: &str, serial: u64, edited_at: u64, field: Cow<'_, SavedField>, stepper: Option<Box<stepper::Stepper>>) {
        let Some(text) = &field.draft else { return };
        let Some(identity) = field.identity else {
            self.lost = true;
            return;
        };
        self.take(key, identity);
        if key.len() > 2048 || text.len() > QUEUED_TEXT {
            self.lost = true;
            return;
        }
        let mut field = field.into_owned();
        field.focused = false;
        if let Some(date) = &mut field.date {
            date.month_focus = false;
        }
        // One render can remove several fields in HashMap order.
        let at = self.entries.partition_point(|d| d.edited_at > edited_at);
        self.entries.insert(at, Detached { key: key.to_owned(), serial, edited_at, field, stepper });
        let mut bytes = 0;
        let keep = self
            .entries
            .iter()
            .take(MAX_DETACHED)
            .take_while(|d| {
                bytes += d.field.draft.as_ref().map_or(0, String::len);
                bytes <= QUEUED_TEXT
            })
            .count();
        if keep < self.entries.len() {
            self.lost = true;
            self.entries.truncate(keep);
        }
    }

    fn restore(&mut self, saved: &HashMap<String, SavedInput>, present: &HashMap<&str, (Identity, bool)>) {
        let mut ranked = [None; MAX_DETACHED];
        for (key, input) in saved {
            for (rank, field) in &input.detached {
                if *rank >= MAX_DETACHED || ranked[*rank].replace((key, field)).is_some() {
                    self.lost = true;
                }
            }
        }
        for (key, field) in ranked.into_iter().rev().flatten() {
            self.keep(key, u64::MAX, 0, Cow::Borrowed(field), None);
        }
        for (key, input) in saved {
            if input.active.draft.is_some() && !present.get(key.as_str()).is_some_and(|&(identity, secret)| input.matches(identity, secret)) {
                self.keep(key, u64::MAX, 0, Cow::Borrowed(&input.active), None);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Inputs {
    fields: HashMap<String, Input>,
    detached: Drafts,
    flash: Option<(char, TimerId)>,
}

pub(crate) enum ChildInput {
    Line(Child<TextField>),
    Document(Child<Page>),
}

struct Input {
    child: ChildInput,
    date: Option<Box<date_picker::Picker>>,
    stepper: Option<Box<stepper::Stepper>>,
    secret: bool,
    identity: Identity,
    watches_cancel: bool,
    focus: bool,
    reveal: Option<u64>,
    pending: Option<u64>,
    edited_at: u64,
}

impl Inputs {
    pub(crate) fn seed_example(&mut self, drafts: Vec<otalk_runtime::InputDraft>) {
        // Use the normal field identity and bounds. A resize can hide an
        // entry until a later frame. The model already saw its callback.
        for draft in drafts {
            let role = if draft.date_cursor.is_some() { Role::DatePicker } else { Role::Stepper };
            let field = SavedField {
                identity: Some(Identity { origin: draft.origin, role }),
                date: draft.date_cursor.map(|day| Box::new(date_picker::SavedDate::unfinished(day))),
                selection: draft.text.len()..draft.text.len(),
                draft: Some(draft.text),
                ..Default::default()
            };
            self.detached.keep(&draft.key, u64::MAX, 0, Cow::Owned(field), None);
        }
    }

    pub(crate) fn update(&mut self, view: &View, saved: Option<&Snapshot>, serial: u64, cx: &mut Cx<Window>) {
        // Retry keeps the old fields editable while the replacement worker
        // checks access. Their current text, selection and focus take precedence.
        let retry = saved.is_some() && (!self.fields.is_empty() || !self.detached.entries.is_empty());
        let saved = saved.filter(|_| !retry);
        let mut present = HashMap::new();
        let mut displays = HashMap::new();
        for node in view.walk() {
            if is_input(node) {
                let role = match node.kind.as_str() {
                    "Stepper" => Role::Stepper,
                    "DatePicker" => Role::DatePicker,
                    "Editor" => Role::Editor,
                    _ if displays.contains_key(node.key.as_str()) => Role::Readout,
                    _ => Role::Field,
                };
                present.insert(node.key.as_str(), (Identity { origin: input_origin(node), role }, node.flag("secret")));
            } else if let Some((field, result)) = node.readout_entry() {
                displays.insert(field.key.as_str(), result);
            }
        }
        // A failed Open can discard queued edits. Reopening does not
        // acknowledge them. Keep those edits local until the next change.
        self.detached.entries.retain_mut(|d| {
            if let Some(stepper) = &mut d.stepper {
                stepper.published(serial, retry);
                d.field.retry_count = stepper.needs_retry(None);
            }
            if retry && d.serial <= serial {
                d.serial = u64::MAX;
            }
            d.serial > serial
        });
        if let Some(snapshot) = saved {
            self.detached.restore(&snapshot.inputs, &present);
        }
        self.fields.retain(|key, input| {
            if let Some(stepper) = &mut input.stepper {
                stepper.published(serial, retry);
            }
            // A successful change can remove the field that sent it.
            if let Some(sent) = input.pending.filter(|&n| n <= serial) {
                if retry {
                    input.rejected(sent);
                } else {
                    input.pending = None;
                }
            }
            if present.get(key.as_str()) == Some(&(input.identity, input.secret)) {
                return true;
            }
            // The input method and pointer can no longer reach this view.
            // Keep unfinished text, including a date the app saw as empty.
            input.child.cancel_drag(cx);
            if input.child.composing(cx) {
                input.child.cancel_composition(cx);
            }
            let correction = input.date.as_mut().is_some_and(|date| {
                // The change may have hidden its own picker, leaving
                // no node to echo the date we sent.
                date.published(serial);
                date.close(cx);
                date.needs_correction()
            });
            if input.secret {
                if let ChildInput::Line(line) = &input.child {
                    line.update(cx, TextField::clear_secret);
                }
            } else if let Some(pending) = input.pending.or(correction.then_some(u64::MAX)) {
                self.detached.keep(key, pending, input.edited_at, Cow::Owned(input.capture(cx)), input.stepper.take());
            }
            false
        });
        let mut requested_focus = None;
        let mut saved_focus = None;
        for node in view.walk().filter(|n| is_input(n)) {
            let (identity, secret) = present[node.key.as_str()];
            let field = single_line(node);
            let count = node.kind == "Stepper";
            let result = displays.get(node.key.as_str()).copied();
            let readout = result.is_some();
            let saved = saved.and_then(|s| s.inputs.get(&node.key)).filter(|s| s.matches(identity, secret)).map(|s| &s.active);
            let mut returning = if !secret && !self.detached.entries.is_empty() { self.detached.take(&node.key, identity) } else { None };
            let stepper = returning.as_mut().and_then(|d| d.stepper.take());
            let saved = saved.or_else(|| returning.as_ref().map(|d| &d.field));
            let text = saved.and_then(|s| s.draft.as_deref()).unwrap_or_else(|| node.string(if count { "reading" } else { "text" }));
            let cleaned = readout.then(|| style::one_line(text));
            let text = cleaned.as_deref().unwrap_or(text);
            let input = self.fields.entry(node.key.clone()).or_insert_with(|| Input::new(node, text.into(), identity, cx));
            if stepper.is_some() {
                input.stepper = stepper;
            } else if saved.is_some_and(|s| s.retry_count && s.draft.is_some())
                && let Some(stepper) = &mut input.stepper
            {
                stepper.retry_on_request();
            }
            let editable = node.callbacks.contains_key("change");
            let mut moved = None;
            if matches!(input.child, ChildInput::Line(_)) != field {
                // Changing many_lines replaces the native view. It may hold
                // the only copy of a queued edit.
                if saved.is_none() {
                    if input.child.composing(cx) {
                        if editable {
                            input.watch_cancel(&node.key, cx);
                            continue;
                        }
                        input.child.cancel_composition(cx);
                    }
                    moved = Some(input.capture(cx));
                }
                let content = moved.as_mut().and_then(|s| s.draft.take()).map_or(Cow::Borrowed(text), Cow::Owned);
                let mut next = Input::new(node, content, identity, cx);
                if moved.is_some() {
                    next.pending = input.pending;
                    next.edited_at = input.edited_at;
                    next.focus = input.focus;
                }
                *input = next;
            }
            let available = editable && !node.flag("away");
            let focus = available && node.flag("focus");
            let ask = focus && !input.focus;
            if ask || (requested_focus.is_none() && available && moved.as_ref().is_some_and(|s| s.focused)) {
                requested_focus = Some(&node.key);
            }
            if available && saved.is_some_and(|s| s.focused) {
                saved_focus = Some(&node.key);
            }
            input.focus = focus;
            if input.date.is_some() {
                if let Some(draft) = &returning {
                    input.pending = (draft.serial != u64::MAX).then_some(draft.serial);
                    input.edited_at = draft.edited_at;
                }
                input.update_date(node, saved, serial, cx);
                continue;
            }
            if saved.is_some_and(|s| s.draft.is_some()) {
                // Keep a recovered edit local until the next user edit.
                // Replaying its callback could repeat a committed action.
                input.pending = Some(returning.as_ref().map_or(u64::MAX, |d| d.serial));
                input.edited_at = returning.as_ref().map_or(0, |d| d.edited_at);
            }
            match &input.child {
                ChildInput::Line(child) => {
                    child.update(cx, |f, cx| {
                        if !editable && f.is_composing() {
                            f.delete_marked_text(cx);
                        }
                        f.set_enabled(editable, cx);
                        if input.pending.is_none() && !f.is_composing() {
                            if f.text() != text {
                                if readout && editable && saved.is_none() {
                                    // A calculator can submit a typed expression
                                    // with “=”. Undo restores the expression alone
                                    // so the edit callback won't submit it again.
                                    if f.text().ends_with('=') && (result == Some(true) || f.text().strip_suffix('=') == Some(text)) {
                                        f.set_text(f.text().trim_end_matches('=').to_owned(), cx);
                                    }
                                    f.set_text_undoable(text, cx);
                                } else {
                                    let selected = count && node.flag("live") && !f.text().is_empty() && f.selection() == (0..f.text().len());
                                    f.set_text(text, cx);
                                    if selected {
                                        f.select_all_text(cx);
                                    }
                                }
                            }
                            if readout {
                                f.replace_next_typed(if result == Some(true) { Some(Node::starts_readout_number) } else { None });
                            }
                        }
                        f.set_name(node.string("name").to_owned(), cx);
                        f.set_path(node.kind == "Field" && !readout && !node.flag("secret") && node.flag("path"), cx);
                        if !readout {
                            f.set_font((count || node.flag("mono")).then(|| style::mono_font(olo_kit::FontWeight::NORMAL)), node.font_size(), cx);
                        }
                        f.set_keeps_enter(count || node.callbacks.contains_key("enter"));
                        let hint = node.string("hint");
                        let compact = if node.kind == "Field" && !hint.is_empty() { node.string("compact_hint") } else { "" };
                        f.set_hints(hint.to_owned(), compact.to_owned(), cx);
                        if let Some(stepper) = &mut input.stepper {
                            f.set_unlabelled(node.flag("hidden"), cx);
                            stepper.update(node, f.text(), f.is_composing());
                        }
                        if let Some(s) = saved.or(moved.as_ref()) {
                            let from = f.text().floor_char_boundary(s.selection.start);
                            let to = f.text().floor_char_boundary(s.selection.end.max(from));
                            f.set_selection(from..to, cx);
                        } else if ask && input.pending.is_none() && !f.is_composing() {
                            // Keep a returning draft's selection until the app accepts the edit.
                            if node.flag("at_end") {
                                f.caret_to_end(cx);
                            } else {
                                f.select_all_text(cx);
                            }
                        }
                    });
                }
                ChildInput::Document(child) => {
                    child.update(cx, |p, cx| {
                        if !editable {
                            p.cancel_composition(cx);
                        }
                        p.labels(node.string("name"), node.string("hint"), cx);
                        if input.pending.is_none() && !p.composing() {
                            p.set(text, node.font_size(), editable, cx);
                        } else {
                            p.configure(node.font_size(), editable, cx);
                        }
                        if let Some(s) = saved.or(moved.as_ref()) {
                            p.select(s.selection.clone(), s.offset, cx);
                        } else if let Some(reveal) = node.props.get("reveal_id").and_then(|v| v.as_u64())
                            && input.reveal != Some(reveal)
                            && let Some(number) = node.usize("reveal").checked_sub(1)
                        {
                            let at = if number == 0 { 0 } else { p.text().match_indices('\n').nth(number - 1).map_or(p.text().len(), |(i, _)| i + 1) };
                            p.select(at..at, None, cx);
                        }
                    });
                    input.reveal = node.props.get("reveal_id").and_then(|v| v.as_u64());
                }
            }
        }
        // A later field's default must leave the keyboard in the saved field.
        if let Some(key) = saved_focus.or(requested_focus) {
            match &self.fields[key].child {
                ChildInput::Line(child) => child.focus(cx),
                ChildInput::Document(child) => child.focus(cx),
            }
        }
    }

    pub(crate) fn has_field_edit(&self, cx: &WindowCx) -> bool {
        self.fields.values().any(|i| (i.stepper.is_some() || i.date.is_some()) && (i.pending.is_some() || i.child.composing(cx)))
    }

    // A held shortcut can wait for an edit already on its way. Only
    // a new press may submit a draft or retry a failed edit.
    pub(crate) fn edits_for_repeat(&self, cx: &WindowCx) -> Option<Box<[u64]>> {
        let mut waiting = Vec::new();
        for input in self.fields.values() {
            let serial = if let Some(stepper) = &input.stepper {
                stepper.repeat_serial().or(input.pending)
            } else if input.date.as_ref().is_some_and(|picker| picker.enabled()) {
                input.pending
            } else {
                continue;
            };
            if serial == Some(u64::MAX) || input.child.composing(cx) {
                return None;
            }
            if let Some(serial) = serial {
                waiting.push(serial);
            }
        }
        Some(waiting.into_boxed_slice())
    }

    pub(crate) fn has_pending_edit(&self) -> bool {
        self.fields.values().any(|input| input.pending.is_some())
    }

    pub(crate) fn take_draft_loss(&mut self) -> bool {
        std::mem::take(&mut self.detached.lost)
    }

    pub(crate) fn failed(&mut self, serial: u64) {
        for draft in &mut self.detached.entries {
            if let Some(stepper) = &mut draft.stepper {
                stepper.failed(serial);
            }
            if draft.serial == serial {
                draft.serial = u64::MAX;
            }
        }
        for input in self.fields.values_mut() {
            if let Some(stepper) = &mut input.stepper {
                stepper.failed(serial);
            }
            input.rejected(serial);
        }
    }

    pub(crate) fn changed(&mut self, key: &str, serial: u64, cx: &WindowCx) -> Option<usize> {
        let input = self.fields.get_mut(key)?;
        input.pending = Some(serial);
        input.edited_at = serial;
        Some(input.child.text(cx).len())
    }

    pub(crate) fn pending(&self, key: &str, serial: u64, secret: bool, cx: &WindowCx) -> Option<String> {
        if let Some(input) = self.fields.get(key).filter(|i| i.pending == Some(serial)) {
            return (input.secret == secret && !input.child.composing(cx)).then(|| input.child.text(cx).to_owned());
        }
        self.detached.entries.iter().find(|d| !secret && d.key == key && d.serial == serial)?.field.draft.clone()
    }

    pub(crate) fn composing(&self, cx: &WindowCx) -> bool {
        self.fields.values().any(|i| i.child.composing(cx))
    }

    pub(crate) fn dragging(&self, cx: &WindowCx) -> bool {
        self.fields.values().any(|i| i.child.dragging(cx))
    }

    pub(crate) fn deactivate(&self, cx: &mut WindowCx) {
        for input in self.fields.values() {
            input.child.cancel_drag(cx);
            if input.date.as_ref().is_some_and(|date| date.in_month(cx))
                && let ChildInput::Line(field) = &input.child
            {
                field.focus(cx);
            }
        }
    }

    pub(crate) fn save(&self, cx: &WindowCx) -> HashMap<String, SavedInput> {
        let mut saved = HashMap::new();
        for (key, input) in self.fields.iter().filter(|(_, i)| !i.secret) {
            saved.insert(key.clone(), SavedInput { active: input.capture(cx), detached: Vec::new() });
        }
        for (rank, draft) in self.detached.entries.iter().enumerate() {
            saved.entry(draft.key.clone()).or_default().detached.push((rank, draft.field.clone()));
        }
        saved
    }

    // A keypad edits the one designated entry. Leave the focus
    // alone if the app has no such field or has more than one.
    pub(crate) fn focus_entry(&self, cx: &mut Cx<Window>) {
        let mut fields = self.fields.values().filter_map(|input| match &input.child {
            ChildInput::Line(field) if input.focus && !input.secret && field.read(cx).enabled() => Some(field),
            _ => None,
        });
        if let Some(field) = fields.next()
            && fields.next().is_none()
        {
            field.focus(cx);
        }
    }

    pub(crate) fn readout(&self, owner: &Node) -> Option<&Child<TextField>> {
        let (node, _) = owner.readout_entry()?;
        let input = self.fields.get(&node.key)?;
        match &input.child {
            ChildInput::Line(field) if input.identity.role == Role::Readout && !input.secret && !node.flag("away") => Some(field),
            _ => None,
        }
    }

    fn flash(&mut self, c: char, cx: &mut Cx<Window>) {
        let key = match c {
            '*' => '×',
            '/' => '÷',
            '-' => '−',
            _ if "0123456789.()=÷×+−^!EπC".contains(c) => c,
            _ => return,
        };
        if let Some((_, timer)) = self.flash.take() {
            cx.cancel(timer);
        }
        let timer = cx.after_do(Duration::from_millis(120), |window, cx| {
            window.controls.inputs.flash = None;
            cx.invalidate();
        });
        self.flash = Some((key, timer));
        cx.invalidate();
    }

    pub(crate) fn flashed(&self, label: &str) -> bool {
        self.flash.is_some_and(|(key, _)| label.len() == key.len_utf8() && label.starts_with(key))
    }

    pub(crate) fn clear_search(&self, key: &str, cx: &mut Cx<Window>) {
        if let Some(Input { child: ChildInput::Line(field), secret: false, .. }) = self.fields.get(key) {
            field.update(cx, |f, cx| {
                if f.enabled() && !f.is_composing() {
                    f.replace_all("", cx);
                }
            });
            field.focus(cx);
        }
    }

    pub(crate) fn draw(&self, node: &Node, problem: bool, cx: &WindowCx) -> Element {
        match &self.fields[&node.key].child {
            ChildInput::Line(line) if node.flag("bare") => div().min_w_0().h(olo_kit::px(olo_kit::metrics::CONTROL_HEIGHT.max(node.font_size()))).child(line),
            ChildInput::Line(line) => TextControl::new(cx, line).error(problem).into_element(),
            ChildInput::Document(doc) => div().min_h_0().min_w_0().child(doc),
        }
    }

    pub(crate) fn editing(&self, cx: &WindowCx) -> bool {
        self.fields.values().any(|i| i.child.focused(cx) || i.date.as_ref().is_some_and(|picker| picker.in_month(cx)))
    }

    fn focused(&self, cx: &WindowCx) -> Option<&Input> {
        self.fields.values().find(|i| i.child.focused(cx))
    }

    pub(crate) fn menu(&self, cx: &WindowCx) -> Menu {
        self.menu_with_history(cx, false, false)
    }

    pub(crate) fn menu_with_history(&self, cx: &WindowCx, undo: bool, redo: bool) -> Menu {
        let (undo, redo, cut, copy, paste, all) = if let Some(input) = self.focused(cx) {
            input.enabled(cx)
        } else {
            // A DatePicker can move focus from the text field into its month.
            let active = (undo || redo) && !self.editing(cx) && !self.composing(cx);
            (undo && active, redo && active, false, false, false, false)
        };
        undo::edit_items_named(Menu::new("Edit"), undo.then_some(""), redo.then_some(""))
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(cut)
            .item("Copy", "copy")
            .key("c")
            .enabled(copy)
            .item("Paste", "paste")
            .key("v")
            .enabled(paste)
            .separator()
            .item("Select All", "select-all")
            .key("a")
            .enabled(all)
    }

    pub(crate) fn command(&self, command: &str, cx: &mut WindowCx) -> bool {
        let Some(input) = self.focused(cx) else { return false };
        if input.child.composing(cx) {
            return false;
        }
        match &input.child {
            ChildInput::Document(page) => page.update(cx, |p, cx| p.command(command, cx)),
            ChildInput::Line(line) => line.update(cx, |field, cx| {
                match command {
                    "undo" => field.undo_step(cx),
                    "redo" => field.redo_step(cx),
                    "cut" if !input.secret && !field.selection().is_empty() => {
                        field.copy_to_clipboard();
                        field.insert("", cx);
                    }
                    "copy" if input.identity.role == Role::Readout && !input.secret && field.selection().is_empty() && !field.text().is_empty() => {
                        clipboard::write(ClipboardItem::new_string(field.text().to_owned()));
                    }
                    "copy" if !input.secret => field.copy_to_clipboard(),
                    "paste" => field.paste_from_clipboard(cx),
                    "select-all" => field.select_all_text(cx),
                    _ => return false,
                }
                true
            }),
        }
    }
}

impl Window {
    // A command can arrive after focus moved or while several fields
    // still await replies. Wait for each field's latest change.
    pub(crate) fn commit_fields_for_action(&mut self, view: &View, cx: &mut Cx<Self>) -> Result<Box<[u64]>, ()> {
        let mut waiting = Vec::new();
        for node in view.walk().filter(|n| matches!(n.kind.as_str(), "Stepper" | "DatePicker") && !n.flag("away") && n.callbacks.contains_key("change")) {
            let serial = if node.kind == "Stepper" { self.commit_count(&node.key, cx)? } else { self.commit_date(&node.key, cx)? };
            if let Some(serial) = serial {
                waiting.push(serial);
            }
        }
        Ok(waiting.into_boxed_slice())
    }
}

pub(crate) fn is_input(node: &Node) -> bool {
    matches!(node.kind.as_str(), "Field" | "Editor" | "Stepper" | "DatePicker")
}

fn single_line(node: &Node) -> bool {
    !node.multiline()
}

impl Input {
    fn rejected(&mut self, serial: u64) {
        if let Some(date) = &mut self.date {
            date.rejected(serial, &mut self.pending);
        } else if self.pending == Some(serial) {
            self.pending = Some(u64::MAX);
        }
    }

    fn capture(&self, cx: &WindowCx) -> SavedField {
        if let Some(date) = self.save_date(cx) {
            return date;
        }
        let composing = self.child.composing(cx);
        let draft = (self.pending.is_some() || composing).then(|| self.child.text(cx).to_owned());
        let (selection, offset) = match &self.child {
            ChildInput::Line(line) => (line.read(cx).selection(), None),
            ChildInput::Document(doc) => (doc.read(cx).selection(), Some(doc.read(cx).position())),
        };
        let retry_count = self.stepper.as_ref().is_some_and(|stepper| stepper.needs_retry(if composing { draft.as_deref() } else { None }));
        SavedField { identity: Some(self.identity), date: None, draft, retry_count, selection, offset, focused: self.child.focused(cx) }
    }

    // A committed word already schedules a render. Cancellation restores the
    // selection without an edit, so the host must finish the switch itself.
    fn watch_cancel(&mut self, key: &str, cx: &mut Cx<Window>) {
        if self.watches_cancel {
            return;
        }
        self.watches_cancel = true;
        let line = matches!(self.child, ChildInput::Line(_));
        let key = key.to_owned();
        let cancelled = move |w: &mut Window, _: &text_field::CompositionCancelled, cx: &mut Cx<Window>| {
            if w.component_node(&key).is_some_and(|n| n.kind == "Field" && single_line(n) != line) {
                w.message(crate::bridge::Message::Refresh, cx);
            }
        };
        match &self.child {
            ChildInput::Line(field) => cx.subscribe(field, cancelled),
            ChildInput::Document(doc) => cx.subscribe(doc, cancelled),
        }
    }

    fn new(node: &Node, text: Cow<'_, str>, identity: Identity, cx: &mut Cx<Window>) -> Self {
        let key = node.key.clone();
        let secret = node.flag("secret");
        let readout = identity.role == Role::Readout;
        let stepper = (node.kind == "Stepper").then(Box::<stepper::Stepper>::default);
        let date = (identity.role == Role::DatePicker).then(|| Box::new(date_picker::Picker::new(node)));
        let child = if let Some(picker) = &date {
            ChildInput::Line(date_picker::field(node, picker, cx))
        } else if stepper.is_some() {
            ChildInput::Line(stepper::field(node, &text, cx))
        } else if single_line(node) {
            let field = text_field(cx, |f| {
                let line = f.password(secret).secret(secret).with_text(text);
                if readout { line.font_size(20.).align(text_field::Align::Right) } else { line }
            });
            cx.subscribe(&field, move |w: &mut Window, event: &TextFieldEvent, cx| match event {
                TextFieldEvent::Changed => w.edited(&key, cx),
                TextFieldEvent::Entered => {
                    if readout {
                        w.controls.inputs.flash('=', cx);
                    }
                    w.invoke(&key, "enter", vec![], cx);
                }
                TextFieldEvent::Typed(text) => {
                    if readout && let Some(last) = text.chars().next_back() {
                        w.controls.inputs.flash(last, cx);
                    }
                }
            });
            ChildInput::Line(field)
        } else {
            let page = cx.new_view(|_| Page::new(text.into(), node.font_size(), false, node.callbacks.contains_key("change")).named(node.string("name")));
            cx.subscribe(&page, move |w: &mut Window, _: &Edited, cx| w.edited(&key, cx));
            ChildInput::Document(page)
        };
        Self { child, date, stepper, secret, identity, watches_cancel: false, focus: false, pending: None, edited_at: 0, reveal: None }
    }

    fn enabled(&self, cx: &WindowCx) -> (bool, bool, bool, bool, bool, bool) {
        let (undo, redo, selected, editable, any) = match &self.child {
            ChildInput::Line(line) => {
                let f = line.read(cx);
                (f.can_undo(), f.can_redo(), !f.selection().is_empty(), f.enabled(), !f.text().is_empty())
            }
            ChildInput::Document(page) => {
                let p = page.read(cx);
                (p.can_undo(), p.can_redo(), !p.selection().is_empty(), p.editable, !p.text().is_empty())
            }
        };
        let cut = selected && !self.secret && editable;
        let copy = !self.secret && (selected || self.identity.role == Role::Readout && any);
        let active = !self.child.composing(cx);
        (undo && active, redo && active, cut && active, copy && active, editable && active, any && active)
    }
}

impl ChildInput {
    fn cancel_drag(&self, cx: &mut WindowCx) {
        if self.dragging(cx) {
            match self {
                Self::Line(line) => line.update(cx, |field, _| field.cancel_drag()),
                Self::Document(doc) => doc.update(cx, Page::cancel_drag),
            }
        }
    }

    fn cancel_composition(&self, cx: &mut WindowCx) {
        match self {
            Self::Line(field) => field.update(cx, |f, cx| f.delete_marked_text(cx)),
            Self::Document(doc) => doc.update(cx, Page::cancel_composition),
        }
    }

    fn dragging(&self, cx: &WindowCx) -> bool {
        match self {
            Self::Line(field) => field.read(cx).is_dragging(),
            Self::Document(doc) => doc.read(cx).is_dragging(),
        }
    }

    fn text<'a>(&self, cx: &'a WindowCx) -> &'a str {
        match self {
            Self::Line(line) => line.read(cx).text(),
            Self::Document(page) => page.read(cx).text(),
        }
    }

    fn focused(&self, cx: &WindowCx) -> bool {
        match self {
            Self::Line(line) => line.is_focused(cx),
            Self::Document(page) => page.is_focused(cx),
        }
    }

    fn composing(&self, cx: &WindowCx) -> bool {
        match self {
            Self::Line(line) => line.read(cx).is_composing(),
            Self::Document(page) => page.read(cx).composing(),
        }
    }
}
