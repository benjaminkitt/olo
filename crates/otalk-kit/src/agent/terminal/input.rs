use super::{Event, Message, Pane};
use olo_kit::{Cx, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollWheelEvent, TextInput, TimerId, keys, term_keys};
use olo_rex_client::KeyEvent;
use olo_rex_term::{
    mouse::{self, Wheel},
    settings::{PADDING, TEXT_SIZE, TEXT_SIZES},
};
use olo_rex_vt::{
    GhosttyTerminal, ScreenKind,
    input::{MouseAction, MouseButton as Button},
};
use std::time::Duration;

type Cell = (u16, u16);

pub(super) enum Action {
    Text(String),
    Key(KeyDownEvent, bool),
    Waiting(u64, TimerId),
    Paste(String),
    Copy,
    SelectAll,
    Scroll(f32),
    Down(Cell, Modifiers, usize),
    Drag(Cell, Modifiers),
    Release(Cell, Modifiers),
    Wheel(Cell, Modifiers, f32),
}

enum SendToRex {
    Bytes(Vec<u8>),
    Return,
    Key(KeyEvent),
    Paste(String),
}

fn terminal_key(keys: &olo_kit::Keystroke) -> term_keys::Key<'_> {
    let mut key = term_keys::Key::of(keys);
    if key.name == "return" {
        key.name = "enter";
    }
    key
}

// The server interprets modified keys with the keyboard protocol the
// program requested. Ordinary characters arrive through TextInput.
fn key_input(e: KeyDownEvent, command: bool, term: &GhosttyTerminal) -> SendToRex {
    let keys = e.keystroke;
    let mut key = terminal_key(&keys);
    if command {
        key.shift = false;
    }
    let flags = term.kitty_keyboard_flags();
    if !keys.modifiers.platform
        && !term_keys::kitty_encodes(key, flags)
        && let Some(bytes) = term_keys::bytes(key, term_keys::Modes { app_cursor: term.dec_mode(1), kitty: flags != 0 })
    {
        // Shift+Return and Control+M can also produce a carriage return.
        // Only plain Return dismisses the prompt placement instruction.
        if key.name == "enter" && !e.is_held && !key.ctrl && !key.alt && !key.shift && bytes.as_slice() == b"\r" {
            return SendToRex::Return;
        }
        return SendToRex::Bytes(bytes);
    }
    let name = match key.name {
        "left" | "right" | "up" | "down" => format!("arrow_{}", key.name),
        "pageup" => "page_up".into(),
        "pagedown" => "page_down".into(),
        "," => "comma".into(),
        "." => "period".into(),
        "/" => "slash".into(),
        "\\" => "backslash".into(),
        "-" => "minus".into(),
        "=" => "equal".into(),
        "[" => "bracket_left".into(),
        "]" => "bracket_right".into(),
        "`" => "backquote".into(),
        name if name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic() => format!("key_{}", name.to_ascii_lowercase()),
        name if name.len() == 1 && name.as_bytes()[0].is_ascii_digit() => format!("digit_{name}"),
        name => name.to_owned(),
    };
    let modifiers = [(key.ctrl, "ctrl"), (key.alt, "alt"), (key.shift, "shift"), (keys.modifiers.platform, "super")];
    let unshifted_codepoint = term_keys::single(key.name).map_or(0, u32::from);
    SendToRex::Key(KeyEvent {
        key: name,
        mods: modifiers.into_iter().filter_map(|(held, name)| held.then_some(name)).collect::<Vec<_>>().join("+"),
        consumed_mods: String::new(),
        text: if command { String::new() } else { keys.key_char.unwrap_or_default() },
        unshifted_codepoint,
        composing: false,
        action: if e.is_held { "repeat".into() } else { "press".into() },
    })
}

