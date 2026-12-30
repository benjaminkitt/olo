//! A picture has no input path or terminal state. Turn its runs into the
//! same rows Rex paints and keep any typing until the live screen arrives.
use super::*;
use olo_armada_proto::{
    PtyKey,
    helm_preview::{Appearance, Frame as Picture, Ink},
};
use olo_rex_vt::{CellStyle, CellWide, CursorInfo, CursorStyle, RenderCell, RenderColors, RenderRow, Rgb, RowId, UnderlineStyle};

pub(crate) enum HeldInput {
    Ready(Held),
    OverLimit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Discard {
    Cancelled,
    OverLimit,
}

#[derive(Default)]
pub(crate) struct Held {
    pub pty: String,
    // Keep the host's palette indices while this run awaits its first screen.
    picture: Option<Arc<Picture>>,
    behind: bool,
    started: Option<Instant>,
    pub bytes: Vec<u8>,
    pub keys: Vec<PtyKey>,
    pastes: Vec<std::ops::Range<usize>>,
    discarded: Option<Discard>,
}

impl Held {
    pub(super) fn clear(&mut self) {
        self.bytes.clear();
        self.keys.clear();
        self.pastes.clear();
        self.started = None;
        if self.discarded.is_some() {
            self.discarded = Some(Discard::Cancelled);
        }
    }

    pub(super) fn discard(&mut self) {
        self.clear();
        self.discarded = Some(Discard::Cancelled);
    }

    pub(super) fn paste(&mut self, text: String, now: Instant) {
        let start = self.bytes.len();
        self.push(text.into_bytes(), None, now);
        if self.bytes.len() > start {
            self.pastes.push(start..self.bytes.len());
        }
    }

    // When a whole line reaches Codex in one write, it can treat the
    // final Return as part of the paste. End the paste before that key.
    pub(crate) fn codex_line(&mut self, view: &TerminalView) {
        use olo_agent_screen::{Agent, State, classify, field_empty};
        let [key] = self.keys.as_slice() else { return };
        if key.key != "enter" || key.ctrl || key.shift || key.alt || key.repeat || !self.pastes.is_empty() {
            return;
        }
        let Some(text) = self.bytes.strip_suffix(b"\r") else { return };
        if key.at as usize != text.len() || key.len != 1 || self.bytes.len() + b"\x1b[200~\x1b[201~".len() > 64 * 1024 {
            return;
        }
        let Ok(line) = std::str::from_utf8(text) else { return };
        // A leading ? opens shortcuts. Pasting it would send a literal
        // question mark instead. Leave other composer shortcuts alone too.
        if line.chars().any(char::is_control) || line.trim().is_empty() || line.trim_start().starts_with(['/', '!', '?', '@', '$']) {
            return;
        }
        let drawn = view.drawn.borrow();
        if !drawn.term.bracketed_paste_mode() {
            return;
        }
        let screen = drawn.term.active_bottom_text(u16::MAX, |_| true);
        if classify(Agent::Codex, &screen) == State::Idle && field_empty(Agent::Codex, &screen) {
            self.pastes.push(0..text.len());
        }
    }

    // Both cursor mode and paste brackets belong to the live shell.
    // Keep raw text in between and move each named key with its bytes.
    pub(crate) fn encode(&mut self, view: &mut TerminalView) -> bool {
        let ok = self.encode_for(view);
        if !ok {
            view.pastes.clear();
        }
        ok
    }

    fn encode_for(&mut self, view: &TerminalView) -> bool {
        let drawn = view.drawn.borrow();
        let bracketed = drawn.term.bracketed_paste_mode();
        let modes = view.key_modes();
        let raw = std::mem::take(&mut self.bytes);
        let mut keys = self.keys.iter_mut().peekable();
        let mut start = 0;
        for range in self.pastes.drain(..).chain(std::iter::once(raw.len()..raw.len())) {
            while let Some(key) = keys.next_if(|k| (k.at as usize) < range.start) {
                self.bytes.extend_from_slice(&raw[start..key.at as usize]);
                start = key.at as usize + key.len as usize;
                let k = term_keys::Key { name: &key.key, ctrl: key.ctrl, alt: key.alt, shift: key.shift };
                let Some(bytes) = term_keys::bytes(k, modes) else { return false };
                key.at = self.bytes.len() as u32;
                key.len = bytes.len() as u32;
                self.bytes.extend(bytes);
            }
            self.bytes.extend_from_slice(&raw[start..range.start]);
            if !range.is_empty() {
                let text = std::str::from_utf8(&raw[range.clone()]).unwrap();
                let Ok(bytes) = olo_rex_vt::encode_paste(text, bracketed) else { return false };
                self.bytes.extend(bytes);
            }
            start = range.end;
        }
        self.bytes.len() <= 64 * 1024
    }

