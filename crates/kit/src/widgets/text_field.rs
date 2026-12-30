//! A text field, one line or several (`multiline`, wrapped to its width:
//! a chat's message): typing (with input methods), the caret and the
//! selection by keyboard and pointer, words, the clipboard and undo, and
//! an edit menu on the right button. No frame of its own: the caller
//! draws the well around it (a `style::sunken`, DeskCalc's display), so
//! it fits any of them. The caret is a line wide (a device pixel at 1×
//! and 1.5×), on device pixels, and blinks only while the field has the
//! keyboard in an active window. Agents read it as a `TextInput` with
//! its text.

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    time::Duration,
};

use olo_interface::{
    Bounds, Child, ClipboardItem, ContentMask, CursorStyle, Cx, Element, Hsla, InteractiveElement as _, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter,
    ParentElement as _, Pixels, ShapedLine, SharedString, Styled as _, TextInput, TextRun, TimerId, UnderlineStyle, View, WrappedLine, clipboard, div, point, px, size,
};
use olo_protocol::screen_fill::SecretText;
use unicode_segmentation::UnicodeSegmentation as _;

use crate::{style, theme};

/// A key as the field's table names it: "ctrl-shift-left" (the command
/// key reaches apps as Ctrl). In a terminal app the command key's
/// chords come with a Shift of app_server's: for the clipboard's keys,
/// Select All's and undoing, it is left out, and the key in small
/// letters (`keys::own_shift`), so ⌘V is "ctrl-v" in Rex's and Terminal's
/// fields as in any other.
fn chord(e: &KeyDownEvent) -> String {
    let m = &e.keystroke.modifiers;
    let shift = crate::keys::own_shift(&e.keystroke);
    let mut out = String::new();
    for (on, name) in [(m.control, "ctrl-"), (m.alt, "alt-"), (shift, "shift-")] {
        if on {
            out.push_str(name);
        }
    }
    if m.shift && !shift {
        out.push_str(&e.keystroke.key.to_ascii_lowercase());
    } else {
        out.push_str(&e.keystroke.key);
    }
    out
}

/// What happened to a field.
#[derive(Clone, Debug)]
pub enum TextFieldEvent {
    /// Its text changed (typed, pasted, cut, undone).
    Changed,
    /// Text typed into it (not pasted): the characters.
    Typed(SharedString),
    /// Return pressed in it.
    Entered,
}

enum Edit {
    Typing,
    Command,
    /// The owner made the edit and needs no change notification.
    Silent,
}

/// The input method discarded its marked text.
pub struct CompositionCancelled;

/// Paste was asked of a field that leaves it to its owner ([`TextField::owner_pastes`]).
pub struct PasteAsked;

/// The proposed edit exceeded the field's UTF-8 byte limit. Its text,
/// selection and history are unchanged.
pub struct ByteLimitExceeded;

/// Which side the text keeps to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// How long the caret shows and hides.
const BLINK: Duration = Duration::from_millis(530);
/// How long it blinks after the last keystroke or click; then it stays,
/// and a window left with a field that has the keyboard draws nothing
/// (GTK's `gtk-cursor-blink-timeout` is the same 10 seconds).
const BLINK_FOR: Duration = Duration::from_secs(10);
/// How many steps undo keeps.
const UNDO: usize = 100;

/// The field survives a language change. Keep the literal key even if
/// its translation is identical to a name supplied by the app.
#[derive(Default)]
struct FieldWord {
    source: SharedString,
    translated: Cell<Option<(&'static crate::words::Language, &'static str)>>,
}

impl FieldWord {
    fn set(&mut self, text: SharedString) -> bool {
        if self.source == text && self.source.as_static().is_some() == text.as_static().is_some() {
            // A parent can set the same key after changing the language.
            // Refresh the child if its hint or accessible name changed.
            return self.translated.get().is_some_and(|(_, shown)| self.translation() != Some(shown));
        }
        self.source = text;
        self.translated.set(None);
        true
    }

    fn set_hint(&mut self, hint: SharedString) -> bool {
        if hint.as_static().is_none() {
            crate::words::unasked(&hint);
        }
        self.set(hint)
    }

    fn translation(&self) -> Option<&'static str> {
        let key = self.source.as_static()?;
        if let Some((lang, text)) = self.translated.get()
            && std::ptr::eq(lang, crate::words::current())
        {
            return Some(text);
        }
        let (lang, [text]) = crate::words::tr_together([key]);
        self.translated.set(Some((lang, text)));
        Some(text)
    }

    fn shown(&self) -> SharedString {
        self.translation().map(SharedString::new_static).unwrap_or_else(|| self.source.clone())
    }

    fn shown_if_set(&self) -> Option<SharedString> {
        (!self.source.is_empty()).then(|| self.shown())
    }
}

impl AsRef<str> for FieldWord {
    fn as_ref(&self) -> &str {
        match self.translation() {
            Some(text) => text,
            None => self.source.as_str(),
        }
    }
}

pub struct TextField {
    /// Inactive windows keep the field and its scroll position.
    focused: Cell<bool>,
    /// Only the active window shows the caret and strong selection.
    show_focus: bool,
    text: Text,
    /// A secret being cut, until the display has said whether it took it.
    cutting: Option<Cutting>,
    cuts: u64,
    selected: Range<usize>,
    /// The selection grows from its end, back towards its start.
    reversed: bool,
    /// What an input method is composing.
    marked: Option<Range<usize>>,
    /// Only the selection displaced by the composition. It can contain
    /// a password, so erase it on commit, cancellation or field teardown.
    before_marked: Option<SecretText>,
    font_size: f32,
    /// Its face, if not the UI's (a PDF form's text).
    font: Option<olo_interface::Font>,
    /// The most characters it takes (a PDF field's limit).
    max_len: Option<usize>,
    byte_limit: Option<usize>,
    /// Takes no control characters: a tab becomes a space, the rest
    /// are left out ([`TextField::no_controls`]).
    no_controls: bool,
    color: Option<Hsla>,
    align: Align,
    name: FieldWord,
    unlabelled: bool,
    may_shorten: bool,
    path: bool,
    /// Byte offsets in the original name on either side of the ellipsis.
    path_gap: Cell<Option<PathGap>>,
    undo: Vec<(String, Range<usize>)>,
    redo: Vec<(String, Range<usize>)>,
    /// A run of typing (when, and where it got to): one undo step, as the
    /// kit's runs are (`undo::History::done_merging`).
    typed: Option<(std::time::Instant, usize)>,
    replace_next_typed: Option<fn(char) -> bool>,
    /// The line as last drawn, and where (its left, the line's top and
    /// height): what the pointer and the keys are worked out from.
    line: RefCell<Option<ShapedLine>>,
    drawn: Cell<Option<Bounds<Pixels>>>,
    selecting: bool,
    caret_on: bool,
    /// The caret's blinking: its timer, and how long it has blinked.
    blink: Option<(TimerId, Duration)>,
    /// Shown as bullets, never copied (a password).
    password: bool,
    /// A secret, shown or not ([`TextField::secret`]).
    secret: bool,
    private_input: bool,
    /// How often its text was written ([`TextField::written`]), and how often
    /// it was cleared as a secret (a paste asked for before isn't taken).
    written: u64,
    cleared: u64,
    /// Shown dim while it's empty ("Password").
    hint: FieldWord,
    compact_hint: FieldWord,
    /// Can't be typed in now (a password while PAM checks the last).
    enabled: bool,
    /// Its text's colours, from its text (a search's filters).
    colors: Option<Colors>,
    /// Several lines, wrapped to its width; Return sends (`Entered`)
    /// when `enter_sends`, ⇧Return makes a new line.
    multiline: bool,
    enter_sends: bool,
    keeps_enter: bool,
    /// When true on a multi-line field, plain Up and Down propagate when the
    /// field is empty (so a message bar can step into its history on Up).
    pass_empty_up_down: bool,
    /// The window handles Paste for this field.
    window_handles_paste: bool,
    /// The view that owns this field pastes into it.
    owner_pastes: bool,
    /// A multi-line field's paragraphs as drawn, the line height, and how
    /// far its text is scrolled up (it keeps the caret in view).
    paragraphs: RefCell<Vec<WrappedLine>>,
    line_height: Cell<Pixels>,
    scroll: Cell<Pixels>,
    /// How far a one-line field's text is scrolled sideways (to keep the
    /// caret in view while it's edited).
    scroll_x: Cell<Pixels>,
    /// Up and down keep to this column.
    goal_x: Option<Pixels>,
    /// The scroll view it's in, for a multi-line field as tall as all its
    /// lines there (`scrolled_by`); its width as last laid out (what they
    /// wrap to); and that its caret's line is to be brought into sight.
    scroller: Option<olo_interface::ScrollHandle>,
    laid_width: Cell<Option<Pixels>>,
    reveal: Cell<bool>,
    /// Where its top was last laid out, in the window (what's above it
    /// in the scroll view counts when its caret's line is revealed).
    laid_top: Cell<Option<Pixels>>,
}

/// Colours for parts of a field's text (byte ranges, in order), in the
/// palette given; the rest in its colour.
pub type Colors = std::rc::Rc<dyn Fn(&str, &olo_theme::Palette) -> Vec<(Range<usize>, Hsla)>>;

/// What a password field shows for each character.
const BULLET: char = '•';

/// A field's text, and how often it may have changed: what was asked of one
/// text isn't done to the next.
#[derive(Default)]
struct Text {
    text: String,
    changes: u64,
}

impl Drop for TextField {
    fn drop(&mut self) {
        if self.private_input {
            drop(SecretText(std::mem::take(&mut self.text.text)));
        }
    }
}

impl std::ops::Deref for Text {
    type Target = String;
    fn deref(&self) -> &String {
        &self.text
    }
}

impl std::ops::DerefMut for Text {
    fn deref_mut(&mut self) -> &mut String {
        self.changes += 1;
        &mut self.text
    }
}

/// A secret on its way to the clipboard, to go from the field once it is
/// there, unless the text has changed by then ([`Text::changes`]).
struct Cutting {
    number: u64,
    range: Range<usize>,
    changes: u64,
}

/// What a field is told besides what's typed into it.
pub enum FieldMessage {
    /// The clipboard's text, read: put in, unless the field was `cleared`
    /// since it was asked for (as a secret, by its count then).
    Pasted { text: String, cleared: u64 },
    /// Whether the clipboard has the secret of this cut ([`Cutting`]).
    Cut { number: u64, taken: bool },
    /// The caret's blink.
    Blink,
}

impl Drop for FieldMessage {
    fn drop(&mut self) {
        // A paste can arrive after the field or the window has closed.
        if let Self::Pasted { text, .. } = self {
            drop(SecretText(std::mem::take(text)));
        }
    }
}

impl Default for TextField {
    fn default() -> Self {
        Self::new()
    }
}