impl Pane {
    pub(super) fn key_down(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        if olo_kit::agent::invoking() {
            cx.stop_propagation();
            return;
        }
        let k = &event.keystroke;
        let m = &k.modifiers;
        if k.composing {
            return;
        }
        if k.key == "f6" && m.control && m.shift && !m.alt && !m.platform {
            if !event.is_held {
                cx.focus_next(false);
            }
            cx.stop_propagation();
            return;
        }
        if event.is_held && self.command_chord.as_ref() == Some(&k.key) {
            cx.stop_propagation();
            return;
        }
        if !event.is_held {
            self.command_chord = None;
        }
        let command = m.control && olo_kit::right_control_held();
        if !m.alt && (keys::opens_links(m) || (m.control && m.shift)) {
            let handled = match term_keys::Key::of(k).name {
                "c" if self.selected => self.edit("copy", cx),
                "v" => self.edit("paste", cx),
                "a" if command || m.shift || m.platform => self.edit("select-all", cx),
                name @ ("=" | "-" | "0") => {
                    let size = self.look.font_size;
                    self.look.font_size = match name {
                        "=" => (size + 1.0).min(TEXT_SIZES.1),
                        "-" => (size - 1.0).max(TEXT_SIZES.0),
                        _ => TEXT_SIZE,
                    };
                    cx.invalidate();
                    true
                }
                _ => false,
            };
            // With no selection, Control+C always interrupts the program.
            if handled || (k.key != "c" && olo_kit::menu::shortcut_command(cx, k).is_some()) {
                self.command_chord = Some(k.key.clone());
                if handled {
                    cx.stop_propagation();
                }
                return;
            }
        }
        if !(m.control || m.alt || m.platform) && term_keys::bytes(terminal_key(k), Default::default()).is_none() {
            return;
        }
        if self.live() || (m.shift && matches!(k.key.as_str(), "pageup" | "pagedown" | "home" | "end")) {
            self.enqueue(Action::Key(event.clone(), command), cx);
        }
        cx.stop_propagation();
    }

    pub(super) fn edit(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if olo_kit::agent::invoking() {
            return false;
        }
        match command {
            "copy" => self.enqueue(Action::Copy, cx),
            "select-all" => self.enqueue(Action::SelectAll, cx),
            "paste" if self.live() => self.paste(cx),
            _ => return false,
        }
        true
    }

    // Hold later input behind the clipboard read. A slow paste must
    // never arrive after the Return that was meant to follow it.
    fn paste(&mut self, cx: &mut Cx<Self>) {
        self.next_paste = self.next_paste.wrapping_add(1);
        let ticket = self.next_paste;
        let timer = cx.after_do(Duration::from_secs(2), move |this, cx| {
            if this.pending.iter().any(|a| matches!(a, Action::Waiting(id, _) if *id == ticket)) {
                this.clear_input(cx);
                cx.emit(Event::InputError("The clipboard did not answer. Paste the text again.".into()));
            }
        });
        self.enqueue(Action::Waiting(ticket, timer), cx);
        let send = cx.messenger();
        olo_kit::clipboard::paste_item(move |item| {
            send.send(Message::Clipboard(ticket, item.and_then(|item| item.text())));
        });
    }

    pub(super) fn pasted(&mut self, ticket: u64, text: Option<String>, cx: &mut Cx<Self>) {
        let Some(slot) = self.pending.iter_mut().find(|a| matches!(a, Action::Waiting(id, _) if *id == ticket)) else { return };
        let Action::Waiting(_, timer) = *slot else { return };
        cx.cancel(timer);
        if let Some(text) = text.filter(|s| !s.is_empty() && s.len() <= 64 * 1024) {
            *slot = Action::Paste(text);
            self.drain(cx);
        } else {
            self.clear_input(cx);
            cx.emit(Event::InputError("Paste up to 64 KiB of text into the agent terminal.".into()));
        }
    }

    pub(super) fn clear_input(&mut self, cx: &mut Cx<Self>) {
        for action in self.pending.drain(..) {
            if let Action::Waiting(_, timer) = action {
                cx.cancel(timer);
            }
        }
    }

    pub(super) fn enqueue(&mut self, action: Action, cx: &mut Cx<Self>) {
        if self.display.is_none() || olo_kit::agent::invoking() {
            return;
        }
        self.pending.push_back(action);
        if self.pending.len() > 256 {
            self.clear_input(cx);
            cx.emit(Event::InputError("The terminal could not keep up with input. Try again.".into()));
            return;
        }
        self.drain(cx);
    }