    pub(super) fn include_time(&mut self, at: Instant) {
        if self.discarded.is_none() {
            self.started = Some(self.started.map_or(at, |start| start.min(at)));
        }
    }

    pub(super) fn push(&mut self, bytes: Vec<u8>, key: Option<PtyKey>, now: Instant) {
        // Never send the beginning of a command if the rest did not fit.
        if self.discarded.is_some() {
            return;
        }
        if now.saturating_duration_since(*self.started.get_or_insert(now)) >= Duration::from_secs(2) || self.bytes.len() + bytes.len() > 64 * 1024 {
            self.clear();
            self.discarded = Some(Discard::OverLimit);
            return;
        }
        if let Some(mut key) = key {
            key.at += self.bytes.len() as u32;
            self.keys.push(key);
        }
        self.bytes.extend(bytes);
    }
}

impl TerminalView {
    pub(crate) fn end_visit(&mut self) {
        self.pastes.leave();
    }

    pub(crate) fn interrupt_paste(&mut self, cx: &mut Cx<Self>) {
        if self.pastes.waiting() || self.held.as_ref().is_some_and(|h| !h.pastes.is_empty()) {
            self.show_notice(olo_kit::tr!("Paste canceled.").into(), cx);
        }
        self.end_visit();
    }

    /// Whether nothing reads what is typed here now, as the app knows: the run attached has
    /// ended, or a job's terminal has no complete copy here. As that comes, the text asked of
    /// the clipboard for it and the keys queued behind that text are let go, a question about
    /// unlocking it is too, and what was drawn ahead of an echo is taken away: its screen
    /// shows only what its program wrote. True where that changed.
    pub(crate) fn set_nothing_reads(&mut self, nothing: bool, cx: &mut Cx<Self>) -> bool {
        if nothing && !self.nothing_reads {
            self.interrupt_paste(cx);
            self.forget_predictions();
            cx.invalidate();
        }
        std::mem::replace(&mut self.nothing_reads, nothing) != nothing
    }

    pub(crate) fn abandon_attach(&mut self, cx: &mut Cx<Self>) -> bool {
        self.interrupt_paste(cx);
        if self.held.take().is_none() {
            return false;
        }
        self.held_rev = self.held_rev.wrapping_add(1);
        if !self.blank {
            return false;
        }
        self.empty(cx);
        true
    }

    pub(crate) fn hold_input(&mut self, pty: Option<&str>, continuing: bool) {
        if self.held.is_none() {
            if !continuing {
                self.end_visit();
            }
            self.held = Some(Held { pty: pty.unwrap_or_default().to_owned(), discarded: pty.is_none().then_some(Discard::Cancelled), ..Default::default() });
            self.held_rev = self.held_rev.wrapping_add(1);
        }
    }

    pub(crate) fn missing_output(&mut self, run: Option<&str>) {
        if let Some(held) = &mut self.held {
            held.behind = run == Some(held.pty.as_str()) && self.run.as_deref() == run;
        }
    }

    /// A new Ctrl+C cancels the held line, including a paste still on
    /// its way. Keep holding subsequent keys until the copy is whole.
    pub(super) fn interrupt_while_behind(&mut self, key: &PtyKey, cx: &mut Cx<Self>) -> bool {
        let Some(held) = self.held.as_ref().filter(|held| held.behind) else { return false };
        let pty = held.pty.clone();
        self.interrupt_paste(cx);
        self.held = Some(Held { pty: pty.clone(), behind: true, ..Default::default() });
        self.held_rev = self.held_rev.wrapping_add(1);
        cx.emit(TerminalEvent::Interrupt { pty, key: key.clone() });
        true
    }