impl TextField {
    pub fn new() -> TextField {
        TextField {
            focused: Cell::new(false),
            show_focus: false,
            text: Text::default(),
            cutting: None,
            cuts: 0,
            selected: 0..0,
            reversed: false,
            marked: None,
            before_marked: None,
            font_size: style::PLAIN_SIZE,
            font: None,
            max_len: None,
            byte_limit: None,
            no_controls: false,
            color: None,
            align: Align::Left,
            name: FieldWord::default(),
            unlabelled: false,
            may_shorten: false,
            path: false,
            path_gap: Cell::new(None),
            undo: Vec::new(),
            typed: None,
            replace_next_typed: None,
            redo: Vec::new(),
            line: RefCell::new(None),
            drawn: Cell::new(None),
            selecting: false,
            caret_on: true,
            blink: None,
            password: false,
            secret: false,
            private_input: false,
            written: 0,
            cleared: 0,
            enabled: true,
            hint: FieldWord::default(),
            compact_hint: FieldWord::default(),
            colors: None,
            multiline: false,
            enter_sends: false,
            keeps_enter: false,
            pass_empty_up_down: false,
            window_handles_paste: false,
            owner_pastes: false,
            paragraphs: RefCell::new(Vec::new()),
            line_height: Cell::new(px(style::PLAIN_SIZE * style::LINE_HEIGHT)),
            scroll: Cell::new(px(0.0)),
            scroll_x: Cell::new(px(0.0)),
            goal_x: None,
            scroller: None,
            laid_width: Cell::new(None),
            reveal: Cell::new(false),
            laid_top: Cell::new(None),
        }
    }

    /// Let a long value shorten with an ellipsis while the field is idle.
    /// Use this for values such as paths that can be wider than the field.
    pub fn may_shorten(mut self) -> Self {
        self.may_shorten = true;
        self
    }

    /// Keep the beginning, end and extension of a long file name visible
    /// while idle. Editing, copying and the agent tree use the full text.
    pub fn path(mut self) -> Self {
        self.path = true;
        self
    }

    /// A change of presentation keeps the text, selection and composition.
    pub fn set_path(&mut self, path: bool, cx: &mut Cx<Self>) {
        if self.path != path {
            self.path = path;
            cx.notify();
        }
    }

    /// Several lines, wrapped to its width; Return sends (`Entered`)
    /// when `enter_sends`, else makes a new line (⇧Return always does).
    pub fn multiline(mut self, enter_sends: bool) -> Self {
        self.multiline = true;
        self.enter_sends = enter_sends;
        self
    }

    /// A multi-line field in a scroll view (`ScrollView::new(handle)`):
    /// as tall as all its lines wrapped to its width, the view scrolling
    /// it (the wheel, the touchpad, its bar), and its caret's line
    /// brought into sight as it's edited or moved, never as the person
    /// scrolls away from it (Ben, 2026-11-18: an event's notes "needs a
    /// scrollbar and to be scrollable"; a field in a box of its own size
    /// kept its caret in sight, but nothing else of it could be seen).
    pub fn scrolled_by(mut self, handle: &olo_interface::ScrollHandle) -> Self {
        self.scroller = Some(handle.clone());
        self
    }

    /// Return is its own (`Entered`), even in a window with a default
    /// button, which otherwise takes it (a first password field whose
    /// Return goes on to the second).
    pub fn keeps_enter(mut self) -> Self {
        self.keeps_enter = true;
        self
    }

    /// Let this field take Return even when the window has a default
    /// button. Pass false to let the default button take it again.
    pub fn set_keeps_enter(&mut self, on: bool) {
        self.keeps_enter = on;
    }

    /// On a multi-line field, let plain Up and Down propagate to ancestors
    /// when the field is empty (for a message bar's history recall); off by
    /// default so empty multi-line fields in other apps never trigger ancestor
    /// list or page shortcuts.
    pub fn pass_empty_up_down(mut self) -> Self {
        self.pass_empty_up_down = true;
        self
    }

    /// Send Paste to the window from both the keyboard and the field's
    /// menu. The window chooses how to handle text and attachments.
    pub fn window_handles_paste(mut self) -> Self {
        self.window_handles_paste = true;
        self
    }

    /// Kept for existing callers. Every single-line field now drops
    /// line breaks at the ends of pasted text.
    pub fn trim_pasted_line_endings(self) -> Self {
        self
    }

    /// Emit [`PasteAsked`] for Paste from the keyboard, the field's menu and
    /// [`Self::paste_from_clipboard`], and read nothing here. The owner reads the clipboard
    /// and puts the text in with [`Self::insert`]: for a field whose text can be for somebody
    /// else by the time the other program has given it.
    pub fn owner_pastes(mut self) -> Self {
        self.owner_pastes = true;
        self
    }

    /// A multi-line field's line height at `font_size` on this window:
    /// whole device pixels, so every line's baseline is on one.
    pub fn line_height_for(scale: f32, font_size: f32) -> Pixels {
        let s = scale;
        px((font_size * style::LINE_HEIGHT * s).round() / s)
    }

    /// How many lines its text takes wrapped to `width` (a multi-line
    /// field's owner sizes it by this); empty, its hint's.
    pub fn rows_at(&self, width: Pixels) -> usize {
        if self.text.is_empty() {
            return self.hint_rows(width);
        }
        let text: SharedString = self.shown().into();
        let runs = self.wrapped_runs(&text);
        olo_interface::thread_text_system().shape_text(text, px(self.font_size), &runs, Some(width), None).map_or(1, |lines| lines.iter().map(|l| l.wrap_boundaries().len() + 1).sum::<usize>().max(1))
    }