    pub(super) fn drain(&mut self, cx: &mut Cx<Self>) {
        if self.pending.is_empty() {
            return;
        }
        let Some(display) = self.display.clone() else { return };
        while !matches!(self.pending.front(), None | Some(Action::Waiting(..))) {
            let Ok(mut term) = display.try_lock() else { return self.retry(cx) };
            let action = self.pending.pop_front().unwrap();
            if matches!(action, Action::Paste(_)) && !term.bracketed_paste_mode() {
                drop(term);
                self.clear_input(cx);
                cx.emit(Event::InputError("This terminal can’t accept that paste.".into()));
                return;
            }
            let local_scroll = matches!(action, Action::Wheel(..) | Action::Scroll(_))
                || matches!(&action, Action::Key(e, _) if e.keystroke.modifiers.shift && matches!(e.keystroke.key.as_str(), "pageup" | "pagedown" | "home" | "end"));
            let bottom = (local_scroll && self.live()).then(|| term.is_viewport_at_bottom());
            let typing = matches!(action, Action::Key(..) | Action::Text(_) | Action::Paste(_));
            let send = self.perform(action, &mut term);
            if typing && send.is_some() {
                if term.has_selection() {
                    let _ = term.clear_selection();
                }
                if !term.is_viewport_at_bottom() {
                    let _ = term.scroll_to_bottom();
                }
            }
            self.selected = term.has_selection();
            let moved = bottom.is_some_and(|at_end| at_end != term.is_viewport_at_bottom());
            drop(term);
            if moved {
                self.stream.viewport_changed();
            }
            self.revision = self.revision.wrapping_add(1);
            cx.invalidate_at_frame();
            let result = match send {
                Some(SendToRex::Bytes(bytes)) => self.stream.input(bytes),
                Some(SendToRex::Return) => self.stream.enter(),
                Some(SendToRex::Key(key)) => self.stream.key(key),
                Some(SendToRex::Paste(text)) => self.stream.paste(text),
                None => continue,
            };
            if let Err(error) = result {
                self.clear_input(cx);
                cx.emit(Event::InputError(error.to_string()));
                return;
            }
        }
    }