    pub(crate) fn begin_attach(&mut self, pty: Option<&str>, picture: Option<&Arc<Picture>>, cx: &mut Cx<Self>) {
        self.empty(cx);
        self.hold_input(pty, true);
        if let (Some(pty), Some(picture)) = (pty, picture) {
            self.show_picture(pty, picture, cx);
        }
    }

    pub(crate) fn show_picture(&mut self, pty: &str, picture: &Arc<Picture>, cx: &mut Cx<Self>) {
        let Some(held) = self.held.as_mut().filter(|h| self.blank && h.pty == pty) else { return };
        let theme = themes::resolve_theme(&self.look, &theme::palette());
        let Some(frame) = rows(picture, &theme) else { return };
        held.picture = Some(Arc::clone(picture));
        self.drawn.get_mut().frame = frame;
        self.cols = picture.cols;
        self.rows = picture.rows;
        tracing::debug!(stage = "terminal_preview", cols = self.cols, rows = self.rows);
        cx.invalidate();
    }

    pub(super) fn recolor_picture(&mut self, theme: &TerminalTheme) {
        if self.blank
            && let Some(picture) = self.held.as_ref().and_then(|h| h.picture.as_deref())
            && let Some(frame) = rows(picture, theme)
        {
            self.drawn.get_mut().frame = frame;
        }
    }