    /// What it shows, dim, while it's empty.
    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint.set_hint(hint.into());
        self
    }

    /// In a single-line field, show this shorter hint if the full hint
    /// would be cut off. Leave the field blank if neither fits.
    pub fn compact_hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.compact_hint.set_hint(hint.into());
        self
    }

    /// Change the hint and clear any compact alternative.
    pub fn set_hint(&mut self, hint: impl Into<SharedString>, cx: &mut Cx<Self>) {
        self.set_hints(hint, SharedString::default(), cx);
    }

    /// Update both hints together. An empty compact hint restores the
    /// normal single hint. The text and selection stay put.
    pub fn set_hints(&mut self, hint: impl Into<SharedString>, compact: impl Into<SharedString>, cx: &mut Cx<Self>) {
        let changed = self.hint.set_hint(hint.into());
        let compact_changed = self.compact_hint.set_hint(compact.into());
        if changed || compact_changed {
            cx.notify();
        }
    }

    /// Shows bullets for its characters and never copies them.
    pub fn password(mut self, on: bool) -> Self {
        self.password = on;
        self
    }

    /// Its text stays private while the person has it shown
    /// ([`password`](Self::password) off). Agents read a password field
    /// without a value either way. No tip, review record or cache of
    /// laid-out text retains it. The
    /// input method gets none of it either way, and is told it is a
    /// password; what is copied or cut from it is a secret on the
    /// clipboard ([`crate::copy::secret_for_chosen_time`]). (For a field of
    /// one line.)
    pub fn secret(mut self, on: bool) -> Self {
        self.secret = on || self.private_input;
        self
    }

    /// Keep even visible text such as a vault entry name out of the
    /// clipboard, undo history, input method context and agent tree.
    /// Add `password(true)` to show bullets in place of the text.
    pub fn private_input(mut self) -> Self {
        self.private_input = true;
        self.secret(true)
    }

    /// Bullets or the text (PAM asks a password, or a name to echo).
    pub fn set_password(&mut self, on: bool, cx: &mut Cx<Self>) {
        if self.password != on {
            self.password = on;
            if on {
                // (The input method had what was shown, and would keep it
                // until the caret next moved.)
                if cx.is_focused() {
                    cx.set_ime_surrounding_text(None);
                }
            }
            cx.notify();
        }
    }

    /// Whether it takes typing and the keyboard (drawn dim when not).
    /// Not: out of the tab order, no pointer or keys, and agents read it
    /// as disabled (`body`); the keyboard leaves it if it had it.
    pub fn set_enabled(&mut self, on: bool, cx: &mut Cx<Self>) {
        if self.enabled != on {
            self.enabled = on;
            if !on && cx.is_focused() {
                cx.blur();
            }
            cx.notify();
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Goes up each time its text is written, also by an input method, whose
    /// composition no `Changed` tells of. While it is the same, so is the
    /// text.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Forgets the text, leaving no copy in freed memory (a password,
    /// once used): no undo of it either. A paste still on its way is dropped.
    pub fn clear_secret(&mut self, cx: &mut Cx<Self>) {
        self.written += 1;
        self.cleared += 1;
        drop(SecretText(std::mem::take(&mut *self.text)));
        for (text, _) in self.undo.drain(..).chain(self.redo.drain(..)) {
            drop(SecretText(text));
        }
        self.selected = 0..0;
        self.marked = None;
        self.before_marked = None;
        cx.notify();
    }

    /// What it shows: its text, or a bullet for each character.
    fn shown(&self) -> String {
        if self.password { std::iter::repeat_n(BULLET, self.text.chars().count()).collect() } else { self.text.clone() }
    }

    /// Where byte `i` of the text is in what's shown.
    fn to_shown(&self, i: usize) -> usize {
        if self.password { self.text[..i.min(self.text.len())].chars().count() * BULLET.len_utf8() } else { i }
    }

    /// Byte `i` of what's shown, in the text.
    fn from_shown(&self, i: usize) -> usize {
        if self.password {
            self.text.char_indices().nth(i / BULLET.len_utf8()).map_or(self.text.len(), |(b, _)| b)
        } else {
            // The line used for hit testing can still show the old text.
            self.text.floor_char_boundary(i)
        }
    }

    pub fn font_size(mut self, size: f32) -> Self {
        self.font_size = size;
        self
    }

    /// Its text in `font` (else the UI's face).
    pub fn font(mut self, font: olo_interface::Font) -> Self {
        self.font = Some(font);
        self
    }

    /// Change the face and point size without replacing the text,
    /// selection or undo history. None restores the UI font.
    pub fn set_font(&mut self, font: Option<olo_interface::Font>, size: f32, cx: &mut Cx<Self>) {
        if self.font != font || self.font_size != size {
            self.font = font;
            self.font_size = size;
            self.line.get_mut().take();
            self.drawn.set(None);
            self.paragraphs.get_mut().clear();
            self.line_height.set(Self::line_height_for(cx.scale_factor(), size));
            self.goal_x = None;
            self.reveal.set(true);
            cx.notify();
        }
    }

    /// Takes at most `n` characters.
    pub fn max_len(mut self, n: usize) -> Self {
        self.max_len = Some(n);
        self
    }

    /// Reject the entire edit if the result would exceed this many
    /// UTF-8 bytes. Subscribe to [`ByteLimitExceeded`] to explain the
    /// limit. The owner can still load an existing value with `set_text`.
    pub fn set_byte_limit(&mut self, limit: Option<usize>) {
        self.byte_limit = limit;
    }

    /// Takes no control characters, typed, pasted or put in by an input
    /// method: a tab becomes a space and the others are left out (a line
    /// break is already a space in one line). For text kept where a
    /// control character would break it or cost more than it says.
    pub fn no_controls(mut self) -> Self {
        self.no_controls = true;
        self
    }

    fn face(&self) -> olo_interface::Font {
        self.font.clone().unwrap_or_else(|| style::ui_font(olo_interface::FontWeight::NORMAL))
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub fn align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }

    /// What agents call it.
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name.set(name.into());
        self
    }

    /// Change the name that screen readers and agents use.
    pub fn set_name(&mut self, name: impl Into<SharedString>, cx: &mut Cx<Self>) {
        if self.name.set(name.into()) {
            cx.notify();
        }
    }

    /// Omit the field from the agent tree when its owner hides the whole control.
    pub fn set_unlabelled(&mut self, on: bool, cx: &mut Cx<Self>) {
        if self.unlabelled != on {
            self.unlabelled = on;
            cx.notify();
        }
    }

    /// Its text to begin with (the caret after it).
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.assign(text.into());
        self.selected = self.text.len()..self.text.len();
        self
    }

    fn assign(&mut self, text: String) {
        let previous = std::mem::replace(&mut *self.text, text);
        if self.private_input {
            drop(SecretText(previous));
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replaces the text (from the app: no undo step), the caret at the
    /// end.
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Cx<Self>) {
        let text = text.into();
        if text != *self.text {
            self.replace_next_typed = None;
            self.written += 1;
            self.assign(text);
            self.marked = None;
            self.before_marked = None;
        } else if self.private_input {
            drop(SecretText(text));
        }
        self.move_to(self.text.len(), cx);
        cx.notify();
    }

    /// Whether its text is drawn as bullets.
    pub fn is_password(&self) -> bool {
        self.password
    }

    /// Replaces all the text as an undo step (the app's own edit of it: a
    /// calculator's key, Clear), the caret at the end.
    pub fn replace_all(&mut self, text: &str, cx: &mut Cx<Self>) {
        if text != *self.text {
            self.replace(0..self.text.len(), text, cx);
        }
    }

    /// Record an edit the owner has already made, such as a calculator
    /// result. Undo and Redo report changes as usual. The replacement
    /// itself sends no event back to the owner.
    pub fn set_text_undoable(&mut self, text: &str, cx: &mut Cx<Self>) {
        if text != *self.text && !self.password && !self.secret && !self.is_composing() {
            self.replace_range(0..self.text.len(), text, Edit::Silent, cx);
        }
    }

    /// When the next keystroke starts with a matching character, type
    /// over the whole line as one edit. A calculator uses this for a
    /// digit after a result. Pasting still replaces only the selection.
    pub fn replace_next_typed(&mut self, test: Option<fn(char) -> bool>) {
        self.replace_next_typed = test;
    }

    fn typing_range(&mut self, range: Range<usize>, text: &str) -> Range<usize> {
        if !self.password && !self.secret && self.replace_next_typed.take().is_some_and(|test| text.starts_with(test)) { 0..self.text.len() } else { range }
    }

    /// Undo cancels a composition before it touches earlier edits.
    /// Redo waits for the composition to end.
    pub fn can_undo(&self) -> bool {
        self.marked.is_some() || !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        self.marked.is_none() && !self.redo.is_empty()
    }

    pub fn undo_step(&mut self, cx: &mut Cx<Self>) {
        self.undo(cx);
    }

    pub fn redo_step(&mut self, cx: &mut Cx<Self>) {
        self.redo(cx);
    }

    /// The caret to the end.
    pub fn caret_to_end(&mut self, cx: &mut Cx<Self>) {
        self.move_to(self.text.len(), cx);
    }

    /// Whether the field has the keyboard. During a focus change, its
    /// owner can ask `Child::is_focused` directly.
    pub fn is_focused(&self) -> bool {
        self.focused.get()
    }

    /// Wait for the input method to finish before replacing this field.
    pub fn is_composing(&self) -> bool {
        self.marked.is_some()
    }

    /// The pointer is extending the selection in this field.
    pub fn is_dragging(&self) -> bool {
        self.selecting
    }

    /// A release went to another window. Keep the current selection.
    pub fn cancel_drag(&mut self) {
        self.selecting = false;
    }

    /// The selection (bytes; empty: the caret).
    pub fn selection(&self) -> Range<usize> {
        self.selected.clone()
    }

    /// Selects `range` (bytes, on characters' boundaries).
    pub fn set_selection(&mut self, range: Range<usize>, cx: &mut Cx<Self>) {
        let len = self.text.len();
        self.selected = range.start.min(len)..range.end.min(len);
        self.reversed = false;
        self.show_caret(cx);
        cx.notify();
    }

    /// Selects all its text (Find: what was looked for, to type over).
    pub fn select_all_text(&mut self, cx: &mut Cx<Self>) {
        self.set_selection(0..self.text.len(), cx);
    }

    /// Colours parts of its text ([`Colors`]; None: all in its colour).
    pub fn set_colors(&mut self, colors: Option<Colors>, cx: &mut Cx<Self>) {
        self.colors = colors;
        cx.notify();
    }

    /// The parts of its text drawn in colours of their own ([`Self::set_colors`]).
    #[cfg(test)]
    pub(crate) fn coloured(&self) -> Vec<Range<usize>> {
        self.colors.as_ref().map_or_else(Vec::new, |f| f(&self.text, &theme::palette()).into_iter().map(|(range, _)| range).collect())
    }

    fn caret(&self) -> usize {
        if self.reversed { self.selected.start } else { self.selected.end }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Cx<Self>) {
        self.selected = offset..offset;
        self.reversed = false;
        self.goal_x = None;
        self.show_caret(cx);
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Cx<Self>) {
        self.goal_x = None;
        if self.reversed {
            self.selected.start = offset;
        } else {
            self.selected.end = offset;
        }
        if self.selected.end < self.selected.start {
            self.reversed = !self.reversed;
            self.selected = self.selected.end..self.selected.start;
        }
        self.show_caret(cx);
        cx.notify();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.text.grapheme_indices(true).rev().find_map(|(i, _)| (i < offset).then_some(i)).unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.text.grapheme_indices(true).find_map(|(i, _)| (i > offset).then_some(i)).unwrap_or(self.text.len())
    }

    fn previous_word(&self, offset: usize) -> usize {
        self.text.unicode_word_indices().rev().find_map(|(i, _)| (i < offset).then_some(i)).unwrap_or(0)
    }

    fn next_word(&self, offset: usize) -> usize {
        self.text.unicode_word_indices().find_map(|(i, w)| (i + w.len() > offset).then_some(i + w.len())).unwrap_or(self.text.len())
    }

    /// Replaces `range` with `new`, as an undo step, the caret after it.
    fn replace(&mut self, range: Range<usize>, new: &str, cx: &mut Cx<Self>) -> bool {
        self.replace_range(range, new, Edit::Command, cx)
    }

    fn replace_range(&mut self, range: Range<usize>, new: &str, edit: Edit, cx: &mut Cx<Self>) -> bool {
        if !self.enabled {
            return false;
        }
        let cleaned;
        let new = if self.no_controls && new.chars().any(char::is_control) {
            cleaned = new.chars().filter_map(|c| if c == '\t' { Some(' ') } else { (!c.is_control()).then_some(c) }).collect::<String>();
            cleaned.as_str()
        } else {
            new
        };
        if self.byte_limit.is_some_and(|limit| self.text.len() - range.len() + new.len() > limit) {
            cx.emit(ByteLimitExceeded);
            return false;
        }
        // Past the character limit, what's typed is cut short.
        let new = match self.max_len {
            Some(n) => {
                let room = n.saturating_sub(self.text.chars().count() - self.text[range.clone()].chars().count());
                match new.char_indices().nth(room) {
                    Some((cut, _)) => &new[..cut],
                    None => new,
                }
            }
            None => new,
        };
        if range.is_empty() && new.is_empty() {
            return false;
        }
        // Typing over a selection starts a word. Only the letters added
        // at its end can join that first keystroke in the same Undo step.
        let typing = matches!(edit, Edit::Typing) && new.chars().count() == 1 && !new.chars().any(char::is_whitespace);
        let joins = typing && range.is_empty() && self.typed.is_some_and(|(t, at)| at == range.start && t.elapsed() < Duration::from_millis(1500));
        self.typed = typing.then(|| (std::time::Instant::now(), range.start + new.len()));
        // (A password keeps no copies to undo to.)
        if !self.password && !self.private_input && !joins {
            self.undo.push((self.text.clone(), self.selected.clone()));
            if self.undo.len() > UNDO {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.replace_next_typed = None;
        self.written += 1;
        self.edit_text(range.clone(), new);
        let at = range.start + new.len();
        self.selected = at..at;
        self.reversed = false;
        self.marked = None;
        self.before_marked = None;
        self.show_caret(cx);
        if !matches!(edit, Edit::Silent) {
            cx.emit(TextFieldEvent::Changed);
        }
        cx.notify();
        true
    }

    fn edit_text(&mut self, range: Range<usize>, replacement: &str) {
        // Growing a String can otherwise free a private value before the
        // field can clear its old allocation.
        let len = self.text.len() - range.len() + replacement.len();
        if self.private_input && len > self.text.capacity() {
            let mut next = String::with_capacity(len.max(self.text.capacity().saturating_mul(2)).max(8));
            next.push_str(&self.text[..range.start]);
            next.push_str(replacement);
            next.push_str(&self.text[range.end..]);
            self.assign(next);
        } else {
            self.text.replace_range(range, replacement);
        }
    }

    fn backspace(&mut self, cx: &mut Cx<Self>) {
        if self.selected.is_empty() {
            let from = self.previous_boundary(self.caret());
            self.select_to(from, cx);
        }
        self.replace(self.selected.clone(), "", cx);
    }

    fn delete(&mut self, cx: &mut Cx<Self>) {
        if self.selected.is_empty() {
            let to = self.next_boundary(self.caret());
            self.select_to(to, cx);
        }
        self.replace(self.selected.clone(), "", cx);
    }

    fn delete_word_left(&mut self, cx: &mut Cx<Self>) {
        if self.selected.is_empty() {
            // (⌘⌫: to the line's start.)
            let from = if crate::keys::mac_command() { self.line_edge(false) } else { self.previous_word(self.caret()) };
            self.select_to(from, cx);
        }
        self.replace(self.selected.clone(), "", cx);
    }

    fn delete_word_right(&mut self, cx: &mut Cx<Self>) {
        if self.selected.is_empty() {
            let to = self.next_word(self.caret());
            self.select_to(to, cx);
        }
        self.replace(self.selected.clone(), "", cx);
    }

    fn left(&mut self, cx: &mut Cx<Self>) {
        let to = if self.selected.is_empty() { self.previous_boundary(self.caret()) } else { self.selected.start };
        self.move_to(to, cx);
    }

    fn right(&mut self, cx: &mut Cx<Self>) {
        let to = if self.selected.is_empty() { self.next_boundary(self.caret()) } else { self.selected.end };
        self.move_to(to, cx);
    }

    /// A word back or on, or with ⌘ (`keys::mac_command`) the line's
    /// start or end.
    fn word_edge(&self, end: bool) -> usize {
        match (crate::keys::mac_command(), end) {
            (true, end) => self.line_edge(end),
            (false, false) => self.previous_word(self.caret()),
            (false, true) => self.next_word(self.caret()),
        }
    }

    fn word_left(&mut self, cx: &mut Cx<Self>) {
        self.move_to(self.word_edge(false), cx);
    }

    fn word_right(&mut self, cx: &mut Cx<Self>) {
        self.move_to(self.word_edge(true), cx);
    }

    fn select_left(&mut self, cx: &mut Cx<Self>) {
        self.select_to(self.previous_boundary(self.caret()), cx);
    }

    fn select_right(&mut self, cx: &mut Cx<Self>) {
        self.select_to(self.next_boundary(self.caret()), cx);
    }

    fn select_word_left(&mut self, cx: &mut Cx<Self>) {
        self.select_to(self.word_edge(false), cx);
    }

    fn select_word_right(&mut self, cx: &mut Cx<Self>) {
        self.select_to(self.word_edge(true), cx);
    }

    fn select_all(&mut self, cx: &mut Cx<Self>) {
        self.move_to(0, cx);
        self.select_to(self.text.len(), cx);
    }

    /// The start or end of the caret's line (a multi-line field's line as
    /// wrapped), else of the text.
    fn line_edge(&self, end: bool) -> usize {
        if !self.multiline {
            return if end { self.text.len() } else { 0 };
        }
        let Some(at) = self.position_of(self.to_shown(self.caret())) else { return 0 };
        let y = at.y + self.line_height.get() / 2.0;
        let i = self.from_shown(self.shown_index_at(point(if end { px(f32::MAX / 4.0) } else { px(0.0) }, y)));
        // A line's end where it wraps is the next line's start: before the
        // space it wrapped at, on the line.
        if end && i < self.text.len() && !self.text[i..].starts_with('\n') && self.position_of(self.to_shown(i)).is_some_and(|p| p.y > at.y) {
            return self.previous_boundary(i);
        }
        i
    }

    fn home(&mut self, cx: &mut Cx<Self>) {
        self.move_to(self.line_edge(false), cx);
    }

    fn end(&mut self, cx: &mut Cx<Self>) {
        self.move_to(self.line_edge(true), cx);
    }

    fn select_home(&mut self, cx: &mut Cx<Self>) {
        self.select_to(self.line_edge(false), cx);
    }

    fn select_end(&mut self, cx: &mut Cx<Self>) {
        self.select_to(self.line_edge(true), cx);
    }

    /// Something is selected, and it isn't shown as bullets.
    fn copyable(&self) -> bool {
        !self.selected.is_empty() && !self.password && !self.private_input
    }

    /// The selection put on the clipboard, a secret's as a secret.
    fn copy(&self) {
        if !self.copyable() {
            return;
        }
        let text = &self.text[self.selected.clone()];
        if self.secret {
            return crate::copy::secret_for_chosen_time(text, |went| _ = went.inspect_err(|e| tracing::warn!("a secret wasn't copied: {e}")));
        }
        clipboard::write(ClipboardItem::new_string(text.to_string()));
    }

    /// (A secret goes from the field only once it is on the clipboard: what
    /// couldn't be put there stays.)
    fn cut(&mut self, cx: &mut Cx<Self>) {
        if self.password {
            return;
        }
        self.stop_for_edit(cx);
        if !self.copyable() {
            return;
        }
        let range = self.selected.clone();
        if !self.secret {
            self.copy();
            self.replace(range, "", cx);
            return;
        }
        let changes = self.text.changes;
        // (⌘X again before the first was answered.)
        if self.cutting.as_ref().is_some_and(|c| c.changes == changes && c.range == range) {
            return;
        }
        self.cuts += 1;
        let (number, me) = (self.cuts, cx.messenger());
        self.cutting = Some(Cutting { number, range: range.clone(), changes });
        crate::copy::secret_for_chosen_time(&self.text[range], move |went| {
            let _ = me.send(FieldMessage::Cut { number, taken: went.is_ok() });
            _ = went.inspect_err(|e| tracing::warn!("a secret wasn't cut: {e}"));
        });
    }

    /// Return false when the window handles ⌘V.
    fn paste(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.window_handles_paste {
            return false;
        }
        self.paste_text(cx);
        true
    }

    /// Puts the selection on the clipboard (the app's own Copy: a menu's
    /// whose commands are its own, as a terminal app's Edit menu is).
    pub fn copy_to_clipboard(&mut self) {
        self.copy();
    }

    /// The clipboard's text put in, once it's read (on a worker:
    /// `clipboard::paste_item`, which sends it back).
    /// Puts what's on the clipboard in, in place of the selection (the
    /// app's own Paste: a menu's, an agent's).
    pub fn paste_from_clipboard(&mut self, cx: &mut Cx<Self>) {
        self.paste_text(cx);
    }

    fn paste_text(&mut self, cx: &mut Cx<Self>) {
        self.stop_for_edit(cx);
        if self.owner_pastes {
            return cx.emit(PasteAsked);
        }
        let (me, cleared) = (cx.messenger(), self.cleared);
        clipboard::paste_item(move |item| {
            if let Some(text) = item.and_then(|item| item.text()) {
                me.send(FieldMessage::Pasted { text, cleared });
            }
        });
    }

    /// Paste `text` over the selection. In a single-line field drop
    /// line breaks at the ends and replace interior breaks with spaces.
    /// Ordinary spaces at either end can belong to a file name.
    /// A masked private input preserves the exact value, including line
    /// endings in a multiline credential. The field shows only bullets.
    pub fn insert(&mut self, text: &str, cx: &mut Cx<Self>) {
        self.stop_for_edit(cx);
        if self.private_input && self.password {
            self.replace(self.selected.clone(), text, cx);
            return;
        }
        let text = if self.multiline { text.replace("\r\n", "\n").replace('\r', "\n").into() } else { crate::style::one_line(text.trim_matches(['\r', '\n', '\u{2028}', '\u{2029}'])) };
        self.replace(self.selected.clone(), &text, cx);
    }

    /// Return. Whether the field took it (not: the window's default
    /// button's).
    fn enter(&mut self, cx: &mut Cx<Self>) -> bool {
        if !self.enabled {
            return true;
        }
        if self.multiline && !self.enter_sends {
            self.replace(self.selected.clone(), "\n", cx);
        } else if !self.multiline && !self.keeps_enter && cx.has_default_button() {
            // As BeOS's: Return is the window's default button's, even
            // with a field to type in (which doesn't see it): the window
            // clicks it once this field has let the key go on.
            return false;
        } else {
            cx.emit(TextFieldEvent::Entered);
        }
        true
    }

    fn newline(&mut self, cx: &mut Cx<Self>) {
        self.replace(self.selected.clone(), "\n", cx);
    }

    /// Up or down a line from the caret (`dir` -1 or 1), keeping to the
    /// column it was in: where that is.
    fn line_step(&mut self, dir: f32) -> usize {
        let Some(at) = self.position_of(self.to_shown(self.caret())) else { return self.caret() };
        let x = *self.goal_x.get_or_insert(at.x);
        let y = at.y + self.line_height.get() * dir + self.line_height.get() / 2.0;
        if y < px(0.0) {
            return 0;
        }
        if y >= self.content_height() {
            return self.text.len();
        }
        self.from_shown(self.shown_index_at(point(x, y)))
    }

    fn up(&mut self, cx: &mut Cx<Self>) {
        let goal = self.goal_x;
        let to = if self.selected.is_empty() { self.line_step(-1.0) } else { self.selected.start };
        self.move_to(to, cx);
        self.goal_x = goal.or(self.goal_x);
    }

    fn down(&mut self, cx: &mut Cx<Self>) {
        let goal = self.goal_x;
        let to = if self.selected.is_empty() { self.line_step(1.0) } else { self.selected.end };
        self.move_to(to, cx);
        self.goal_x = goal.or(self.goal_x);
    }

    fn select_up(&mut self, cx: &mut Cx<Self>) {
        let goal = self.goal_x;
        let to = self.line_step(-1.0);
        self.select_to(to, cx);
        self.goal_x = goal.or(self.goal_x);
    }

    fn select_down(&mut self, cx: &mut Cx<Self>) {
        let goal = self.goal_x;
        let to = self.line_step(1.0);
        self.select_to(to, cx);
        self.goal_x = goal.or(self.goal_x);
    }

    fn doc_start(&mut self, cx: &mut Cx<Self>) {
        self.move_to(0, cx);
    }

    fn doc_end(&mut self, cx: &mut Cx<Self>) {
        self.move_to(self.text.len(), cx);
    }

    /// Where each paragraph starts in what's shown, and its top.
    fn paragraph_tops(&self) -> Vec<(usize, Pixels)> {
        let mut out = Vec::with_capacity(self.paragraphs.borrow().len());
        let (mut start, mut y) = (0, px(0.0));
        for p in self.paragraphs.borrow().iter() {
            out.push((start, y));
            start += p.len() + 1;
            y += self.line_height.get() * (p.wrap_boundaries().len() + 1) as f32;
        }
        out
    }

    /// How many lines a multi-line field's hint takes wrapped to `width`:
    /// it wraps as its text does (one line, a hint longer than the field
    /// was cut at its edge mid-word: Olo Agent Armada's Keep It Going
    /// words, 2026-12-08).
    fn hint_rows(&self, width: Pixels) -> usize {
        let Some(hint) = self.hint.shown_if_set() else { return 1 };
        let run = TextRun { len: hint.len(), font: self.face(), color: Hsla::default(), background_color: None, underline: None, strikethrough: None, size: None };
        olo_interface::thread_text_system().shape_text(hint, px(self.font_size), &[run], Some(width), None).map_or(1, |lines| lines.iter().map(|l| l.wrap_boundaries().len() + 1).sum::<usize>().max(1))
    }

    fn content_height(&self) -> Pixels {
        self.line_height.get() * self.paragraphs.borrow().iter().map(|p| p.wrap_boundaries().len() + 1).sum::<usize>().max(1) as f32
    }

    /// Where shown byte `i` is in a multi-line field's text (from its top
    /// left, unscrolled): the top of its line.
    fn position_of(&self, i: usize) -> Option<olo_interface::Point<Pixels>> {
        if self.paragraphs.borrow().is_empty() {
            return Some(point(px(0.0), px(0.0)));
        }
        let tops = self.paragraph_tops();
        let k = tops.iter().rposition(|(start, _)| *start <= i)?;
        let (start, top) = tops[k];
        let paragraphs = self.paragraphs.borrow();
        let local = (i - start).min(paragraphs[k].len());
        // (At a wrap, the start of the line after.)
        let p = &paragraphs[k];
        let rows = row_starts(p);
        let row = rows.iter().rposition(|&r| r <= local).unwrap_or(0);
        let x = p.unwrapped_layout.x_for_index(local) - p.unwrapped_layout.logical_x_for_index(rows[row]);
        Some(point(x, top + self.line_height.get() * row as f32))
    }

    /// The shown byte nearest `at` (from the text's top left, unscrolled).
    fn shown_index_at(&self, at: olo_interface::Point<Pixels>) -> usize {
        let tops = self.paragraph_tops();
        let Some(k) = tops.iter().rposition(|(_, top)| *top <= at.y).or((!tops.is_empty()).then_some(0)) else { return 0 };
        let (start, top) = tops[k];
        let local = point(at.x.max(px(0.0)), (at.y - top).max(px(0.0)));
        let paragraphs = self.paragraphs.borrow();
        let i = match paragraphs[k].closest_index_for_position(local, self.line_height.get()) {
            Ok(i) | Err(i) => i,
        };
        start + i.min(paragraphs[k].len())
    }

    /// Cut, Copy, Paste and Select All, from the right button.
    fn edit_menu(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        cx.focus();
        let copyable = self.copyable();
        let menu = crate::Menu::new("Edit")
            .item("Cut", "cut")
            .enabled(self.enabled && copyable)
            .keys("⌘X")
            .item("Copy", "copy")
            .enabled(copyable)
            .keys("⌘C")
            .item("Paste", "paste")
            .enabled(self.enabled && (clipboard::has_text() || (self.window_handles_paste && !clipboard::types().is_empty())))
            .keys("⌘V")
            .separator()
            .item("Select All", "select-all")
            .enabled(!self.text.is_empty())
            .keys("⌘A");
        let chosen = cx.listener(|f: &mut Self, cmd: &str, cx| match cmd {
            "cut" => f.cut(cx),
            "copy" => f.copy(),
            "paste" if f.window_handles_paste => {
                cx.command("paste");
            }
            "paste" => f.paste_text(cx),
            "select-all" => f.set_selection(0..f.text.len(), cx),
            _ => {}
        });
        crate::menu::context_menu(cx, menu, e.position, chosen);
        cx.stop_propagation();
    }

    fn undo(&mut self, cx: &mut Cx<Self>) {
        if self.marked.is_some() {
            self.stop_composition(cx);
            return;
        }
        if self.byte_limit.is_some_and(|limit| self.undo.last().is_some_and(|(text, _)| text.len() > limit)) {
            cx.emit(ByteLimitExceeded);
            return;
        }
        self.typed = None;
        if let Some((text, selected)) = self.undo.pop() {
            self.replace_next_typed = None;
            self.redo.push((std::mem::replace(&mut *self.text, text), self.selected.clone()));
            self.written += 1;
            self.selected = selected;
            cx.emit(TextFieldEvent::Changed);
            cx.notify();
        }
    }

    fn redo(&mut self, cx: &mut Cx<Self>) {
        if self.marked.is_some() {
            return;
        }
        if self.byte_limit.is_some_and(|limit| self.redo.last().is_some_and(|(text, _)| text.len() > limit)) {
            cx.emit(ByteLimitExceeded);
            return;
        }
        if let Some((text, selected)) = self.redo.pop() {
            self.replace_next_typed = None;
            self.undo.push((std::mem::replace(&mut *self.text, text), self.selected.clone()));
            self.written += 1;
            self.selected = selected;
            cx.emit(TextFieldEvent::Changed);
            cx.notify();
        }
    }

    fn index_at(&self, at: olo_interface::Point<Pixels>, cx: &Cx<Self>) -> usize {
        if self.multiline {
            // The scroll view moves the drawing without repainting it.
            let local = at - cx.listener_bounds().origin;
            return self.from_shown(self.shown_index_at(point(local.x, local.y + self.scroll.get())));
        }
        match (self.line.borrow().as_ref(), self.drawn.get()) {
            (Some(line), Some(drawn)) => {
                let at = line.closest_index_for_x(at.x - drawn.origin.x);
                self.from_shown(self.path_gap.get().map_or(at, |gap| gap.original(at)))
            }
            _ => 0,
        }
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Cx<Self>) {
        // The click is the field's (the caret, a selection), not also what
        // it's drawn over: Tracker's view under a name being edited took
        // it as a click beside the item and ended the edit (Ben,
        // 2026-11-07). The edit menu's right-click stops here too.
        cx.stop_propagation();
        cx.focus();
        self.selecting = true;
        let at = self.index_at(event.position, cx);
        // Opening a shortened name at the suffix should keep the rest
        // of that suffix visible while the user drags or clicks again.
        if self.path_gap.get().is_some_and(|gap| at >= gap.end)
            && let Some(drawn) = self.drawn.get()
        {
            // Paint clamps this to the last scroll position.
            self.scroll_x.set(drawn.size.width);
        }
        if event.click_count >= 2 {
            // A word (or, a third time, everything).
            if event.click_count >= 3 {
                self.move_to(0, cx);
                self.select_to(self.text.len(), cx);
            } else {
                let start = self.previous_word(self.next_boundary(at).min(self.text.len()));
                let end = self.next_word(at);
                self.move_to(start, cx);
                self.select_to(end, cx);
            }
            return;
        }
        if event.modifiers.shift {
            self.select_to(at, cx);
        } else {
            self.move_to(at, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Cx<Self>) {
        self.selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Cx<Self>) {
        if self.selecting {
            self.select_to(self.index_at(event.position, cx), cx);
        }
    }

    /// The caret shows (after a keystroke or click), and blinks from
    /// there while the field has the keyboard, for [`BLINK_FOR`].
    fn show_caret(&mut self, cx: &mut Cx<Self>) {
        self.caret_on = true;
        // (In a scroll view: its line brought into sight as it's next laid out.)
        self.reveal.set(true);
        if let Some((timer, _)) = self.blink.take() {
            cx.looper().cancel(timer);
        }
        // (The input method's window keeps beside the caret, as last
        // drawn: only while it has the keyboard, as a field changed by its
        // program while another has it isn't where typing goes.)
        if !cx.is_focused() {
            return;
        }
        if cx.is_window_active() {
            self.blink = Some((cx.every(BLINK, || FieldMessage::Blink), Duration::ZERO));
        }
        if let Some(at) = self.caret_bounds() {
            let at = cx.to_window(at);
            cx.set_ime_position(at);
        }
        // The input method also gets the text around the caret, except in
        // a password field or one holding a secret, shown or not, so
        // app_server's accents can check that a held letter went in.
        if !self.password && !self.secret {
            let anchor = if self.reversed { self.selected.end } else { self.selected.start };
            cx.set_ime_surrounding(&self.text, self.caret(), anchor);
        }
    }

    /// Stops blinking (the field lost the keyboard or the window).
    fn stop_blinking(&mut self, cx: &mut Cx<Self>) {
        if let Some((timer, _)) = self.blink.take() {
            cx.looper().cancel(timer);
        }
        self.caret_on = true;
    }

    /// Where the caret is in the window, as last drawn.
    fn caret_bounds(&self) -> Option<Bounds<Pixels>> {
        let drawn = self.drawn.get()?;
        if self.multiline {
            let a = self.position_of(self.to_shown(self.caret()))?;
            let o = point(drawn.origin.x, drawn.origin.y - self.scroll.get());
            return Some(Bounds { origin: point(o.x + a.x, o.y + a.y), size: size(px(1.0), self.line_height.get()) });
        }
        let line = self.line.borrow();
        let at = self.to_shown(self.caret());
        let x = drawn.origin.x + line.as_ref()?.x_for_index(self.path_gap.get().map_or(at, |gap| gap.visible(at, false)));
        Some(Bounds { origin: point(x, drawn.top()), size: size(px(1.0), drawn.size.height) })
    }

    /// A key: the field's own, by its table.
    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = chord(e);
        let area = self.multiline;
        // A terminal gets the same Ctrl+Shift+Z for Undo and Redo.
        // The matching compositor event carries the physical modifiers.
        // Leave shortcuts with an extra Control to the window.
        match key.as_str() {
            "ctrl-a" | "ctrl-c" | "ctrl-x" | "ctrl-v" | "ctrl-z" | "ctrl-y" if matches!(cx.terminal_command_modifiers(), Some((true, _))) => return,
            "ctrl-z" if cx.terminal_command_modifiers() == Some((false, true)) => self.redo(cx),
            "backspace" | "shift-backspace" => self.backspace(cx),
            "delete" => self.delete(cx),
            "ctrl-backspace" | "alt-backspace" => self.delete_word_left(cx),
            // (⌘⌫ in a terminal app: app_server gives every window of one the shell's
            // Ctrl+U for it, the command key's Control with it. Not taken, ⌘⌫ did nothing
            // in a field of Rex's, Terminal's or Olo Agent Armada's.)
            "ctrl-u" if olo_kit_base::keys::terminal_app() && crate::keys::mac_command() => self.delete_word_left(cx),
            "ctrl-delete" => self.delete_word_right(cx),
            "left" => self.left(cx),
            "right" => self.right(cx),
            "ctrl-left" | "alt-left" => self.word_left(cx),
            "ctrl-right" | "alt-right" => self.word_right(cx),
            "shift-left" => self.select_left(cx),
            "shift-right" => self.select_right(cx),
            "ctrl-shift-left" | "alt-shift-left" => self.select_word_left(cx),
            "ctrl-shift-right" | "alt-shift-right" => self.select_word_right(cx),
            "ctrl-a" => self.select_all(cx),
            "home" => self.home(cx),
            "end" => self.end(cx),
            "shift-home" => self.select_home(cx),
            "shift-end" => self.select_end(cx),
            "ctrl-c" => self.copy(),
            "ctrl-x" => self.cut(cx),
            "ctrl-v" => {
                if !self.paste(cx) {
                    return;
                }
            }
            "ctrl-z" => self.undo(cx),
            "ctrl-shift-z" | "ctrl-y" => self.redo(cx),
            "enter" => {
                if !self.enter(cx) {
                    return;
                }
            }
            // (When `pass_empty_up_down` is opted into on a multi-line field and
            // the field is empty, let plain Up/Down propagate to a parent such as
            // a message bar's history; every other field keeps them as before.)
            "up" if area && (!self.pass_empty_up_down || !self.text.is_empty()) => self.up(cx),
            "down" if area && (!self.pass_empty_up_down || !self.text.is_empty()) => self.down(cx),
            "shift-up" if area => self.select_up(cx),
            "shift-down" if area => self.select_down(cx),
            "shift-enter" | "alt-enter" if area => self.newline(cx),
            // (⌘↑ and ⌘↓ are left to the window's menu: a chat's composer
            // has Previous and Next Chat there.)
            "ctrl-home" if area => self.doc_start(cx),
            "ctrl-end" if area => self.doc_end(cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl TextField {
    fn stop_composition(&mut self, cx: &mut Cx<Self>) {
        if cx.is_focused() {
            cx.stop_ime();
        }
        self.typed = None;
        self.delete_marked_text(cx);
    }

    /// Cut and Paste act on the original selection. If the user moved
    /// the caret or selected other text since the last Mark, keep that
    /// selection across the change in length when the mark comes out.
    fn stop_for_edit(&mut self, cx: &mut Cx<Self>) {
        let Some(marked) = self.marked.clone() else { return };
        let chosen = self.selected.clone();
        self.stop_composition(cx);
        if chosen != (marked.end..marked.end) {
            let restored = self.selected.clone();
            let position = |byte: usize, through: bool| {
                if byte <= marked.start {
                    byte
                } else if byte >= marked.end {
                    restored.end + (byte - marked.end)
                } else if through {
                    restored.end
                } else {
                    restored.start
                }
            };
            self.selected = position(chosen.start, false)..position(chosen.end, !chosen.is_empty());
        }
    }

    /// Restore the selection before a cancellation or a final commit.
    /// Only a commit can create an undo step, and passwords keep none.
    fn end_marked(&mut self) -> Range<usize> {
        self.written += 1;
        if let Some(marked) = self.marked.take() {
            let before = self.before_marked.take();
            let selected = before.as_ref().map_or("", |s| s.0.as_str());
            self.selected = marked.start..marked.start + selected.len();
            self.edit_text(marked, selected);
        }
        self.selected.clone()
    }

    /// What an input method commits, put in as an undo step of its own:
    /// letters typed just before or after it never join it.
    fn commit(&mut self, range: Range<usize>, text: &str, cx: &mut Cx<Self>) {
        self.typed = None;
        let range = self.typing_range(range, text);
        if !self.replace(range, text, cx) {
            // The restored text still has to replace the painted preedit.
            self.show_caret(cx);
            cx.emit(CompositionCancelled);
            cx.notify();
        }
        self.typed = None;
    }

    /// Text from an input method as it goes in: on one line in a
    /// single-line field, as Paste puts it (`one_line`), then cleaned in a
    /// field that keeps no control characters.
    fn input_text<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        let text = if self.multiline || self.private_input && self.password { text.into() } else { crate::style::one_line(text) };
        if self.no_controls && text.chars().any(char::is_control) {
            text.chars().filter_map(|c| if c == '\t' { Some(' ') } else { (!c.is_control()).then_some(c) }).collect::<String>().into()
        } else {
            text
        }
    }
}

impl TextInput for TextField {
    fn insert_text(&mut self, text: &str, cx: &mut Cx<Self>) {
        let cleaned = self.input_text(text);
        let text: &str = &cleaned;
        // (Over what was composing, without an Unmark first: in place of
        // it, over the selection it began on, as a commit.)
        if self.marked.is_some() {
            let range = self.end_marked();
            self.commit(range, text, cx);
        } else {
            let range = self.typing_range(self.selected.clone(), text);
            self.replace_range(range, text, Edit::Typing, cx);
        }
        if !self.private_input && !text.is_empty() {
            cx.emit(TextFieldEvent::Typed(text.to_string().into()));
        }
    }

    fn set_marked_text(&mut self, text: &str, cx: &mut Cx<Self>) {
        // (Shown as it would go in.)
        let cleaned = self.input_text(text);
        let text: &str = &cleaned;
        if text.is_empty() {
            return self.delete_marked_text(cx);
        }
        if self.marked.is_none() && !self.selected.is_empty() {
            self.before_marked = Some(SecretText(self.text[self.selected.clone()].to_owned()));
        }
        let range = self.marked.clone().unwrap_or(self.selected.clone());
        self.written += 1;
        self.edit_text(range.clone(), text);
        self.marked = Some(range.start..range.start + text.len());
        self.selected = range.start + text.len()..range.start + text.len();
        cx.notify();
    }

    /// What was being composed is kept, as typed text is: cleaned and
    /// held to the field's limit, an undo step back to the text from
    /// before it began, and said as a change.
    fn unmark_text(&mut self, cx: &mut Cx<Self>) {
        let Some(composed) = self.marked.clone().and_then(|marked| self.text.get(marked).map(|s| SecretText(s.to_owned()))) else { return };
        let range = self.end_marked();
        self.commit(range, &composed.0, cx);
    }

    fn delete_marked_text(&mut self, cx: &mut Cx<Self>) {
        if self.marked.is_some() {
            self.end_marked();
            self.show_caret(cx);
            cx.emit(CompositionCancelled);
            cx.notify();
        }
    }

    fn replace_surrounding_text(&mut self, before: usize, after: usize, text: &str, cx: &mut Cx<Self>) {
        // (Round a caret only: over a selection or what's being composed,
        // it goes in as typed.)
        if self.marked.is_some() || !self.selected.is_empty() {
            return self.insert_text(text, cx);
        }
        let caret = self.selected.end;
        let mut start = caret.saturating_sub(before);
        while !self.text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = caret.saturating_add(after).min(self.text.len());
        while !self.text.is_char_boundary(end) {
            end += 1;
        }
        // (Nothing deleted and nothing put in changes nothing.)
        if start == end && text.is_empty() {
            return;
        }
        let cleaned = self.input_text(text);
        let text: &str = &cleaned;
        let range = self.typing_range(start..end, text);
        let edit = if range.is_empty() { Edit::Typing } else { Edit::Command };
        self.replace_range(range, text, edit, cx);
        if !self.private_input && !text.is_empty() {
            cx.emit(TextFieldEvent::Typed(text.to_string().into()));
        }
    }
}

impl View for TextField {
    type Message = FieldMessage;

    fn message(&mut self, message: FieldMessage, cx: &mut Cx<Self>) {
        match message {
            FieldMessage::Pasted { ref text, cleared } if cleared == self.cleared => self.insert(text, cx),
            FieldMessage::Pasted { .. } => {}
            // (An earlier cut's stays: the last is what is on the clipboard.)
            FieldMessage::Cut { number, taken } => {
                if let Some(cut) = self.cutting.take_if(|c| c.number == number)
                    && taken
                    && cut.changes == self.text.changes
                {
                    self.replace(cut.range, "", cx);
                }
            }
            FieldMessage::Blink => {
                let Some((timer, shown)) = self.blink.as_mut() else { return };
                *shown += BLINK;
                let stop = *shown >= BLINK_FOR;
                let timer = *timer;
                // (Shown when it stops.)
                let on = stop || !self.caret_on;
                if self.caret_on != on {
                    self.caret_on = on;
                    cx.notify();
                }
                if stop {
                    cx.looper().cancel(timer);
                    // (Kept, spent: it starts again with the next key.)
                    self.blink = Some((timer, BLINK_FOR));
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // Blink only while it has the keyboard in an active window.
        self.focused.set(cx.is_focused());
        self.show_focus = self.focused.get() && cx.is_window_active();
        if self.show_focus && self.blink.is_none() {
            self.show_caret(cx);
        } else if !self.show_focus && self.blink.is_some() {
            self.stop_blinking(cx);
        }
        let mut root = div()
            .size_full()
            // (Not to be used: no caret pointer, no keyboard, no pointer,
            // and agents read it so, `Interactivity::disabled`; it draws
            // its own dim look, `paint`, rather than fade.)
            .disabled(!self.enabled)
            .unfaded()
            .focusable()
            .on_key_down(cx.listener(Self::key_down))
            .on_focus_changed(cx.listener(|field: &mut Self, &focused, cx| {
                // A detached field won't run its body again until it returns.
                field.focused.set(focused);
                if !focused {
                    field.show_focus = false;
                    field.stop_blinking(cx);
                }
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::edit_menu))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            // (A selection dragged out of the field goes on following
            // the pointer.)
            .on_drag_move(cx.listener(Self::on_mouse_move))
            .child(cx.canvas(Self::paint).size_full());
        let secret = self.password || self.secret;
        if !self.unlabelled {
            root = if secret { root.agent("PasswordInput", self.name.shown()) } else { root.agent("TextInput", self.name.shown()).agent_value(self.text.clone()) }.agent_clickable(true);
        }
        if let Some(handle) = self.scroller.clone().filter(|_| self.multiline) {
            root = self.scrolled(root, &handle, cx);
        }
        if self.enabled {
            // (A secret's is a password's while it shows too: with none of
            // its text offered, an accent picked for a held letter would be
            // dropped, so the letter repeats as in any password field.)
            let purpose = if secret { olo_interface::TextPurpose::Password } else { olo_interface::TextPurpose::Normal };
            root = root.cursor(CursorStyle::IBeam).tab_stop().on_text_input(cx.text_input()).text_purpose(purpose);
        }
        root
    }
}

impl TextField {
    /// A multi-line field in a scroll view (`scrolled_by`): laid out at
    /// the width it was last given (told as it changes, and built again
    /// then), as tall as all its lines, and its caret's line revealed
    /// once laid out, if it moved or the text changed.
    fn scrolled(&self, root: Element, handle: &olo_interface::ScrollHandle, cx: &mut Cx<Self>) -> Element {
        let root = root.on_bounds_changed(cx.listener(|f: &mut Self, b: &Bounds<Pixels>, cx| {
            f.laid_top.set(Some(b.origin.y));
            if f.laid_width.get() != Some(b.size.width) {
                f.laid_width.set(Some(b.size.width));
                f.reveal.set(true);
                cx.notify();
            }
        }));
        let Some(width) = self.laid_width.get() else { return root };
        let lh = TextField::line_height_for(cx.scale_factor(), self.font_size);
        let text: SharedString = self.shown().into();
        let runs = self.wrapped_runs(&text);
        let lines: Vec<WrappedLine> = olo_interface::thread_text_system().shape_text(text, px(self.font_size), &runs, Some(width), None).map(|l| l.into_vec()).unwrap_or_default();
        *self.paragraphs.borrow_mut() = lines;
        self.line_height.set(lh);
        // (Empty, as tall as its hint shows, wrapped.)
        let height = if self.text.is_empty() && self.marked.is_none() { self.content_height().max(lh * self.hint_rows(width) as f32) } else { self.content_height() };
        if self.reveal.take()
            && let Some(at) = self.position_of(self.to_shown(self.caret()))
        {
            // (Its line in the scroll view's content: the field's own top
            // there, from where it was laid out, the view's top and how
            // far it's scrolled.)
            let top = self.laid_top.get().map_or(px(0.0), |y| y - handle.bounds().origin.y - handle.offset().y);
            handle.reveal(cx, top + at.y, top + at.y + lh);
        }
        root.h(height)
    }

    fn hint_ink(&self, p: &olo_theme::Palette) -> Hsla {
        if self.enabled { style::secondary_on(p, p.document_background) } else { style::disabled_text(p) }
    }

    // Layout and paint must agree on span boundaries. They can affect
    // shaping even when each span uses the same font.
    fn styled_runs(&self, text: &str, run: TextRun, palette: &olo_theme::Palette, scale: f32) -> Vec<TextRun> {
        let spans = match (&self.colors, self.marked.is_none() && !self.password && !self.secret && self.enabled) {
            (Some(f), true) => f(text, palette),
            _ => Vec::new(),
        };
        match self.marked.clone().filter(|_| !self.password) {
            None if !spans.is_empty() => {
                let mut out = Vec::new();
                let mut at = 0;
                for (r, ink) in spans {
                    if r.start < at || r.end > text.len() || r.start >= r.end || !text.is_char_boundary(r.start) || !text.is_char_boundary(r.end) {
                        continue;
                    }
                    if r.start > at {
                        out.push(TextRun { len: r.start - at, ..run.clone() });
                    }
                    out.push(TextRun { len: r.end - r.start, color: ink, ..run.clone() });
                    at = r.end;
                }
                if at < text.len() {
                    out.push(TextRun { len: text.len() - at, ..run.clone() });
                }
                out
            }
            Some(m) => [
                TextRun { len: m.start, ..run.clone() },
                TextRun { len: m.end - m.start, underline: Some(UnderlineStyle { color: Some(run.color), thickness: px(style::line_pixels(scale) / scale), wavy: false }), ..run.clone() },
                TextRun { len: text.len() - m.end, ..run.clone() },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect(),
            None => vec![run],
        }
    }

    fn wrapped_runs(&self, text: &str) -> smallvec::SmallVec<[TextRun; 1]> {
        let mut run = TextRun { len: text.len(), font: self.face(), color: Hsla::default(), background_color: None, underline: None, strikethrough: None, size: None };
        if self.colors.is_none() && self.marked.is_none() {
            return smallvec::smallvec![run];
        }
        let palette = theme::palette();
        run.color = self.color.unwrap_or(style::c(palette.document_text));
        smallvec::SmallVec::from_vec(self.styled_runs(text, run, &palette, olo_interface::scale_factor()))
    }

    /// Draws the text, the selection and the caret.
    fn paint(&self, g: &mut Painter, bounds: Bounds<Pixels>) {
        if self.multiline {
            return self.paint_multiline(g, bounds);
        }
        let palette = theme::palette();
        let field = self;
        let color = if field.enabled { field.color.unwrap_or(style::c(palette.document_text)) } else { style::disabled_text(&palette) };
        // (One line: a line end in it, an SSH key's, is a space as drawn.
        // It is a byte either way, so what the caret and the pointer count
        // is where it was.)
        let text: SharedString = match field.shown() {
            text if text.contains(['\n', '\r']) => text.replace(['\n', '\r'], " "),
            text => text,
        }
        .into();
        let run = TextRun { len: text.len(), font: field.face(), color, background_color: None, underline: None, strikethrough: None, size: None };
        let plain = run.clone();
        let runs = self.styled_runs(&text, run, &palette, g.scale_factor());
        let size_px = field.font_size;
        // (A secret's own text, not its bullets: laid out with none of it
        // kept, and noted nowhere.)
        let bare = field.secret && !field.password;
        let shape =
            |g: &Painter, t: SharedString, runs: &[TextRun]| if bare { g.text_system().shape_secret_line(t, px(size_px), runs) } else { g.text_system().shape_line(t, px(size_px), runs, None) };
        let line = shape(g, text.clone(), &runs);
        let focused = field.focused.get();
        // Wider than the field, it scrolls sideways while it's edited, so
        // the caret stays in view (as BeOS's text views do); else its
        // start shows, and what's cut off its end is in a tip.
        let caret_w = style::hairline(g);
        let over = line.width + caret_w > bounds.size.width;
        let scroll_x = if over && focused {
            let caret_x = line.x_for_index(field.to_shown(field.caret()));
            let most = line.width + caret_w - bounds.size.width;
            let kept = field.scroll_x.get().min(most).max(px(0.0));
            if caret_x < kept {
                caret_x
            } else if caret_x + caret_w > kept + bounds.size.width {
                caret_x + caret_w - bounds.size.width
            } else {
                kept
            }
        } else {
            px(0.0)
        };
        // A long line scrolls from the left edge in every alignment.
        let left = match field.align {
            Align::Center if !over => bounds.center().x - line.width * 0.5,
            // The caret after the last character starts where the text
            // ends. Leave its width inside the field, even on an empty line.
            Align::Right if !over => bounds.right() - line.width - if focused { caret_w } else { px(0.) },
            _ => bounds.origin.x - scroll_x,
        };
        let left = style::snap_coord(g, left);
        let baseline = style::snap_coord(g, bounds.center().y + px(size_px * style::CAP_HEIGHT / 2.0));
        let top = baseline - line.ascent;
        let height = line.ascent + line.descent;
        let drawn = Bounds { origin: point(left, top), size: size(line.width, height) };
        let selected = field.to_shown(field.selected.start)..field.to_shown(field.selected.end);
        let (caret, caret_on) = (field.to_shown(field.caret()), field.caret_on && field.enabled);
        let marked = field.marked.clone();
        let tip = over && !focused && !field.password;
        // Wider than the field and not being edited: cut short with "…",
        // as a label is (`style::fit`), and whole in the tip; edited, it
        // scrolls and all of it is to be had. It was cut at the field's
        // edge with nothing to say so, mid-word ("…cmake, go, jav" read
        // as the list's end: both reviewers, four times, 2026-11-20). (In
        // the one colour: a field's coloured parts are for editing.)
        let path = field.path && !field.secret && !field.password;
        let mut gap = None;
        let cut = (tip && field.marked.is_none()).then(|| {
            let shown = if path && line.width > bounds.size.width {
                let (shown, hidden) = PathGap::fit(&text, |s| shape(g, s.to_owned().into(), &[TextRun { len: s.len(), ..plain.clone() }]).width <= bounds.size.width);
                gap = Some(hidden);
                shown.into()
            } else {
                let fit = if bare { style::fit_secret(g, text.clone(), size_px, &field.face(), bounds.size.width) } else { style::fit(g, text.clone(), size_px, &field.face(), bounds.size.width) };
                whole_words(&text, fit)
            };
            shape(g, shown.clone(), &[TextRun { len: shown.len(), ..plain.clone() }])
        });
        if cut.as_ref().is_some_and(|shown| gap.is_none() || shown.width > bounds.size.width) && line.width > bounds.size.width && !field.may_shorten {
            crate::review::field_cut(g, bounds, field.name.as_ref(), line.width);
        }
        let painted = cut.as_ref().filter(|_| gap.is_some()).unwrap_or(&line);
        // (A line longer than the field scrolls across it: what the field
        // cuts is scrolled out of sight, not cut off.)
        crate::review::scroll_area(g, bounds);
        // Stop before a dot that would be cut in half. Keep the full line
        // for clicks and let it scroll to the caret while editing.
        let mut visible = bounds;
        if field.password
            && !focused
            && let Some(end) = line.index_for_x((bounds.right() - left).max(px(0.)))
        {
            visible.size.width = (style::snap_coord(g, left + line.x_for_index(end)) - bounds.left()).clamp(px(0.), bounds.size.width);
        }
        g.with_content_mask(Some(ContentMask { bounds: visible }), |g| {
            if !selected.is_empty() {
                let start = gap.map_or(selected.start, |g| g.visible(selected.start, false));
                let end = gap.map_or(selected.end, |g| g.visible(selected.end, true));
                for span in painted.x_ranges(start..end) {
                    let sel = Bounds::from_corners(point(left + span.start, top), point(left + span.end, top + height));
                    style::fill_rect(g, sel, style::selection_behind(&palette, field.show_focus));
                }
            }
            let _ = cut.as_ref().unwrap_or(&line).paint(point(left, top), height, g);
            if cut.is_none() && !bare {
                crate::review::text(g, drawn, baseline, &text, size_px);
            }
            if text.is_empty()
                && marked.is_none()
                && let Some(hint) = field.hint.shown_if_set()
            {
                let ink = field.hint_ink(&palette);
                // Keep one device pixel between the caret and the hint,
                // even during the part of the blink when the caret is hidden.
                let hint_gap = if focused && field.enabled && field.align != Align::Center { caret_w + px(1.0 / g.scale_factor()) } else { px(0.) };
                let (x, align) = match field.align {
                    Align::Left => (bounds.left() + hint_gap, style::Align::Left),
                    Align::Center => (bounds.center().x, style::Align::Center),
                    Align::Right => (bounds.right() - hint_gap, style::Align::Right),
                };
                let font = style::ui_font(olo_interface::FontWeight::NORMAL);
                let room = (bounds.size.width - hint_gap).max(px(0.));
                let private = field.password || field.secret;
                if let Some(compact) = field.compact_hint.shown_if_set() {
                    let shown = [&hint, &compact].into_iter().find(|text| style::text_width((*text).clone(), size_px, font.clone()) <= room);
                    if shown != Some(&hint) && !private {
                        g.note_cut(hint.clone(), bounds);
                    }
                    if let Some(shown) = shown {
                        style::label(g, x, bounds.center().y, align, shown.clone(), size_px, font, ink);
                    }
                } else if hint_gap == px(0.) {
                    style::label(g, x, bounds.center().y, align, hint.clone(), size_px, font, ink);
                } else if private {
                    let shown = style::fit(g, hint.clone(), size_px, &font, room);
                    style::label(g, x, bounds.center().y, align, shown, size_px, font, ink);
                } else {
                    style::label_fit(g, x, bounds.center().y, align, hint.clone(), size_px, font, ink, room);
                }
            }
            if field.show_focus && selected.is_empty() && caret_on {
                let x = style::snap_coord(g, (left + line.x_for_index(caret)).min(bounds.right() - caret_w));
                style::fill_rect(g, Bounds { origin: point(x, top), size: size(caret_w, height) }, style::c(palette.navigation_base));
            }
            // A tip gives the whole value unless the field holds a secret.
            if tip && !bare {
                g.note_cut(text.clone(), bounds);
            }
        });
        self.path_gap.set(gap);
        *self.line.borrow_mut() = Some(cut.filter(|_| gap.is_some()).unwrap_or(line));
        self.drawn.set(Some(drawn));
        self.scroll_x.set(scroll_x);
    }

    /// A multi-line field: its paragraphs wrapped to its width from its
    /// top, scrolled to keep the caret in view; the selection behind each
    /// line it covers; the caret a line wide.
    fn paint_multiline(&self, g: &mut Painter, bounds: Bounds<Pixels>) {
        let palette = theme::palette();
        let field = self;
        let color = if field.enabled { field.color.unwrap_or(style::c(palette.document_text)) } else { style::disabled_text(&palette) };
        let text: SharedString = field.shown().into();
        let font = field.face();
        let run = TextRun { len: text.len(), font: font.clone(), color, background_color: None, underline: None, strikethrough: None, size: None };
        let runs = self.styled_runs(&text, run, &palette, g.scale_factor());
        let size_px = field.font_size;
        let lh = TextField::line_height_for(g.scale_factor(), size_px);
        let paragraphs: Vec<olo_interface::WrappedLine> = g.text_system().shape_text(text.clone(), px(size_px), &runs, Some(bounds.size.width), None).map(|l| l.into_vec()).unwrap_or_default();
        let (caret, caret_on) = (field.to_shown(field.caret()), field.caret_on && field.enabled);
        let selected = field.to_shown(field.selected.start)..field.to_shown(field.selected.end);
        let (marked, scroll) = (field.marked.clone(), field.scroll.get());
        // Laid out: where the caret is, and the scroll that keeps it in view.
        *field.paragraphs.borrow_mut() = paragraphs.clone();
        field.line_height.set(lh);
        field.drawn.set(Some(bounds));
        let caret_at = field.position_of(caret).unwrap_or_default();
        let content = field.content_height();
        let view = bounds.size.height;
        let mut scroll = scroll.min((content - view).max(px(0.0)));
        if caret_at.y < scroll {
            scroll = caret_at.y;
        } else if caret_at.y + lh > scroll + view {
            scroll = caret_at.y + lh - view;
        }
        let s = g.scale_factor();
        let scroll = px((f32::from(scroll) * s).round() / s);
        let tops = field.paragraph_tops();
        // The selection: each line it covers, from where it starts on that
        // line to where it ends.
        let mut bands = Vec::new();
        if !selected.is_empty() {
            for (k, p) in paragraphs.iter().enumerate() {
                let (start, top) = tops[k];
                let rows = row_starts(p);
                for (r, &rs) in rows.iter().enumerate() {
                    let re = rows.get(r + 1).copied().unwrap_or(p.len());
                    let (a, b) = (start + rs, start + re);
                    // (A line's end counts its newline, so a selection across
                    // paragraphs shows the break.)
                    let b_nl = if r + 1 == rows.len() && k + 1 < paragraphs.len() { b + 1 } else { b };
                    let (lo, hi) = (selected.start.max(a), selected.end.min(b_nl));
                    if lo > hi || (lo == hi && !(lo == a && hi < b_nl)) {
                        continue;
                    }
                    let left = p.unwrapped_layout.logical_x_for_index(rs);
                    let y = top + lh * r as f32;
                    for span in p.unwrapped_layout.x_ranges(lo - start..hi.min(b) - start) {
                        bands.push(Bounds::from_corners(point(span.start - left, y), point(span.end - left, y + lh)));
                    }
                    if hi > b {
                        let end = p.unwrapped_layout.x_for_index(re) - left;
                        bands.push(Bounds::from_corners(point(end, y), point(end + px(4.0), y + lh)));
                    }
                }
            }
        }
        let origin = point(bounds.origin.x, bounds.origin.y - scroll);
        g.with_content_mask(Some(ContentMask { bounds }), |g| {
            let ink = style::selection_behind(&palette, field.show_focus);
            for b in bands {
                style::fill_rect(g, Bounds { origin: point(origin.x + b.origin.x, origin.y + b.origin.y), size: b.size }, ink);
            }
            for (k, p) in paragraphs.iter().enumerate() {
                let _ = p.paint(point(origin.x, origin.y + tops[k].1), lh, olo_interface::TextAlign::Left, None, g);
            }
            if text.is_empty()
                && marked.is_none()
                && let Some(hint) = field.hint.shown_if_set()
            {
                // Drawn as the first row's text is (a shaped line, in its
                // height), so the first letter typed lands where the hint
                // was: drawn as a label (its capitals centred) it sat a device
                // pixel higher at 1.5×, and its line stood out of the field.
                // Wrapped as its text would be (`hint_rows`).
                let ink = field.hint_ink(&palette);
                let run = TextRun { len: hint.len(), font: font.clone(), color: ink, background_color: None, underline: None, strikethrough: None, size: None };
                let lines: Vec<olo_interface::WrappedLine> = g.text_system().shape_text(hint.clone(), px(size_px), &[run], Some(bounds.size.width), None).map(|l| l.into_vec()).unwrap_or_default();
                let mut top = origin.y;
                for line in &lines {
                    let _ = line.paint(point(origin.x, top), lh, olo_interface::TextAlign::Left, None, g);
                    // (Told to the review on the baseline its first line is drawn on, the
                    // device pixel at or above: told unsnapped, a hint level with the button
                    // beside it was "a pixel apart" from it at 1×.)
                    let baseline = style::paragraph_baseline(g, top, f32::from(lh), size_px, font.clone());
                    let whole = line.size(lh);
                    crate::review::text(
                        g,
                        // (Its first row's ascent to its last row's descent: one row is told as before.)
                        Bounds { origin: point(origin.x, baseline - line.ascent()), size: size(whole.width, whole.height - lh + line.ascent() + line.descent()) },
                        baseline,
                        &hint,
                        size_px,
                    );
                    top += whole.height;
                }
            }
            if field.show_focus && selected.is_empty() && caret_on {
                let line = g.text_system().shape_line(
                    SharedString::from(" "),
                    px(size_px),
                    &[TextRun { len: 1, font: font.clone(), color, background_color: None, underline: None, strikethrough: None, size: None }],
                    None,
                );
                let h = line.ascent + line.descent;
                // (Spaces after a row's last word hang past its edge; the
                // caret among them stays at the edge.)
                let x = style::snap_coord(g, (origin.x + caret_at.x).min(bounds.right() - style::hairline(g)));
                let y = style::snap_coord(g, origin.y + caret_at.y + (lh - h) / 2.0);
                style::fill_rect(g, Bounds { origin: point(x, y), size: size(style::hairline(g), h) }, style::c(palette.navigation_base));
            }
        });
        self.scroll.set(scroll);
    }
}

/// `cut` (`text` cut short with "…" where it would run past its field)
/// cut a little shorter where it ends inside a word, back to the last
/// whole one: a list of names ended "…, cmake, g…", a letter of the next
/// name and no more. As it is where no word began lately (a path, one
/// long word), or nothing would be left.
fn whole_words(text: &str, cut: SharedString) -> SharedString {
    let Some(kept) = cut.strip_suffix('…') else { return cut };
    let inside = kept.chars().next_back().is_some_and(char::is_alphanumeric) && text.get(kept.len()..).and_then(|rest| rest.chars().next()).is_some_and(char::is_alphanumeric);
    if !inside {
        return cut;
    }
    match kept.char_indices().rev().take(16).find(|(_, c)| c.is_whitespace()) {
        Some((at, _)) if !kept[..at].trim_end_matches([',', ';', ':', ' ']).is_empty() => format!("{}…", kept[..at].trim_end_matches([',', ';', ':', ' '])).into(),
        _ => cut,
    }
}

/// Where each line of a wrapped paragraph starts (bytes in it).
fn row_starts(p: &WrappedLine) -> Vec<usize> {
    let layout = &p.unwrapped_layout;
    std::iter::once(0).chain(p.wrap_boundaries().iter().map(|b| layout.runs[b.run_ix].glyphs[b.glyph_ix].index)).collect()
}

/// A field with its `font_size` and so on set, made a view its maker
/// owns.
pub fn text_field<V: View>(cx: &mut Cx<V>, build: impl FnOnce(TextField) -> TextField) -> Child<TextField> {
    cx.new_view(|_| build(TextField::new()))
}

#[cfg(test)]
mod whole_words_tests;

/// The idle line and the editor use different byte positions after a
/// middle ellipsis. The suffix still needs to take clicks and selections.
#[derive(Clone, Copy)]
struct PathGap {
    start: usize,
    end: usize,
}

impl PathGap {
    fn fit(full: &str, fits: impl Fn(&str) -> bool) -> (String, Self) {
        let (shown, range) = style::fit_name_with_gap(full, fits);
        (shown, Self { start: range.start, end: range.end })
    }

    fn original(self, at: usize) -> usize {
        if at <= self.start { at } else { self.end + at.saturating_sub(self.start + '…'.len_utf8()) }
    }

    fn visible(self, at: usize, end: bool) -> usize {
        if at <= self.start {
            at
        } else if at < self.end && !end {
            self.start
        } else {
            self.start + '…'.len_utf8() + at.saturating_sub(self.end)
        }
    }
}

#[cfg(test)]
mod input_method_tests;

#[cfg(test)]
mod language_tests {
    use super::*;
    use crate::{lint, search::SearchField};

    struct Form {
        draft: Child<TextField>,
        empty: Child<TextField>,
        search: Child<SearchField>,
    }

    impl View for Form {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let row = |field| div().w_full().h(px(36.)).child(field);
            div().size_full().flex().flex_col().child(row(self.draft.element())).child(row(self.empty.element())).child(row(self.search.element()))
        }
    }

    #[test]
    fn a_narrow_field_distinguishes_compact_hint_keys_from_app_text() {
        const FULL: &str = "Find a command or key…";
        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let window = crate::open_window(crate::WindowOptions::new("Commands", 96., 32.), |_| TextField::new().name("Find").hint(FULL).compact_hint("Command"));
            let painted = |language: &'static str| {
                window.with(move |cx| {
                    crate::words::set(language);
                    cx.refresh();
                });
                let ink = lint::drawn(&window, crate::review::drawn_text);
                assert_eq!(ink.len(), 1, "{ink:?}");
                ink.into_iter().next().unwrap().label
            };
            assert_eq!(painted("de"), "Befehl");
            assert_eq!(painted("en"), "Command");

            // Both sources change while the English wording stays the same.
            window.update(|field, cx| field.set_hints(FULL.to_owned(), "Command".to_owned(), cx));
            assert_eq!(painted("de"), "Command");
            assert_eq!(painted("en"), "Command");
            window.update(|field, cx| field.set_hints(FULL, "Command", cx));
            assert_eq!(painted("de"), "Befehl");

            // Replacing the hint during composition clears the short alternative.
            let edit = lint::drawn(&window, |cx| {
                cx.update_main_view(|field: &mut TextField, cx| {
                    cx.focus();
                    field.set_marked_text("ä", cx);
                    field.set_hint(FULL, cx);
                    let edit = (field.text().to_owned(), field.selection(), field.is_composing());
                    field.delete_marked_text(cx);
                    edit
                })
                .unwrap()
            });
            assert_eq!(edit, ("ä".to_owned(), 2..2, true));
            assert!(painted("de").starts_with("Befehl "));
            window.close();
        });
    }

    #[test]
    fn changing_language_updates_field_names_and_hints_without_replacing_the_draft() {
        crate::test_language::in_language("de", || {
            let _lint = lint::Lint::new();
            let window = crate::open_window(crate::WindowOptions::new("Fields", 320., 128.), |cx| Form {
                draft: text_field(cx, |f| f.name("Find").with_text("Save café")),
                empty: text_field(cx, |f| f.name("Message").hint("Replace with").multiline(true).font_size(13.)),
                search: crate::search::search_field(cx, "Search"),
            });
            window.update(|form, cx| form.draft.update(cx, |f, cx| f.set_selection(0..4, cx)));
            for (language, find, name, hint, search) in
                [("de", "Suchen", "Nachricht", "Ersetzen durch", "Suchen"), ("en", "Find", "Message", "Replace with", "Search"), ("de", "Suchen", "Message", "Replace with", "Suchen")]
            {
                window.with(move |cx| {
                    crate::words::set(language);
                    cx.refresh();
                });
                let (names, ink, (selection, rows)) = lint::drawn(&window, |cx| {
                    let fields = crate::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "TextInput").collect::<Vec<_>>();
                    let state = cx
                        .update_main_view(|form: &mut Form, cx| {
                            let width = style::text_width("Replace with", 13., style::ui_font(olo_interface::FontWeight::NORMAL)) + px(1.);
                            (form.draft.read(cx).selection(), form.empty.read(cx).rows_at(width))
                        })
                        .unwrap();
                    (fields, crate::review::drawn_lines(cx), state)
                });
                assert_eq!(names.len(), 3);
                assert_eq!(names[0].value.as_deref(), Some("Save café"));
                assert_eq!(selection, 0..4);
                assert_eq!(rows, if hint == "Ersetzen durch" { 2 } else { 1 }, "wrapped height of {hint}");
                assert_eq!(names.iter().map(|n| n.name.as_deref().unwrap()).collect::<Vec<_>>(), [find, name, search]);
                for expected in [hint, search] {
                    assert!(ink.iter().any(|(text, _, _)| text == expected), "missing {expected} in {ink:?}");
                }
                if language == "en" {
                    // Same visible strings, now supplied as data.
                    window.update(|form, cx| {
                        form.empty.update(cx, |f, cx| {
                            f.set_name("Message".to_owned(), cx);
                            f.set_hint("Replace with".to_owned(), cx);
                        })
                    });
                }
            }
            window.close();
        });
    }
}