    fn perform(&mut self, action: Action, term: &mut GhosttyTerminal) -> Option<SendToRex> {
        match action {
            Action::Key(e, command) => {
                let m = e.keystroke.modifiers;
                if m.shift && !m.control && !m.alt && !m.platform {
                    let rows = term.size().1 as isize;
                    let scroll = match e.keystroke.key.as_str() {
                        "pageup" => Some(term.scroll_delta(-rows)),
                        "pagedown" => Some(term.scroll_delta(rows)),
                        "home" => Some(term.scroll_to_top()),
                        "end" => Some(term.scroll_to_bottom()),
                        _ => None,
                    };
                    if scroll.is_some() {
                        return None;
                    }
                }
                return self.live().then(|| key_input(e, command, term));
            }
            Action::Text(text) => return self.live().then(|| SendToRex::Bytes(text.into_bytes())),
            Action::Paste(text) => return self.live().then_some(SendToRex::Paste(text)),
            Action::Waiting(..) => {}
            Action::Copy => {
                if let Ok(Some(text)) = term.selection_text()
                    && !text.is_empty()
                {
                    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text));
                }
            }
            Action::SelectAll => {
                let _ = term.select_all();
            }
            Action::Scroll(to) => {
                let _ = term.scroll_to_row(to.round().max(0.0) as usize);
            }
            Action::Down(cell, mods, clicks) => {
                self.visual.drag_anchor.set(None);
                if !mods.shift
                    && let Some(bytes) = self.report(term, MouseAction::Press, Some(Button::Left), &mods, cell)
                {
                    let _ = term.clear_selection();
                    return Some(SendToRex::Bytes(bytes));
                }
                match clicks {
                    2 => {
                        let _ = term.select_word_at_viewport(cell.0, cell.1.into());
                    }
                    3.. => {
                        let _ = term.select_line_at_viewport(cell.0, cell.1.into());
                    }
                    _ => {
                        let _ = term.clear_selection();
                        self.visual.drag_anchor.set(Some(cell));
                    }
                }
            }
            Action::Drag(cell, mods) => {
                if let Some(from) = self.visual.drag_anchor.get() {
                    let _ = term.set_viewport_selection((from.0, from.1.into()), (cell.0, cell.1.into()), mods.alt);
                } else if self.held.is_some() && self.visual.reported_at.get() != Some(cell) {
                    return self.report(term, MouseAction::Motion, self.held, &mods, cell).map(SendToRex::Bytes);
                }
            }
            Action::Release(cell, mods) => {
                self.visual.drag_anchor.set(None);
                if self.held.is_some() {
                    let bytes = self.report(term, MouseAction::Release, self.held, &mods, cell);
                    self.held = None;
                    return bytes.map(SendToRex::Bytes);
                }
            }
            Action::Wheel(cell, mods, delta) => {
                let mode = mouse::wheel_goes(self.live() && term.mouse_tracking(), mods.shift, term.active_screen() == ScreenKind::Alternate, term.dec_mode(1007));
                let height = self.metrics.cell.1;
                if mode == Wheel::Scrollback {
                    self.visual.scroll_smooth(delta, height, term);
                } else if self.live() {
                    let lines = self.visual.wheel_lines(delta, height).clamp(-128, 128);
                    if lines == 0 {
                        return None;
                    }
                    if mode == Wheel::Arrows {
                        return Some(SendToRex::Bytes(mouse::arrows(lines > 0, lines.unsigned_abs(), term.dec_mode(1))));
                    }
                    if mode == Wheel::Report {
                        let button = if lines > 0 { Button::Four } else { Button::Five };
                        let bytes = self.report(term, MouseAction::Press, Some(button), &mods, cell)?;
                        return Some(SendToRex::Bytes(bytes.repeat(lines.unsigned_abs() as usize)));
                    }
                }
            }
        }
        None
    }

    fn report(&mut self, term: &GhosttyTerminal, action: MouseAction, button: Option<Button>, mods: &Modifiers, cell: Cell) -> Option<Vec<u8>> {
        if !self.live() {
            return None;
        }
        let bytes = mouse::report(&mut self.mouse, &mut self.held, term, action, button, mouse::key_mods(mods), cell)?;
        self.visual.reported_at.set(Some(cell));
        Some(bytes)
    }

    fn cell(&self, position: Point<Pixels>) -> Cell {
        let (x, y) = self.metrics.cell_at(self.visual.bounds.get(), PADDING, position, self.visual.shift.get());
        (x.min(self.grid.0.saturating_sub(1)), y.min(self.grid.1.saturating_sub(1)))
    }

    pub(super) fn mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        self.focus(cx);
        self.enqueue(Action::Down(self.cell(event.position), event.modifiers, event.click_count), cx);
        cx.stop_propagation();
    }

    pub(super) fn context(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        self.focus(cx);
        let menu = olo_kit::Menu::new("Terminal").item("Copy", "copy").enabled(self.selected).item("Paste", "paste").enabled(self.live()).separator().item("Select All", "select-all");
        let view = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, event.position, move |command, wcx| {
            let command = command.to_owned();
            view.update(wcx, move |this, cx| {
                this.edit(&command, cx);
            });
        });
        cx.stop_propagation();
    }

    pub(super) fn drag(&mut self, event: &MouseMoveEvent, cx: &mut Cx<Self>) {
        if event.pressed_button == Some(MouseButton::Left) {
            self.enqueue(Action::Drag(self.cell(event.position), event.modifiers), cx);
        }
    }

    pub(super) fn release(&mut self, event: &MouseUpEvent, cx: &mut Cx<Self>) {
        if event.button == MouseButton::Left && (self.visual.drag_anchor.get().is_some() || self.held.is_some() || !self.pending.is_empty()) {
            self.enqueue(Action::Release(self.cell(event.position), event.modifiers), cx);
        }
    }

    pub(super) fn wheel(&mut self, event: &ScrollWheelEvent, cx: &mut Cx<Self>) {
        let delta = f32::from(event.delta.pixel_delta(olo_kit::px(self.metrics.cell.1)).y);
        self.enqueue(Action::Wheel(self.cell(event.position), event.modifiers, delta), cx);
        cx.stop_propagation();
    }
}

impl TextInput for Pane {
    fn insert_text(&mut self, text: &str, cx: &mut Cx<Self>) {
        if olo_kit::agent::invoking() {
            return;
        }
        self.unmark_text(cx);
        if self.live() && !text.is_empty() {
            if text.len() > 64 * 1024 {
                cx.emit(Event::InputError("The terminal accepts up to 64 KiB at once.".into()));
                return;
            }
            let action = if text.chars().any(char::is_control) { Action::Paste(text.to_owned()) } else { Action::Text(text.to_owned()) };
            self.enqueue(action, cx);
        }
    }

    fn set_marked_text(&mut self, text: &str, cx: &mut Cx<Self>) {
        if self.live() && !olo_kit::agent::invoking() {
            self.preedit = text.to_owned();
            cx.invalidate();
        }
    }

    fn unmark_text(&mut self, cx: &mut Cx<Self>) {
        if !self.preedit.is_empty() {
            self.preedit.clear();
            cx.invalidate();
        }
    }

    fn delete_marked_text(&mut self, cx: &mut Cx<Self>) {
        self.unmark_text(cx);
    }
}