    // A busy PTY may have printed many lines since the picture. Only a
    // different run changes the destination. Inspect the deadline here
    // and on input so a quiet pane never needs a timer. While an attach
    // asked again by itself is `waiting` (a change after the snapshot is
    // missing, so there is no `pty` yet to type into), what was typed
    // stays held for the same run, its deadline from its first key.
    pub(crate) fn finish_picture(&mut self, dos: &[crate::term_sync::Do], pty: Option<&str>, waiting: bool, cx: &mut Cx<Self>) -> Option<HeldInput> {
        let loaded = matches!(dos.first(), Some(crate::term_sync::Do::Load { .. }));
        if waiting && (!loaded || pty.is_none()) {
            return None;
        }
        let allowed = self.may_send(Sent::Typed);
        let held = self.held.take()?;
        self.held_rev = self.held_rev.wrapping_add(1);
        if !loaded {
            if !held.pastes.is_empty() || self.pastes.waiting() {
                self.show_notice(olo_kit::tr!("Paste canceled.").into(), cx);
            }
            if self.blank {
                self.empty(cx);
            } else {
                self.pastes.leave();
            }
            return None;
        }
        if pty != Some(&held.pty) {
            self.pastes.leave();
            return None;
        }
        let expired = held.started.is_some_and(|start| self.redraw_now().saturating_duration_since(start) >= Duration::from_secs(2));
        if held.discarded.is_some() || expired {
            self.pastes.clear();
            return (allowed && (expired || held.discarded == Some(Discard::OverLimit))).then_some(HeldInput::OverLimit);
        }
        (allowed && !held.bytes.is_empty()).then_some(HeldInput::Ready(held))
    }
}

pub(crate) fn rgb([r, g, b]: [u8; 3]) -> Rgb {
    Rgb::new(r, g, b)
}

/// What the picture says of its program's own colours. None from an older host, which can't
/// tell them from the palette's or the last client's ([`Appearance::own_colors`]).
pub(crate) fn own(picture: &Picture) -> Option<&Appearance> {
    picture.layout.as_ref()?.appearance.as_ref().filter(|a| a.own_colors)
}

/// The default letters, the ground and the cursor's colour (none: the letters') of a picture
/// drawn in `theme`: what its program set of its own, else the theme's.
pub(crate) fn defaults(picture: &Picture, theme: &TerminalTheme) -> (Rgb, Rgb, Option<Rgb>) {
    let own = own(picture);
    let letters = own.and_then(|a| a.foreground).map_or(theme.foreground, rgb);
    let ground = own.and_then(|a| a.background).map_or(theme.background, rgb);
    (letters, ground, own.and_then(|a| a.cursor).map(rgb).or(theme.cursor))
}

/// A run's letters, ground and underline: by their indices in `palette`, else as the host
/// drew them. None: the terminal's default (an underline's: the letters' colour).
///
/// An older host (`own` false) gives letters an index even where the program changed that
/// entry, and gives their ground none. Letters with an index on such a ground stay as the
/// host drew them, since the viewer's own entry could be the same colour as the ground.
/// (Default letters there are the viewer's default, as in the live terminal.)
pub(crate) fn run_colors(ink: &Ink, palette: &[Rgb; 256], own: bool) -> [Option<Rgb>; 3] {
    let indexed = own || ink.bg.is_none();
    let shown = |index: Option<u8>, drawn: Option<[u8; 3]>| index.filter(|_| indexed).map(|i| palette[usize::from(i)]).or(drawn.map(rgb));
    [shown(ink.palette, ink.fg), shown(ink.bg_palette, ink.bg), shown(ink.underline_palette, ink.underline_color)]
}

pub(crate) fn underline_of(ink: &Ink) -> UnderlineStyle {
    match ink.underline {
        Some(2) => UnderlineStyle::Double,
        Some(3) => UnderlineStyle::Curly,
        Some(4) => UnderlineStyle::Dotted,
        Some(5) => UnderlineStyle::Dashed,
        _ if ink.marks & Ink::UNDERLINE != 0 => UnderlineStyle::Single,
        _ => UnderlineStyle::None,
    }
}

fn rows(picture: &Picture, theme: &TerminalTheme) -> Option<Frame> {
    let layout = picture.layout.as_ref()?;
    let appearance = layout.appearance.as_ref()?;
    let own = own(picture).is_some();
    let (foreground, background, cursor) = defaults(picture, theme);
    let colors = RenderColors { background, foreground, cursor, palette: theme.palette_256() };
    let cursor = CursorInfo {
        viewport_pos: layout.cursor,
        visible: layout.cursor.is_some(),
        wide_tail: appearance.wide,
        blinking: appearance.blinking,
        password_input: appearance.password,
        style: match appearance.shape {
            1 => CursorStyle::Bar,
            2 => CursorStyle::Block,
            3 => CursorStyle::Underline,
            4 => CursorStyle::BlockHollow,
            _ => return None,
        },
    };
    let blank = RenderCell {
        codepoint: 0, grapheme: String::new(), wide: CellWide::Narrow, fg: None, bg: None, style: CellStyle::default(), hyperlink: false,
    };
    let mut previous = false;
    let palette = colors.palette;
    let rows = picture.changed.iter().map(|row| {
        let mut cells = vec![blank.clone(); usize::from(picture.cols)];
        for run in &row.runs {
            let ink = run.ink;
            let has = |flag| ink.marks & flag != 0;
            let [fg, bg, underline_color] = run_colors(&ink, &palette, own);
            let style = CellStyle {
                bold: has(Ink::BOLD), italic: has(Ink::ITALIC), faint: has(Ink::FAINT), inverse: has(Ink::INVERSE),
                strikethrough: has(Ink::STRIKE), overline: has(Ink::OVERLINE),
                underline: underline_of(&ink),
                underline_color,
                fg_palette_index: ink.palette,
                bg_palette_index: ink.bg_palette,
                underline_palette_index: ink.underline_palette,
                ..Default::default()
            };
            let start = usize::from(run.x);
            let cell = RenderCell { style, fg, bg, ..blank.clone() };
            if run.text.is_ascii() {
                for (x, byte) in run.text.bytes().enumerate() {
                    cells[start + x] = RenderCell { codepoint: byte.into(), ..cell.clone() };
                }
            } else {
                let first = run.text.chars().next().unwrap();
                let grapheme = if run.text.len() == first.len_utf8() { String::new() } else { run.text.clone() };
                let wide = if run.width == 2 {
                    cells[start + 1] = RenderCell { wide: CellWide::SpacerTail, ..cell.clone() };
                    CellWide::Wide
                } else { CellWide::Narrow };
                cells[start] = RenderCell { codepoint: first as u32, grapheme, wide, ..cell };
            }
        }
        let wrap = layout.wrapped.binary_search_by_key(&row.y, |&(y, _)| y).is_ok();
        RenderRow {
            id: RowId([u64::from(row.y) + 1, 1]), viewport_y: i32::from(row.y), dirty: true, wrap,
            wrap_continuation: std::mem::replace(&mut previous, wrap), selection: None, cells, raw: Default::default(),
        }
    });
    Some(Frame::from_rows((colors, cursor), rows))
}
