//! BAlert: a darker stripe down the left with the icon straddling it,
//! the content in a column beside it, and the buttons along the bottom
//! right (the last the default). For alerts with fields (a password),
//! [`Conversation`] keeps PAM's side of it and [`ConversationField`]
//! shows it.
//!
//! An alert a window opens ([`open_alert`]) is on that window's looper:
//! its answer is handed to the window at once (`cx.msg_with(..)` makes
//! the handler), and it closes with it. One the program opens with no
//! window of its own to ask from ([`open_app_alert`]) is on a looper of
//! its own, and answers from there.

use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use olo_interface::{
    Bounds, Child, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, LocalWindow, MouseDownEvent, ParentElement, SharedString, Styled as _, View, WindowCx,
    WindowHandle, WindowId, canvas, div, point, px, size,
};
use olo_kit_base::metrics as m;
use smallvec::SmallVec;

use super::{StringView, TextControl, TextField};
use crate::{icons, style, theme};

pub mod save_all;

/// Width of a BAlert window, and of its tinted stripe down the left.
pub const ALERT_WIDTH: f32 = 380.0;
const ALERT_STRIPE: f32 = 30.0;
/// The size of an alert's icon.
pub const ALERT_ICON: f32 = 32.0;
/// The text column: from the stripe's edge, past the icon over it.
pub const ALERT_TEXT_X: f32 = ALERT_STRIPE + ALERT_ICON / 2.0 + m::WINDOW_INSET;

/// The backdrop of an alert: the stripe with `icon` straddling it, what
/// it holds in the column beside it (top down, within the window's
/// margins).
pub struct AlertFrame {
    icon: SharedString,
    children: SmallVec<[Element; 8]>,
    lower: f32,
}

impl AlertFrame {
    pub fn new(icon: impl Into<SharedString>) -> AlertFrame {
        AlertFrame { icon: icon.into(), children: SmallVec::new(), lower: 0.0 }
    }

    /// Its icon and what it holds begun `points` lower than an alert's
    /// own margin; the stripe still runs from its top. For an alert
    /// that is a page of something (a tab's panel) whose other pages
    /// begin lower than a window's margin: its first line where theirs
    /// is, so nothing jumps as the page becomes a question and back
    /// (Rex's Host window's Tweaks, Opus's look, 2026-11-27).
    pub fn lower(mut self, points: f32) -> Self {
        self.lower = points;
        self
    }
}

impl ParentElement for AlertFrame {
    fn extend(&mut self, elements: impl IntoIterator<Item = Element>) {
        self.children.extend(elements);
    }
}

impl IntoElement for AlertFrame {
    fn into_element(self) -> Element {
        let icon = self.icon.clone();
        let lower = self.lower;
        let backdrop = canvas(move |g, b| {
            let p = theme::palette();
            let stripe = Bounds::from_corners(b.origin, point(b.left() + px(ALERT_STRIPE), b.bottom()));
            style::fill_rect(g, stripe, style::c(stripe_ground(&p)));
            if !icon.is_empty() {
                // (Its art's top level with the first line's capitals, a
                // margin down: the icon's picture has room above its art,
                // and set by its box it stood that much lower than the
                // title's capitals, `icons::headroom`.)
                let s = g.scale_factor();
                let Some(rows) = icons::paint_headroom(g, &icon, (ALERT_ICON * s).round() as u32) else { return };
                let room = rows as f32 / s;
                let top = style::snap_coord(g, b.top() + px(m::WINDOW_INSET + lower - room));
                let at = Bounds { origin: point(b.left() + px(ALERT_STRIPE - ALERT_ICON / 2.0), top), size: size(px(ALERT_ICON), px(ALERT_ICON)) };
                icons::paint(g, at, &icon);
            }
        })
        .paint_key(style::key((&self.icon, lower.to_bits())))
        .absolute()
        .inset_0();
        // (What it holds is laid out in the frame, not over it, so the
        // frame is as tall as it needs: a window that follows what it
        // shows, `WindowOptions::fits_content`, grows with a form's
        // fields. In a taller window it fills it.)
        // Keep the stripe behind the icon and the text in its own
        // column, including when this frame starts lower on a page.
        let gap = |w: f32, h: f32| div().w(px(w)).h(px(h)).flex_shrink_0();
        let column = div().flex_1().min_w_0().flex().flex_col().child(gap(0.0, m::WINDOW_INSET + lower)).children(self.children).child(gap(0.0, m::WINDOW_INSET));
        div().relative().size_full().flex().child(backdrop).child(gap(ALERT_TEXT_X, 0.0)).child(column).child(gap(m::WINDOW_INSET, 0.0))
    }
}

/// The stripe down an alert's left: a step darker than the panel, in a
/// dark look towards the well of an empty bar and as far from the panel
/// by contrast as the light look's step (1.25 to 1 each). (A step
/// darker by the light look's shade was 1.1 to 1 by night, "a shadow you
/// have to look for": Opus 5.5's look at Preferences' alerts,
/// 2026-11-24; lifted a step instead, lighter than the alert, the icon
/// over its edge lost its footing, the stripe "only a couple of percent"
/// from the panel: Opus's look, 2026-11-29.)
fn stripe_ground(p: &olo_theme::Palette) -> olo_theme::Rgba {
    if p.mode == olo_theme::ThemeMode::Dark { olo_theme::mix(p.panel_background, olo_theme::BLACK, 0.45) } else { p.shade(p.panel_background, 1.1) }
}

/// Buttons along the bottom right, in reading order (the default last),
/// as BeOS sets them.
pub fn button_row() -> Element {
    div().flex().flex_row().justify_end().items_center().gap(px(m::SPACING + 2.0))
}

/// A bold title with the capitals level with the icon's first visible
/// row, as in an ordinary alert. A wrapped heading starts there too.
pub fn alert_title(text: impl Into<SharedString>) -> super::StringView {
    super::StringView::new(text).bold(true).height(m::LABEL_ROW).raised(MESSAGE_RISE)
}

/// What a password alert can be answered with besides typing, said under
/// its field (sudo's window, the polkit agent): a finger on the
/// fingerprint sensor (PAM listening for it), a touch of a security key
/// set up, and whether the password can be typed now or only once the
/// sensor gives up. None: only typing.
pub fn ways_in(finger: bool, key: bool, typing: bool) -> Option<&'static str> {
    Some(match (finger, key, typing) {
        (true, true, true) => WAYS_IN[0],
        (true, true, false) => WAYS_IN[1],
        (true, false, true) => WAYS_IN[2],
        (true, false, false) => WAYS_IN[3],
        (false, true, _) => WAYS_IN[4],
        (false, false, _) => return None,
    })
}

/// Every note [`ways_in`] gives, to tell its own from PAM's messages.
pub const WAYS_IN: [&str; 5] = [
    "Touch the fingerprint sensor or your security key, or type your password.",
    "Touch the fingerprint sensor or your security key, or wait to type your password.",
    "Touch the fingerprint sensor, or type your password.",
    "Touch the fingerprint sensor, or wait to type your password.",
    // (olo_fido::TOUCH_OR_TYPE, as Passwords says it.)
    "Touch your security key, or type your password.",
];

/// Where a password alert's conversation with PAM is (polkit's helper,
/// sudo): what it asks and what it last said. The answer is typed in a
/// [`TextField`] (a password one) beside it.
#[derive(Default)]
pub struct Conversation {
    /// PAM is waiting for an answer: (prompt, echo).
    pub prompt: Option<(String, bool)>,
    /// The latest message from PAM ("Place your finger on the reader").
    pub info: String,
    pub error: String,
    /// An answer is with PAM.
    pub checking: bool,
}

impl Conversation {
    /// An answer can be typed.
    pub fn ready(&self) -> bool {
        self.prompt.is_some() && !self.checking
    }

    /// PAM asks (again).
    pub fn ask(&mut self, prompt: String, echo: bool) {
        self.checking = false;
        self.prompt = Some((prompt, echo));
    }

    /// The answer has gone to PAM: Checking… until it says.
    pub fn sent(&mut self) {
        self.prompt = None;
        self.checking = true;
        self.error.clear();
        self.info.clear();
    }

    /// The field's label: PAM's prompt, ending in a colon.
    pub fn label(&self) -> String {
        self.prompt.as_ref().map_or_else(
            || crate::words::tr("Password:").to_owned(),
            |(t, _)| {
                let t = t.trim();
                if t.ends_with([':', '：']) { t.to_owned() } else { format!("{t}:") }
            },
        )
    }

    /// What shows under the field: Checking…, an error, or PAM's message,
    /// and whether it's an error.
    pub fn note(&self) -> Option<(String, bool)> {
        if self.checking {
            Some((crate::words::tr("Checking…").to_owned(), false))
        } else if !self.error.is_empty() {
            Some((self.error.clone(), true))
        } else if !self.info.is_empty() {
            Some((self.info.clone(), false))
        } else {
            None
        }
    }
}

/// A password alert's answer field. A prompt that outgrows the label
/// column wraps above the field. Notes and errors wrap below it.
pub struct ConversationField {
    field: TextControl,
    prompt_above: Option<StringView>,
    note: Option<(String, bool)>,
}

impl ConversationField {
    /// The answer typed in `field`; keep `field` enabled only while
    /// `conv.ready()` and a password unless PAM's prompt echoes.
    pub fn new(cx: &WindowCx, conv: &Conversation, field: &Child<TextField>, divider: f32) -> ConversationField {
        let prompt = conv.label();
        let answer = TextControl::new(cx, field);
        let (answer, prompt_above) = if TextControl::label_room(&prompt) <= divider {
            (answer.label(prompt).divider(divider), None)
        } else {
            let prompt = StringView::new(prompt).wrap(true).dim(!field.read(cx).enabled());
            (answer, Some(prompt))
        };
        Self { field: answer, prompt_above, note: conv.note() }
    }

    /// A note of the alert's own instead (the passwords don't match).
    pub fn note(mut self, note: Option<(String, bool)>) -> Self {
        if note.is_some() {
            self.note = note;
        }
        self
    }
}

impl IntoElement for ConversationField {
    fn into_element(self) -> Element {
        let p = theme::palette();
        let mut col = div().w_full().flex().flex_col().gap(px(m::SPACING));
        if let Some(prompt) = self.prompt_above {
            col = col.child(prompt);
        }
        col = col.child(self.field);
        if let Some((note, error)) = self.note {
            let color = if error { style::failure_ink(&p, p.panel_background) } else { style::disabled_text(&p) };
            col = col.child(StringView::new(note).wrap(true).color(color));
        }
        col
    }
}

/// A paragraph wrapped to the width it's given, in the plain font (an
/// alert's message, a description). (Agents read it as a label: text
/// says what it is.)
pub fn paragraph(text: impl Into<SharedString>) -> Element {
    plain_paragraph(crate::words::of(text))
}

fn plain_paragraph(text: impl Into<SharedString>) -> Element {
    div().relative().w_full().line_height(olo_interface::relative(style::LINE_HEIGHT)).child(text.into())
}

/// How far an alert's explanation is under its question ([`message`]), and its parts apart
/// where it lists ([`explanation`]).
const QUESTION_GAP: f32 = 8.0;

/// A line of an alert's explanation that is an item of a list: what it begins with (its
/// indent and its mark, "• " or "– ") and its text.
fn list_item(line: &str) -> Option<(&str, &str)> {
    let text = line.trim_start_matches(' ');
    let mark = ["• ", "– "].into_iter().find(|mark| text.starts_with(mark))?;
    Some(line.split_at(line.len() - text.len() + mark.len()))
}

/// Whether `text` lists ([`list_item`]).
fn lists(text: &str) -> bool {
    text.split('\n').any(|line| list_item(line).is_some())
}

/// How wide an item's indent and mark are: its text begins there.
fn lead_width(lead: &str) -> f32 {
    style::text_width_app(lead, style::PLAIN_SIZE, &style::ui_font(FontWeight::NORMAL)).ceil()
}

/// An alert's explanation: a [`paragraph`]; where it lists (a line beginning "• " or "– ",
/// indented or not: a prune's parts, the files a removal takes), each item's text wraps under
/// itself, not under its mark, and an empty line is [`QUESTION_GAP`] between its parts.
fn explanation(text: &str, paragraph: fn(String) -> Element) -> Element {
    if !lists(text) {
        return paragraph(text.to_owned());
    }
    let line = || div().relative().line_height(olo_interface::relative(style::LINE_HEIGHT));
    let mut column = div().w_full().flex().flex_col();
    for each in text.split('\n') {
        column = column.child(match list_item(each) {
            Some((lead, item)) => div()
                .w_full()
                .flex()
                .flex_row()
                .child(line().w(px(lead_width(lead))).flex_shrink_0().whitespace_nowrap().child(lead.to_owned()))
                .child(line().flex_1().min_w_0().child(item.to_owned()))
                .into_element(),
            None if each.is_empty() => div().h(px(QUESTION_GAP)).flex_shrink_0().into_element(),
            None => paragraph(each.to_owned()),
        });
    }
    column.into_element()
}

/// The height of [`explanation`] wrapped to `width`.
fn explanation_height(text: &str, width: f32) -> f32 {
    let rows = |line: &str, width| wrapped_rows(line, width, FontWeight::NORMAL);
    if !lists(text) {
        return (rows(text, width) as f32 * style::PLAIN_SIZE * style::LINE_HEIGHT).ceil();
    }
    let (mut lines, mut gaps) = (0, 0);
    for each in text.split('\n') {
        match list_item(each) {
            Some((lead, item)) => lines += rows(item, width - lead_width(lead)),
            None if each.is_empty() => gaps += 1,
            None => lines += rows(each, width),
        }
    }
    (lines as f32 * style::PLAIN_SIZE * style::LINE_HEIGHT + gaps as f32 * QUESTION_GAP).ceil()
}

/// A question in bold, wrapped to the width it's given: the first part of a [`message`], and
/// the title of a dialog that sets its own text out where that is too long for the one line
/// of [`alert_title`].
pub fn question(text: impl Into<SharedString>) -> Element {
    div().relative().w_full().line_height(olo_interface::relative(style::LINE_HEIGHT)).font_weight(FontWeight::BOLD).child(text.into())
}

/// The height of [`question`] wrapped to `width`.
pub fn question_height(text: &str, width: f32) -> f32 {
    let lines = wrapped_rows(text, width, FontWeight::BOLD);
    (lines as f32 * style::PLAIN_SIZE * style::LINE_HEIGHT).ceil()
}

/// An alert's message: where it is a question and what it means, a blank
/// line between ("Restart the Window Server?\n\nThe screen goes blank
/// …"), the question in bold and the rest under it, [`QUESTION_GAP`]
/// apart, as a person reads the question first; otherwise a
/// [`paragraph`]. (Both at one size, the question read as the first line
/// of a paragraph: Opus's look at About's Software Update. Only the
/// alert's: a paragraph's text elsewhere, an answer in the palette, has
/// paragraphs of its own.)
pub fn message(text: impl Into<SharedString>) -> Element {
    let text = crate::words::of(text);
    // The report saw the whole translated alert. Mark the two parts
    // here so protected messages never enter the report.
    if crate::words::was_said(&text)
        && let Some((asked, rest)) = text.split_once("\n\n")
    {
        crate::words::said(asked);
        crate::words::said(rest);
    }
    message_body(&text, paragraph)
}

fn message_body(text: &str, paragraph: fn(String) -> Element) -> Element {
    match text.split_once("\n\n") {
        Some((asked, rest)) => div().w_full().flex().flex_col().child(question(asked.to_owned())).child(div().h(px(QUESTION_GAP)).flex_shrink_0()).child(explanation(rest, paragraph)).into_element(),
        None => explanation(text, paragraph),
    }
}

/// The height of [`message`] wrapped to `width`.
pub fn message_height(text: &str, width: f32) -> f32 {
    match text.split_once("\n\n") {
        Some((asked, rest)) => question_height(asked, width) + QUESTION_GAP + explanation_height(rest, width),
        None => explanation_height(text, width),
    }
}

/// The height of `text` wrapped to `width` in the plain font, for sizing
/// a window before it opens.
pub fn paragraph_height(text: &str, width: f32) -> f32 {
    (lines_of(text, width) as f32 * style::PLAIN_SIZE * style::LINE_HEIGHT).ceil()
}

/// How many lines `text` takes wrapped to `width` in the plain font.
fn lines_of(text: &str, width: f32) -> usize {
    // Standalone labels use the fast width estimate unless a mark or
    // joiner needs its surrounding glyphs to give it the right width.
    if !text.is_ascii() && text.chars().any(|c| unicode_normalization::char::is_combining_mark(c) || matches!(c, '\u{200c}' | '\u{200d}')) {
        return wrapped_rows(text, width, FontWeight::NORMAL);
    }
    estimated_rows(text, width, FontWeight::NORMAL)
}

// Size an alert as it opens from the same runs and line breaks the
// text view uses. A difference of one glyph can add a whole blank row.
fn wrapped_rows(text: &str, width: f32, weight: FontWeight) -> usize {
    let run = olo_interface::TextRun { len: text.len(), font: style::ui_font(weight), color: Default::default(), background_color: None, underline: None, strikethrough: None, size: None };
    match olo_interface::thread_text_system().shape_text(text.to_owned().into(), px(style::PLAIN_SIZE), &[run], Some(px(width)), None) {
        Ok(lines) => lines.iter().map(|line| line.wrap_boundaries().len() + 1).sum::<usize>().max(1),
        Err(_) => estimated_rows(text, width, weight),
    }
}

fn estimated_rows(text: &str, width: f32, weight: FontWeight) -> usize {
    let font = style::ui_font(weight);
    let mut wrapper = olo_interface::text_system().line_wrapper(font, px(style::PLAIN_SIZE));
    text.split('\n').map(|line| 1 + wrapper.wrap_line(&[olo_interface::LineFragment::text(line)], px(width)).count()).sum()
}

/// How wide an alert with `buttons` side by side must be (at least
/// [`ALERT_WIDTH`]): long labels widen it rather than run off its left.
pub fn alert_width(buttons: &[&str]) -> f32 {
    let font = style::ui_font(FontWeight::NORMAL);
    let each = |label: &str| ((style::text_width_app(label, style::PLAIN_SIZE, &font) + 2.0 * m::CONTROL_PAD).max(m::BUTTON_MIN_WIDTH) / 2.0).ceil() * 2.0;
    row_width(buttons.iter().map(|b| each(b)))
}

/// How wide an alert whose buttons are `widths` side by side must be.
fn row_width(widths: impl ExactSizeIterator<Item = f32>) -> f32 {
    let gaps = (m::SPACING + 2.0) * widths.len().saturating_sub(1) as f32;
    // (The default one, the last, with its ring's room either side.)
    let row = widths.sum::<f32>() + gaps + 2.0 * super::DEFAULT_RING;
    ((ALERT_TEXT_X + row + m::WINDOW_INSET).ceil()).max(ALERT_WIDTH)
}

/// How wide each of the kit's alert's buttons is: as wide as the widest,
/// as BeOS's BAlert could set them (`B_WIDTH_FROM_WIDEST`): Cancel, Don't
/// Save and Save were 80, 83 and 80 points, a row of near misses (Opus's
/// look, 2026-11-28).
fn alert_button_width(buttons: &[&str]) -> f32 {
    buttons.iter().map(|b| super::button_width(b, false)).fold(0.0, f32::max)
}

/// An alert's buttons in a row: right-aligned in reading order, the last
/// the default; with three or more, the first (Cancel, Don’t Save, Deny)
/// set apart at the text's left edge and the room between it and the
/// rest, as Haiku's BAlert and a Mac's alerts set a third button ("Align
/// Deny's left edge exactly with the text's left edge. Keep [the others]
/// as a right-aligned pair … and let the free space fall between Deny
/// and that pair": Opus 5.5's look at Passwords' approvals, 2026-11-24).
fn alert_buttons(buttons: impl IntoIterator<Item = Element>) -> Element {
    let mut buttons: Vec<Element> = buttons.into_iter().collect();
    if buttons.len() < 3 {
        return button_row().children(buttons);
    }
    let rest = buttons.split_off(1);
    let first = buttons.pop().expect("three or more");
    div().flex().flex_row().items_center().child(first).child(div().flex_1().min_w(px(m::SPACING + 2.0))).child(button_row().children(rest))
}

/// How far an alert's message is raised into its top margin, so its
/// first line's capitals stand a margin below the alert's top, level
/// with its icon's top: a line of text has that much above its capitals
/// (measured 3 pt at 1×, 1.5× and 2× in the plain size), and the margin
/// measured to the line's box left the question 19 pt down against 16
/// under the buttons (Opus 5.5, 2026-11-24: "the margin above the
/// question is 20 pt but the margin below the buttons is 15 pt. Make
/// both 16 pt").
const MESSAGE_RISE: f32 = 3.0;
/// How far the default button's ring reaches past its row: the room
/// kept under the row for it, so the ring, the lowest thing drawn,
/// stands a margin above the alert's foot (it stood 13 pt above).
const DEFAULT_RING: f32 = 3.0;

/// Which of an alert's buttons Escape takes: the one that cancels
/// ("Cancel", as the app names it, before it is said in the person's
/// language), wherever it stands; the first where none does.
fn escape_of(buttons: &[&str]) -> usize {
    buttons.iter().position(|b| *b == "Cancel").unwrap_or(0)
}

/// How tall an alert of `width` with `message` must be.
pub fn alert_height(message: &str, width: f32) -> f32 {
    let text = message_height(message, width - ALERT_TEXT_X - m::WINDOW_INSET);
    // (The message raised by what its row's ring takes below: the same height as before.)
    (m::WINDOW_INSET + (text - MESSAGE_RISE).max(ALERT_ICON) + m::WINDOW_INSET + m::CONTROL_HEIGHT + DEFAULT_RING + m::WINDOW_INSET).ceil()
}

/// Who an alert's answer goes to.
#[derive(Clone)]
enum Chosen {
    /// The window that opened it (on this looper), handed as its
    /// handlers are.
    Owner(WindowId, Rc<dyn Fn(&Option<usize>, &mut WindowCx)>),
    /// The program (from the alert's own looper).
    App(Arc<dyn Fn(Option<usize>) + Send + Sync>),
    /// The question and its paragraphs must stay out of word audits.
    Protected(Arc<dyn Fn(Option<usize>) + Send + Sync>),
}

/// An alert that answers itself unless answered in time
/// ([`open_timed_alert`]): new display settings, put back unless kept.
#[derive(Clone)]
pub struct Timeout {
    /// When it answers itself. Set it later to give more time (what it
    /// asks about changed again while it asked).
    pub at: Rc<std::cell::Cell<Instant>>,
    /// The button it answers with then.
    pub choice: usize,
    /// The line under the message, given the seconds left (whole, rounded
    /// up): "Reverting in 12 seconds."
    pub says: Rc<dyn Fn(u64) -> String>,
}

impl Timeout {
    /// The seconds left now, rounded up (0: time's up).
    fn left(&self) -> u64 {
        let left = self.at.get().saturating_duration_since(Instant::now());
        left.as_millis().div_ceil(1000) as u64
    }
}

/// An alert's window: its message and buttons.
pub struct Alert {
    icon: SharedString,
    message: SharedString,
    message_changed: bool,
    wording: Option<Box<AlertWording>>,
    buttons: Vec<SharedString>,
    on_choose: Chosen,
    /// The alert has the keyboard (its keys: Escape, and Return for its
    /// default button).
    focus: FocusHandle,
    /// Answered (or closed): later clicks and keys do nothing.
    done: bool,
    /// It answers itself in time, and a wake for its next second is set.
    timeout: Option<Timeout>,
    ticking: bool,
    /// The button Escape takes (the first, usually Cancel; where the
    /// default is the safe answer, as Deny beside Delete, that one).
    escape: usize,
    /// The [`AlertChain`] it opened in, and its own window: it leaves the
    /// chain's alerts as it goes, however it goes.
    chain: Option<(AlertChain, WindowId)>,
    /// The button that answers and leaves the alert open
    /// ([`open_alert_keeping`]: Copy Link beside OK).
    keeps: Option<usize>,
    /// Another program asks, so the person may not have seen it yet.
    hold: Option<Hold>,
}

/// How long a question from another program must have been in front, with
/// no key or mouse button pressed, before its buttons work.
const HOLD: Duration = Duration::from_secs(1);

/// A question from another program can open while the person types or
/// clicks somewhere else. Return in a terminal once allowed another host
/// to use Passwords that way, and a double click on one question also
/// answered the one under it.
#[derive(Default)]
struct Hold {
    /// When its buttons work. None while another window has the keyboard.
    until: Option<Instant>,
    /// Its buttons work.
    over: bool,
    /// A wake for `until` is set.
    waking: bool,
    /// Tab was the last key, then.
    tab: Option<Instant>,
}

struct AlertWording {
    language: &'static str,
    title: &'static str,
    buttons: Vec<&'static str>,
    message: Box<dyn Fn() -> String>,
}

impl Drop for Alert {
    fn drop(&mut self) {
        let Some((chain, me)) = self.chain.take() else { return };
        let mut c = chain.0.lock().unwrap_or_else(|e| e.into_inner());
        match c.opened.iter().position(|h| h.id() == me) {
            Some(i) => {
                c.opened.remove(i);
            }
            // (Its set still opening: left out as it finishes.)
            None => c.dropped.push(me),
        }
    }
}

/// What an alert is told.
#[derive(Clone)]
pub enum AlertMessage {
    /// A button was chosen.
    Choose(usize),
    /// A second of its countdown is up.
    Tick,
    /// Its buttons may work now.
    Held,
}

impl Alert {
    /// Keep the text of this question in the desktop language. Use the
    /// original title and button keys, in order. Capture the names and
    /// counts being reviewed when opening the alert, so a change of
    /// language cannot substitute a different selection.
    pub fn follow_language(&mut self, title: &'static str, buttons: &[&'static str], message: impl Fn() -> String + 'static) {
        self.wording = Some(Box::new(AlertWording { language: crate::words::current().code, title, buttons: buttons.to_vec(), message: Box::new(message) }));
    }

    /// Replace this alert's text while leaving its buttons and keyboard focus in place.
    pub fn set_message(&mut self, message: String, cx: &mut Cx<Self>) {
        if self.message.as_ref() != message.as_str() {
            self.message = message.into();
            self.message_changed = true;
            cx.invalidate();
        }
    }

    /// Refresh a running alert after a language change. Keep each original
    /// action in its slot so a key or click still answers the same question.
    pub fn refresh_labels(&mut self, title: &'static str, buttons: &[&'static str], cx: &mut Cx<Self>) {
        let shown = cx.window_title();
        if self.done || buttons.len() != self.buttons.len() || escape_of(buttons) != self.escape {
            return;
        }
        let title_changed = shown.as_str() != crate::words::tr(title);
        let labels_changed = buttons.iter().zip(&self.buttons).any(|(&key, label)| label.as_str() != crate::words::tr(key));
        if !title_changed && !labels_changed {
            return;
        }
        if !crate::words::matches_loaded(title, shown.as_str()) || buttons.iter().zip(&self.buttons).any(|(&key, label)| !crate::words::matches_loaded(key, label.as_str())) {
            return;
        }
        cx.set_window_title(crate::words::tr(title));
        self.buttons = buttons.iter().map(|&key| SharedString::new(crate::words::tr(key))).collect();
        cx.invalidate();
    }

    /// Whether the buttons wait until the question has been in front for a
    /// moment with no key or mouse button pressed. [`open_access_alert`] and the protected
    /// alerts that open over no window of the program start that way. Turn
    /// it off for a question that the person's own action opened.
    pub fn hold(&mut self, on: bool, cx: &mut Cx<Self>) {
        self.hold = on.then(Hold::default);
        if on && cx.is_window_active() {
            self.hold_again(cx);
        }
        cx.invalidate();
    }

    /// Start the wait from the beginning.
    fn hold_again(&mut self, cx: &mut Cx<Self>) {
        let Some(hold) = &mut self.hold else { return };
        hold.until = Some(Instant::now() + HOLD);
        if std::mem::take(&mut hold.over) {
            cx.invalidate();
        }
        if !std::mem::replace(&mut hold.waking, true) {
            cx.after(HOLD, AlertMessage::Held);
        }
    }

    /// Take a key that was meant for another window. Once the buttons
    /// work, only the keys that choose one of them are this question's. An
    /// arrow isn't: Up and Return repeat a command in a terminal. Nor are
    /// Tab and a quick Return, which complete a command there and run it.
    fn hold_key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let Some(hold) = &mut self.hold else { return };
        let key = e.keystroke.key.as_str();
        let tab = std::mem::replace(&mut hold.tab, (key == "tab").then(Instant::now));
        let chooses = match key {
            "enter" | "space" => tab.is_none_or(|tab| tab.elapsed() >= HOLD / 2),
            _ => matches!(key, "tab" | "escape"),
        };
        if !hold.over || e.is_held || !chooses {
            self.hold_again(cx);
            cx.stop_propagation();
        }
    }

    /// Someone who clicks again and again where a button comes up hasn't
    /// read the question.
    fn hold_click(&mut self, _: &MouseDownEvent, cx: &mut Cx<Self>) {
        if self.hold.as_ref().is_some_and(|hold| !hold.over) {
            self.hold_again(cx);
        }
    }

    fn choose(&mut self, choice: Option<usize>, cx: &mut Cx<Self>) {
        if std::mem::replace(&mut self.done, true) {
            return;
        }
        self.answer(choice, cx);
        cx.close_window();
    }

    /// Says what was chosen to whoever asked (the window that opened it
    /// once this is done with: it may open another).
    fn answer(&self, choice: Option<usize>, cx: &mut Cx<Self>) {
        match self.on_choose.clone() {
            Chosen::Owner(owner, f) => cx.looper().defer(move |looper| {
                olo_interface::with_window_on(looper, owner, |cx| f(&choice, cx));
            }),
            Chosen::App(f) | Chosen::Protected(f) => f(choice),
        }
    }

    /// A timed alert's line counting down, with a wake set for when it
    /// next changes (once a second while it's open, nothing between):
    /// time up, it answers itself.
    fn countdown(&mut self, cx: &mut Cx<Self>) -> Option<Element> {
        let t = self.timeout.clone()?;
        let left = t.left();
        if !self.ticking && !self.done {
            self.ticking = true;
            // Until the seconds left go down by one (or at once, time up).
            let wait = t.at.get().saturating_duration_since(Instant::now()).saturating_sub(Duration::from_secs(left.saturating_sub(1)));
            cx.after(wait, AlertMessage::Tick);
        }
        Some(div().pt(px(m::SPACING)).child(paragraph((t.says)(left.max(1)))))
    }
}

impl View for Alert {
    type Message = AlertMessage;

    fn message(&mut self, message: AlertMessage, cx: &mut Cx<Self>) {
        match message {
            AlertMessage::Choose(i) if self.keeps == Some(i) && !self.done => self.answer(Some(i), cx),
            AlertMessage::Choose(i) => self.choose(Some(i), cx),
            AlertMessage::Held => {
                let Some(hold) = &mut self.hold else { return };
                hold.waking = false;
                let Some(until) = hold.until else { return };
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    hold.over = true;
                    cx.invalidate();
                } else {
                    hold.waking = true;
                    cx.after(left, AlertMessage::Held);
                }
            }
            AlertMessage::Tick => {
                self.ticking = false;
                match &self.timeout {
                    Some(t) if t.left() == 0 => {
                        let choice = t.choice;
                        self.choose(Some(choice), cx)
                    }
                    _ => cx.invalidate(),
                }
            }
        }
    }

    /// The question above it may have closed under the same click.
    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if active {
            self.hold_again(cx);
        } else if let Some(hold) = &mut self.hold {
            (hold.until, hold.over) = (None, false);
            cx.invalidate();
        }
    }

    /// Closed from its tab: answered with nothing.
    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if !std::mem::replace(&mut self.done, true) {
            self.answer(None, cx);
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if let Some(mut wording) = self.wording.take_if(|w| w.language != crate::words::current().code) {
            wording.language = crate::words::current().code;
            self.refresh_labels(wording.title, &wording.buttons, cx);
            self.set_message((wording.message)(), cx);
            self.wording = Some(wording);
            let labels: Vec<_> = self.buttons.iter().map(SharedString::as_str).collect();
            let each = alert_button_width(&labels);
            crate::set_fitted_width(cx, row_width(labels.iter().map(|_| each)), None);
        }
        let n = self.buttons.len();
        let labels: Vec<&str> = self.buttons.iter().map(|b| b.as_ref()).collect();
        let each = alert_button_width(&labels);
        let ready = self.hold.as_ref().is_none_or(|hold| hold.over);
        // (Return takes the last: the window's default button.)
        let row = alert_buttons(
            self.buttons
                .iter()
                .enumerate()
                .map(|(i, label)| super::Button::new(label.clone()).min_width(each).default(i + 1 == n).enabled(ready).on_click(cx.msg(AlertMessage::Choose(i))).into_element()),
        );
        let countdown = self.countdown(cx);
        let body = if matches!(self.on_choose, Chosen::Protected(_)) { message_body(&self.message, plain_paragraph) } else { message(self.message.clone()) };
        let spare = div().flex_1();
        // A longer message can use all the spare space in the original layout.
        let spare = if self.message_changed { spare.min_h(px(m::WINDOW_INSET)) } else { spare };
        div()
            .size_full()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::hold_key))
            .on_any_mouse_down(cx.listener(Self::hold_click))
            // Escape takes Cancel where there is one, else the first, when
            // there's more than one (`alert`).
            .on_key_down(cx.listener(move |alert: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() && n > 1 {
                    alert.choose(Some(alert.escape.min(n - 1)), cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                AlertFrame::new(self.icon.clone())
                    // (Its capitals a margin below the top, its default
                    // button's ring a margin above the foot: `MESSAGE_RISE`,
                    // `DEFAULT_RING`.)
                    .child(div().w_full().mt(px(-MESSAGE_RISE)).child(body))
                    .children(countdown)
                    .child(spare)
                    .child(row)
                    .child(div().h(px(DEFAULT_RING)).flex_shrink_0()),
            )
    }
}

/// The alert's window as asked for, and the view in it.
fn alert(title: &str, icon: &str, message: &str, buttons: &[&str], timeout: Option<Timeout>, on_choose: Chosen) -> (crate::WindowOptions, Alert) {
    // (In the person's language, where these are the app's own words:
    // they come as plain text, so they're found by what they say.)
    let title = crate::words::of_text(title);
    let translated = if matches!(on_choose, Chosen::Protected(_)) { crate::words::lookup_private(message).map(SharedString::new) } else { Some(crate::words::of_text(message)) };
    let (title, message): (&str, &str) = (&title, translated.as_ref().map(SharedString::as_str).unwrap_or(message));
    // Escape takes Cancel, wherever it stands; the first button where
    // none says so. (It took the first whatever it said: in an alert
    // whose Cancel is last, the default, Escape did the very thing being
    // asked about. Rex's "Stop 2 subagents?" stopped them on Escape,
    // 2026-11-26, found when a test's Escape sent a real stop.)
    let escape = escape_of(buttons);
    let said: Vec<SharedString> = buttons.iter().map(|b| crate::words::of_text(b)).collect();
    let labels: Vec<&str> = said.iter().map(|b| b.as_ref()).collect();
    let buttons: &[&str] = &labels;
    let each = alert_button_width(buttons);
    let width = row_width(buttons.iter().map(|_| each));
    // The countdown's line under the message, as long as it gets.
    let shown = match &timeout {
        Some(t) => format!("{message}\n{}", (t.says)(t.left().max(1))),
        None => message.to_owned(),
    };
    let height = alert_height(&shown, width) + if timeout.is_some() { m::SPACING } else { 0.0 };
    let alert = Alert {
        icon: SharedString::from(icon.to_owned()),
        message: SharedString::from(message.to_owned()),
        message_changed: false,
        wording: None,
        buttons: buttons.iter().map(|b| SharedString::from(b.to_string())).collect(),
        on_choose,
        focus: FocusHandle::new(),
        done: false,
        timeout,
        ticking: false,
        chain: None,
        escape,
        keeps: None,
        hold: None,
    };
    (crate::WindowOptions::alert(title.to_owned(), width, height), alert)
}

/// Opens a BAlert over this window: `message` beside `icon`, `buttons`
/// along the bottom (the last the default, Return; Escape the first when
/// there's more than one); `on_choose` (handed this window, as its
/// handlers are: `cx.msg_with(|choice: &Option<usize>| ..)`) gets the one
/// chosen, or None if it was closed from its tab.
pub fn open_alert(cx: &mut WindowCx, title: &str, icon: &str, message: &str, buttons: &[&str], on_choose: impl Fn(&Option<usize>, &mut WindowCx) + 'static) -> Option<LocalWindow<Alert>> {
    open(cx, title, icon, message, buttons, None, Rc::new(on_choose))
}

/// Opens a BAlert as [`open_alert`] does whose button `keeps` answers and leaves it open
/// (Copy Link, beside the OK that closes it: copied, the alert still says what it was
/// about). `on_choose` hears that button each time it is pressed.
pub fn open_alert_keeping(
    cx: &mut WindowCx,
    title: &str,
    icon: &str,
    message: &str,
    buttons: &[&str],
    keeps: usize,
    on_choose: impl Fn(&Option<usize>, &mut WindowCx) + 'static,
) -> Option<LocalWindow<Alert>> {
    let (options, mut alert) = alert(title, icon, message, buttons, None, Chosen::Owner(cx.window_id(), Rc::new(on_choose)));
    alert.keeps = Some(keeps);
    // (Escape takes the default, the button that closes it: the first, as it is elsewhere,
    // would answer and keep it open.)
    alert.escape = buttons.len().saturating_sub(1);
    crate::open_window_here(cx, options, move |cx| {
        cx.activate_window();
        alert.focus.focus(cx);
        alert
    })
}

/// How wide the message of an alert with `buttons` is: what a caller fits words to before
/// it opens one (an address cut to three lines).
pub fn message_width(buttons: &[&str]) -> f32 {
    let said: Vec<SharedString> = buttons.iter().map(|b| crate::words::of_text(b)).collect();
    let labels: Vec<&str> = said.iter().map(|b| b.as_ref()).collect();
    let each = alert_button_width(&labels);
    row_width(labels.iter().map(|_| each)) - ALERT_TEXT_X - m::WINDOW_INSET
}

/// How many lines `text` takes wrapped to `width` in an alert's plain font.
pub fn paragraph_lines(text: &str, width: f32) -> usize {
    lines_of(text, width)
}

/// Opens a BAlert as [`open_alert`] does that answers itself with
/// `timeout.choice` when its time is up, the seconds left counting down
/// under the message ("Reverting in 12 seconds."): a change that may
/// have left the person unable to answer (a display gone dark), undone
/// unless they keep it. `on_choose` gets the choice either way.
pub fn open_timed_alert(
    cx: &mut WindowCx,
    title: &str,
    icon: &str,
    message: &str,
    buttons: &[&str],
    timeout: Timeout,
    on_choose: impl Fn(&Option<usize>, &mut WindowCx) + 'static,
) -> Option<LocalWindow<Alert>> {
    open(cx, title, icon, message, buttons, Some(timeout), Rc::new(on_choose))
}

fn open(cx: &mut WindowCx, title: &str, icon: &str, message: &str, buttons: &[&str], timeout: Option<Timeout>, on_choose: Rc<dyn Fn(&Option<usize>, &mut WindowCx)>) -> Option<LocalWindow<Alert>> {
    let (options, alert) = alert(title, icon, message, buttons, timeout, Chosen::Owner(cx.window_id(), on_choose));
    crate::open_window_here(cx, options, move |cx| {
        cx.activate_window();
        alert.focus.focus(cx);
        alert
    })
}

/// Opens a BAlert for the program, from any thread (a service with no
/// window to ask from): on a looper of its own; `on_choose` is called
/// there with the button chosen, or None if it was closed from its tab.
pub fn open_app_alert(title: &str, icon: &str, message: &str, buttons: &[&str], on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> WindowHandle<Alert> {
    open_app(title, icon, message, buttons, None, Arc::new(on_choose), None, false)
}

/// An app's alert as [`open_app_alert`] takes it, opened later in an
/// [`AlertChain`]: on its own, or at a place of a group raised as one act
/// ([`AppAlert::at`]). `on_choose` is called with the button chosen, or
/// None if it was closed from its tab.
pub struct AppAlert {
    place: Option<crate::RaisePlace>,
    title: String,
    icon: String,
    message: String,
    buttons: Vec<String>,
    on_choose: Arc<dyn Fn(Option<usize>) + Send + Sync>,
}

impl AppAlert {
    pub fn new(title: &str, icon: &str, message: &str, buttons: &[&str], on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> Self {
        let buttons = buttons.iter().map(|b| b.to_string()).collect();
        AppAlert { place: None, title: title.to_owned(), icon: icon.to_owned(), message: message.to_owned(), buttons, on_choose: Arc::new(on_choose) }
    }

    /// At `place` of a group raised as one act
    /// ([`RaiseGroup::place`](crate::RaiseGroup::place)): it comes up with
    /// the act, in front with the keyboard at the group's first place, and
    /// asks for no activation of its own. At a place past the group's
    /// last it opens as it would without one.
    pub fn at(mut self, place: crate::RaisePlace) -> Self {
        self.place = Some(place);
        self
    }

    fn in_act(&self) -> bool {
        self.place.as_ref().is_some_and(|p| !p.is_past_last())
    }

    /// Opens it on a looper of its own, as [`open_app_alert`] does, one
    /// of `chain`'s, over the window with the keyboard. One of an act
    /// whose window has gone (`gone`) names no parent at all: the window
    /// with the keyboard isn't its.
    fn open_alone(self, chain: &AlertChain, gone: bool) -> WindowHandle<Alert> {
        let labels: Vec<&str> = self.buttons.iter().map(String::as_str).collect();
        let no_parent = gone && self.in_act();
        open_app(&self.title, &self.icon, &self.message, &labels, self.place, self.on_choose, Some(chain.clone()), no_parent)
    }

    /// Opens it from window `cx`, which it names as its parent, one of
    /// `chain`'s. `follows`: it doesn't belong to `cx`, and closes with
    /// the window it names as its parent then
    /// ([`WindowOptions::closes_with_parent`](crate::WindowOptions::closes_with_parent)):
    /// the chain's bottom alert, over a folder.
    fn open_over(self, cx: &mut WindowCx, chain: &AlertChain, follows: bool) -> Option<LocalWindow<Alert>> {
        let in_act = self.in_act();
        let labels: Vec<&str> = self.buttons.iter().map(String::as_str).collect();
        let (mut options, mut alert) = alert(&self.title, &self.icon, &self.message, &labels, None, Chosen::App(self.on_choose));
        if let Some(place) = self.place {
            options = options.raised_at(place);
        }
        if follows {
            options = options.closes_with_parent();
        }
        let chain = chain.clone();
        crate::open_window_here(cx, options, move |cx| {
            if !in_act {
                cx.activate_window();
            }
            alert.chain = Some((chain, cx.window_id()));
            alert.focus.focus(cx);
            alert
        })
    }
}

/// An app's alerts about one thing, asked one after another (Tracker's
/// reveal, whose hosts answer one by one): each set opened over the
/// front one still open, the newest in front, so each OK hands the
/// keyboard down to the alert under it and the last to the window they
/// were first opened over. The bottom alert, over that window, doesn't
/// belong to it: it closes with the window it names as its parent when
/// that closes, the one it opened over or the one
/// [`ChainPlaces::add_over`] gave it, and the alerts over it close with
/// it.
#[derive(Clone, Default)]
pub struct AlertChain(Arc<olo_sync::Mutex<Chain>>);

#[derive(Default)]
struct Chain {
    /// Every alert open, front first (each leaves as it goes,
    /// `Alert`'s `Drop`).
    opened: Vec<WindowHandle<Alert>>,
    /// Alerts gone before the set they opened in was finished: left out
    /// of it then.
    dropped: Vec<WindowId>,
    /// Sets asked for, waiting for the one being opened: each opens over
    /// those before it.
    waiting: std::collections::VecDeque<(Vec<AppAlert>, Option<WindowHandle<Alert>>)>,
    opening: bool,
    /// [`ChainPlaces::add_over`]'s steps not done yet on the display thread.
    steps: usize,
    /// Raised by each [`ChainPlaces::add_over`]: an older step that runs
    /// late gives no parent.
    decision: u64,
    /// What runs once it is idle ([`AlertChain::when_idle`]).
    idle: Vec<Box<dyn FnOnce() + Send>>,
}

impl Chain {
    fn is_idle(&self) -> bool {
        !self.opening && self.waiting.is_empty() && self.steps == 0
    }

    /// What waits for it to be idle, if it is now: run once the lock is
    /// let go.
    fn take_idle(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
        if self.is_idle() { std::mem::take(&mut self.idle) } else { Vec::new() }
    }
}

impl AlertChain {
    pub fn new() -> Self {
        Self::default()
    }

    /// Its alerts open, front first.
    pub fn alerts(&self) -> Vec<WindowHandle<Alert>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).opened.clone()
    }

    /// Whether every set asked for has opened and every
    /// [`ChainPlaces::add_over`] is done: [`alerts`](Self::alerts) is all
    /// there is.
    pub fn is_idle(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_idle()
    }

    /// Runs `f` once the chain is idle ([`is_idle`](Self::is_idle)): now,
    /// on this thread, if it is; else on the thread that makes it so (a
    /// window's looper, or the display thread).
    pub fn when_idle(&self, f: impl FnOnce() + Send + 'static) {
        let mut chain = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !chain.is_idle() {
            chain.idle.push(Box::new(f));
            return;
        }
        drop(chain);
        f();
    }

    /// A place in `act` for each of its alerts open now, front first,
    /// taken now (an act's places are its order: these before the places
    /// taken after), for [`ChainPlaces::add_over`] once the window they
    /// are to go over is known.
    pub fn reserve(&self, act: &mut crate::RaiseGroup) -> ChainPlaces {
        let alerts = self.alerts().into_iter().map(|alert| (act.place(), alert)).collect();
        ChainPlaces { alerts, chain: self.clone() }
    }

    /// `alerts` (front first) opened, each naming the one after it as its
    /// parent and the last naming the chain's front alert still open, or
    /// with none open `window` (an act's first window, which may open in
    /// the same act; closing with it, or with the window
    /// [`ChainPlaces::add_over`] names later), or with that gone too
    /// none: one of an act then names none at all, and one of no act
    /// opens over the window with the keyboard as [`open_app_alert`]
    /// opens. With no window named and none open, it opens over the
    /// window with the keyboard, in an act or not. Put a set of several
    /// in an act (each at a place, [`AppAlert::at`], the front at the
    /// first) so that only the front takes the keyboard, as the act comes
    /// up: outside an act, each takes it as it opens, the lower ones
    /// first. They open after the sets asked for before, on the looper
    /// of the window they open over.
    pub fn open<V: View>(&self, window: Option<&WindowHandle<V>>, alerts: Vec<AppAlert>) {
        if alerts.is_empty() {
            return;
        }
        let window = window.map(|w| w.clone().retyped::<Alert>());
        let mut chain = self.0.lock().unwrap_or_else(|e| e.into_inner());
        chain.waiting.push_back((alerts, window));
        if chain.opening {
            return;
        }
        chain.opening = true;
        drop(chain);
        self.next();
    }

    /// The next set asked for, opened over what is open now.
    fn next(&self) {
        let mut chain = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some((alerts, window)) = chain.waiting.pop_front() else {
            chain.opening = false;
            let idle = chain.take_idle();
            drop(chain);
            idle.into_iter().for_each(|f| f());
            return;
        };
        let over: std::collections::VecDeque<_> = chain.opened.iter().map(|alert| (alert.clone(), true)).chain(window.map(|w| (w, false))).collect();
        drop(chain);
        Opening { named: !over.is_empty(), alerts, over, opened: Vec::new(), chain: self.clone(), unconfirmed: None, finished: false }.go();
    }
}

/// An [`AlertChain`]'s alerts open, each with its place in an act
/// ([`AlertChain::reserve`]). Dropped without
/// [`add_over`](Self::add_over), the places are given up.
pub struct ChainPlaces {
    alerts: Vec<(crate::RaisePlace, WindowHandle<Alert>)>,
    chain: AlertChain,
}

impl ChainPlaces {
    /// The alerts added to the act at their places, the bottom one naming
    /// `parent` from then on (if it is the chain's bottom alert over a
    /// window, which closes with the window it names: `AlertChain`), as
    /// one step ([`RaiseGroup::add_chain_over`](crate::RaiseGroup::add_chain_over)).
    /// A later `add_over` of the chain wins over this one if this one's
    /// step runs after it. Without `parent`, they are only added.
    pub fn add_over<P: View>(self, parent: Option<&WindowHandle<P>>) {
        if self.alerts.is_empty() {
            return;
        }
        let mut chain = self.chain.0.lock().unwrap_or_else(|e| e.into_inner());
        chain.decision += 1;
        chain.steps += 1;
        let decision = chain.decision;
        drop(chain);
        let (still, then) = (self.chain.clone(), self.chain);
        crate::RaiseGroup::add_chain_over(
            self.alerts,
            parent,
            move || still.0.lock().unwrap_or_else(|e| e.into_inner()).decision == decision,
            move |_| {
                let mut chain = then.0.lock().unwrap_or_else(|e| e.into_inner());
                chain.steps -= 1;
                let idle = chain.take_idle();
                drop(chain);
                idle.into_iter().for_each(|f| f());
            },
        );
    }
}

/// A set of alerts being opened: over the first of `over` still open,
/// else on their own. Dropped before it finished (the window it was sent
/// to closed, or failed to open, before its looper came to it), it goes
/// on with the next, or finishes.
struct Opening {
    /// Those not opened yet, front first.
    alerts: Vec<AppAlert>,
    /// Where they may go, the first first, each with whether it is one of
    /// the chain's alerts (else the window the chain opened over).
    over: std::collections::VecDeque<(WindowHandle<Alert>, bool)>,
    /// Those opened, front first.
    opened: Vec<WindowHandle<Alert>>,
    /// Whether there was a window to go over when it began: with none
    /// left now, it has gone.
    named: bool,
    chain: AlertChain,
    /// The chain's alert whose looper it was sent to, not known to be
    /// open yet: dropped there unrun (its window failed to open, or
    /// closed first), it is taken out of `opened`, so no set keeps an
    /// alert that isn't there.
    unconfirmed: Option<WindowId>,
    finished: bool,
}

impl Opening {
    fn go(mut self) {
        if self.alerts.is_empty() {
            return self.finish();
        }
        let Some((window, own)) = self.over.pop_front() else {
            // (Nothing to go over: the last on its own, the rest over it.)
            let last = self.alerts.pop().expect("an alert").open_alone(&self.chain, self.named);
            self.opened.insert(0, last.clone());
            if self.alerts.is_empty() {
                // Finished on its looper once its window is open on the
                // display, not as its looper starts: an act's step after
                // it (`add_chain_over`) finds it there.
                self.unconfirmed = Some(last.id());
                return last.with(move |_| {
                    self.unconfirmed = None;
                    self.finish();
                });
            }
            self.over.push_front((last, true));
            return self.go();
        };
        self.unconfirmed = own.then(|| window.id());
        window.with(move |cx| {
            self.unconfirmed = None;
            // The last over this window (closing with it if it isn't one
            // of the chain's), each other over the one after it.
            let chain = self.chain.clone();
            let mut before: Option<LocalWindow<Alert>> = None;
            while let Some(alert) = self.alerts.pop() {
                let opened = match before {
                    Some(before) => before.with(cx, |cx| alert.open_over(cx, &chain, false)).flatten(),
                    None => alert.open_over(cx, &chain, !own),
                };
                if let Some(opened) = opened {
                    self.opened.insert(0, opened.handle(cx));
                    before = Some(opened);
                }
            }
            self.finish();
        });
    }

    fn finish(&mut self) {
        self.finished = true;
        let mut opened = std::mem::take(&mut self.opened);
        {
            // (Not one gone already: its `Drop` found it in no list.)
            let mut chain = self.chain.0.lock().unwrap_or_else(|e| e.into_inner());
            let dropped = std::mem::take(&mut chain.dropped);
            opened.retain(|alert| !dropped.contains(&alert.id()));
            chain.opened.splice(0..0, opened);
        }
        self.over.clear();
        self.chain.clone().next();
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(id) = self.unconfirmed.take() {
            self.opened.retain(|alert| alert.id() != id);
        }
        let rest = Opening {
            alerts: std::mem::take(&mut self.alerts),
            over: std::mem::take(&mut self.over),
            opened: std::mem::take(&mut self.opened),
            named: self.named,
            chain: self.chain.clone(),
            unconfirmed: None,
            finished: false,
        };
        rest.go();
    }
}

#[allow(clippy::too_many_arguments)]
fn open_app(
    title: &str,
    icon: &str,
    message: &str,
    buttons: &[&str],
    place: Option<crate::RaisePlace>,
    on_choose: Arc<dyn Fn(Option<usize>) + Send + Sync>,
    chain: Option<AlertChain>,
    no_parent: bool,
) -> WindowHandle<Alert> {
    let (title, icon, message) = (title.to_owned(), icon.to_owned(), message.to_owned());
    let buttons: Vec<String> = buttons.iter().map(|b| b.to_string()).collect();
    // (Sized here: text is measured on any thread.)
    let labels: Vec<&str> = buttons.iter().map(String::as_str).collect();
    let (mut options, _) = alert(&title, &icon, &message, &labels, None, Chosen::App(on_choose.clone()));
    let in_act = place.as_ref().is_some_and(|p| !p.is_past_last());
    if let Some(place) = place {
        options = options.raised_at(place);
    }
    if no_parent {
        options = options.no_parent();
    }
    // (A chain's alert opened on its own can be given a folder later,
    // `ChainPlaces::add_over`, and closes with it then.)
    if chain.is_some() {
        options = options.closes_with_parent();
    }
    crate::open_window(options, move |cx| {
        if !in_act {
            cx.activate_window();
        }
        let labels: Vec<&str> = buttons.iter().map(String::as_str).collect();
        let mut alert = alert(&title, &icon, &message, &labels, None, Chosen::App(on_choose)).1;
        alert.chain = chain.map(|chain| (chain, cx.window_id()));
        alert.focus.focus(cx);
        alert
    })
}

/// [`open_app_alert`] whose Escape takes button `escape` rather than the
/// first: an alert whose default (the last, Return) is the safe answer
/// to something that can't be taken back ("Delete", then "Deny": both
/// keys deny, the click deletes).
pub fn open_app_alert_escaping(title: &str, icon: &str, message: &str, buttons: &[&str], escape: usize, on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> WindowHandle<Alert> {
    app_choice(title, icon, message, buttons, AppChoice::Escape(escape), on_choose)
}

/// Ask whether another program may have or change something. Escape takes
/// button `escape`. Its buttons work once it has been in front for a
/// moment with no key pressed ([`Alert::hold`]).
pub fn open_access_alert(title: &str, icon: &str, message: &str, buttons: &[&str], escape: usize, on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> WindowHandle<Alert> {
    app_choice(title, icon, message, buttons, AppChoice::Access(escape), on_choose)
}

/// Ask the person to approve a permission. The alert has no agent commands.
/// Put Cancel last so both Return and Escape leave permissions unchanged.
/// Its buttons wait as in [`open_access_alert`].
pub fn open_protected_alert(title: &str, icon: &str, message: &str, buttons: &[&str], on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> WindowHandle<Alert> {
    app_choice(title, icon, message, buttons, AppChoice::Protected(None), on_choose)
}

/// Ask for permission over the window the request concerns. Switching
/// focus while the request is pending cannot redirect the question.
/// As with [`open_protected_alert`], put Cancel last.
pub fn open_protected_alert_over(parent: WindowId, title: &str, icon: &str, message: &str, buttons: &[&str], on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> WindowHandle<Alert> {
    app_choice(title, icon, message, buttons, AppChoice::Protected(Some(parent)), on_choose)
}

/// Open a protected question over another process's exported window.
/// The caller keeps that window alive through the decision. Its buttons
/// wait as in [`open_access_alert`].
pub fn open_protected_alert_over_foreign(parent: String, title: &str, icon: &str, message: &str, buttons: &[&str], on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> WindowHandle<Alert> {
    app_choice(title, icon, message, buttons, AppChoice::Foreign(parent), on_choose)
}

enum AppChoice {
    Escape(usize),
    Access(usize),
    Protected(Option<WindowId>),
    Foreign(String),
}

fn app_choice(title: &str, icon: &str, message: &str, buttons: &[&str], choice: AppChoice, on_choose: impl Fn(Option<usize>) + Send + Sync + 'static) -> WindowHandle<Alert> {
    let protected = !matches!(choice, AppChoice::Escape(_) | AppChoice::Access(_));
    let held = matches!(choice, AppChoice::Access(_) | AppChoice::Protected(None) | AppChoice::Foreign(_));
    let escape = if let AppChoice::Escape(index) | AppChoice::Access(index) = &choice { *index } else { buttons.len().saturating_sub(1) };
    let (title, icon, message) = (title.to_owned(), icon.to_owned(), message.to_owned());
    let buttons: Vec<String> = buttons.iter().map(|b| b.to_string()).collect();
    let on_choose: Arc<dyn Fn(Option<usize>) + Send + Sync> = Arc::new(on_choose);
    let labels: Vec<&str> = buttons.iter().map(String::as_str).collect();
    let callback = move |f| if protected { Chosen::Protected(f) } else { Chosen::App(f) };
    let (options, _) = alert(&title, &icon, &message, &labels, None, callback(on_choose.clone()));
    let build = move |cx: &mut Cx<Alert>| {
        cx.activate_window();
        if protected {
            crate::agent::protect(cx, true);
        }
        let labels: Vec<&str> = buttons.iter().map(String::as_str).collect();
        let mut alert = alert(&title, &icon, &message, &labels, None, callback(on_choose)).1;
        alert.escape = escape;
        alert.hold = held.then(Hold::default);
        alert.focus.focus(cx);
        alert
    };
    match choice {
        AppChoice::Protected(Some(id)) => crate::open_window_over(id, options.closes_with_parent(), build),
        AppChoice::Foreign(handle) => crate::open_window(options.foreign_parent(handle), build),
        _ => crate::open_window(options, build),
    }
}

/// What's to become of changes not saved yet, as [`ask_to_save`] was
/// answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsaved {
    Save,
    DontSave,
}

/// What a person is doing that would leave unsaved changes behind. It
/// chooses the question's sentence, which each language has whole: a
/// word spliced into "before …?" can't be put in German's or Japanese's
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leaving {
    /// Closing the document's window, or several windows at once.
    Closing,
    /// Quitting the app.
    Quitting,
    /// Going back to the file as it was last saved.
    Reverting,
    /// Showing another file in the same window (Viewer's next picture).
    MovingOn,
    /// Logging out (Deskbar's Log Out, `on_session_ending`).
    LoggingOut,
    /// Restarting the computer.
    Restarting,
    /// Shutting the computer down.
    ShuttingDown,
}

impl Leaving {
    /// The question about one document, `name`.
    fn about(self, name: &str) -> String {
        match self {
            Leaving::Closing => crate::tr!("Save changes to “{}” before closing?", name),
            Leaving::Quitting => crate::tr!("Save changes to “{}” before quitting?", name),
            Leaving::Reverting => crate::tr!("Save changes to “{}” before reverting?", name),
            Leaving::MovingOn => crate::tr!("Save changes to “{}” before moving on?", name),
            Leaving::LoggingOut => crate::tr!("Save changes to “{}” before logging out?", name),
            Leaving::Restarting => crate::tr!("Save changes to “{}” before restarting?", name),
            Leaving::ShuttingDown => crate::tr!("Save changes to “{}” before shutting down?", name),
        }
    }

    /// Whether it ends the session rather than close anything: the
    /// question's answer leaves every window open.
    pub fn ends_session(self) -> bool {
        matches!(self, Leaving::LoggingOut | Leaving::Restarting | Leaving::ShuttingDown)
    }
}

impl From<olo_interface::SessionEnd> for Leaving {
    fn from(why: olo_interface::SessionEnd) -> Leaving {
        match why {
            olo_interface::SessionEnd::LogOut => Leaving::LoggingOut,
            olo_interface::SessionEnd::Restart => Leaving::Restarting,
            olo_interface::SessionEnd::ShutDown => Leaving::ShuttingDown,
        }
    }
}

/// What every save question says under its first line.
fn changes_lost() -> &'static str {
    crate::words::tr("Your changes will be lost if you don’t save them.")
}

/// Asks whether to save the changes to `name` before `leaving`: the same
/// question with the same buttons in every app, Cancel, Don’t Save and
/// Save (the default), as BeOS's StyledEdit asked it. `then` hears Save
/// or Don’t Save, or None for Cancel, Escape or the alert closed (carry
/// on as if nothing was asked). The alert's window, for an app that
/// brings it forward when asked again. An act that leaves several
/// unsaved documents asks about them all at once
/// ([`save_all::ask_to_save_all`]).
pub fn ask_to_save(cx: &mut WindowCx, app: &str, name: &str, leaving: Leaving, then: impl Fn(&Option<Unsaved>, &mut WindowCx) + 'static) -> Option<LocalWindow<Alert>> {
    // (The question in bold over what it means, as every alert of the
    // kit's says it: the question alone, in the body's weight, read as
    // a weaker, other kind of alert beside Erase's: Opus's look,
    // 2026-11-28.)
    let message = format!("{}\n\n{}", leaving.about(name), changes_lost());
    open_alert(cx, app, "warning", &message, &["Cancel", "Don’t Save", "Save"], move |choice, cx| {
        then(
            &match choice {
                Some(1) => Some(Unsaved::DontSave),
                Some(2) => Some(Unsaved::Save),
                _ => None,
            },
            cx,
        )
    })
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "lint")]
    #[test]
    fn wrapped_alerts_leave_one_margin_above_the_buttons() {
        let _lint = crate::lint::Lint::new();
        let check = |title: &str, question: &str, detail: &str, buttons: &[&str]| {
            let alert = super::open_app_alert(title, "warning", &format!("{question}\n\n{detail}"), buttons, |_| {});
            let gap = crate::lint::drawn(&alert, |cx| {
                let nodes = crate::agent::tree(cx).nodes;
                let last = nodes.iter().filter(|n| n.role == "Label").map(|n| n.y + n.height).reduce(f32::max).expect("alert text");
                nodes.iter().find(|n| n.role == "Button").expect("alert buttons").y - last
            });
            alert.close();
            assert!((gap - super::m::WINDOW_INSET).abs() < 3., "{title} left {gap} points below the text");
        };
        check(
            "स्क्रीनशॉट लें?",
            "“Screenshot” उस स्क्रीन का स्क्रीनशॉट दिखाएगा जिस पर पॉइंटर है। उलटी गिनती 1 सेकंड चलेगी। कॉपी या सेव करने से पहले आप तस्वीर देख सकते हैं।",
            "यह अनुमति इस ऐप की सभी मौजूदा और नई विंडो पर लागू होती है। ऐप को खोलते ही यह स्क्रीनशॉट ले सकता है।",
            &["इस विंडो में अनुमति दें", "हमेशा अनुमति दें", "रद्द करें"],
        );
        check(
            "Allow This Edit?",
            "Tables (otalk) · Window 1 · Tab 1",
            concat!(
                "An agent wants to run “Edit Cell” on this document. No file will be saved.\n\n",
                "Always Allow lets any local client in this account use “Edit Cell” on all documents opened in Tables (otalk), ",
                "now and on later launches. You can revoke access in Review Access.\n\n",
                "Cell   \"B2\"\nValue   \"12\"",
            ),
            &["Allow Once", "Always Allow", "Cancel"],
        );
    }

    #[cfg(feature = "lint")]
    #[test]
    fn the_word_report_keeps_translated_alert_paragraphs_together() {
        use super::{AlertFrame, Cx, Element, IntoElement as _, ParentElement as _, View, message};
        use crate::{WindowOptions, lint, open_window};

        let dir = crate::test_dir::new("alert-words-");
        let report = dir.path().join("unasked");
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data")).env("OLO_WORDS_UNSEEN", &report);
        })
        .is_some()
        {
            let log = std::fs::read_to_string(report).unwrap();
            assert!(log.lines().any(|line| line.ends_with("\tA separate runtime paragraph.")), "{log}");
            assert!(!log.contains("Das letzte Terminal") && !log.contains("Dabei werden auch"), "{log}");
            return;
        }
        struct Notice(String);
        impl View for Notice {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                AlertFrame::new("warning").child(message(self.0.clone())).child(message(String::from("A separate runtime question?\n\nA separate runtime paragraph."))).into_element()
            }
        }
        let _lint = lint::Lint::new();
        crate::words::set("de");
        let text = crate::tr!(
            "The last terminal in “{}” on “{}” exited. Close the empty session?\n\nClosing a session stops any programs another client starts there before the server receives the request.",
            "Garden",
            "Cedar"
        );
        assert!(text.contains("„Garden“") && text.contains("„Cedar“"), "{text}");
        let window = open_window(WindowOptions::alert("Rex", 740., 260.), move |_| Notice(text));
        let lines = lint::drawn(&window, |cx| crate::agent::tree(cx).nodes).into_iter().filter(|n| !n.offscreen).flat_map(|n| [n.name, n.value]).flatten().collect::<Vec<_>>();
        for beginning in ["Das letzte Terminal", "Dabei werden auch", "A separate runtime"] {
            assert!(lines.iter().any(|line| line.starts_with(beginning)), "{beginning}: {lines:?}");
        }
        window.close();
    }

    #[cfg(feature = "lint")]
    #[test]
    fn password_alerts_translate_their_own_words_and_keep_pams_prompt() {
        if crate::lint::own_program(std::thread::current().name().unwrap()).is_some() {
            return;
        }
        crate::words::set("de");
        let mut conversation = super::Conversation::default();
        conversation.ask("Password:".into(), false);
        assert_eq!(conversation.label(), "Password:");
        conversation.sent();
        assert_eq!(conversation.label(), "Passwort:");
        assert_eq!(conversation.note(), Some(("Wird geprüft …".into(), false)));
        for language in ["zh-Hans", "zh-Hant"] {
            crate::words::set(language);
            let prompt = crate::words::tr("Password:");
            conversation.ask(prompt.into(), false);
            assert_eq!(conversation.label(), prompt);
        }
    }

    #[cfg(feature = "lint")]
    #[test]
    fn a_titled_alert_starts_its_capitals_level_with_the_icon_art() {
        use super::{AlertFrame, Cx, Element, IntoElement as _, ParentElement as _, View, alert_title, m, style};
        use crate::{WindowOptions, lint, open_window, review};

        struct Approval;
        impl View for Approval {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                AlertFrame::new("warning").child(alert_title("Approve access")).into_element()
            }
        }
        let _lint = lint::Lint::new();
        let window = open_window(WindowOptions::alert("Approval", 380., 120.), |_| Approval);
        let mut gaps = Vec::new();
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
            lint::until_drawn(&window, "the scaled alert", move |_, cx| cx.scale_factor() == scale);
            let lines = lint::drawn(&window, review::drawn_text);
            let title = lines.first().expect("the heading was clipped");
            let top = title.baseline - title.size * style::CAP_HEIGHT;
            // AlertFrame aligns the icon's first visible row with the window inset.
            gaps.push((scale, top - m::WINDOW_INSET));
        }
        window.close();
        assert!(gaps.iter().all(|(_, gap)| gap.abs() <= 1.), "capitals below icon art in points at each scale: {gaps:?}");
    }

    /// The stripe is darker than the panel in both looks, by about as
    /// much contrast in each (Opus's look, 2026-11-29: by night it was
    /// lighter, and nearly gone).
    #[test]
    fn the_stripe_steps_down_alike_by_day_and_night() {
        let (light, dark) = (olo_theme::Palette::light(), olo_theme::Palette::dark());
        let step = |p: &olo_theme::Palette| {
            let s = super::stripe_ground(p);
            assert!(olo_theme::luminance(s) < olo_theme::luminance(p.panel_background), "{:?}: darker than the panel", p.mode);
            olo_theme::contrast(s, p.panel_background)
        };
        let (by_day, by_night) = (step(&light), step(&dark));
        assert!(by_night >= 1.18 && (by_night - by_day).abs() <= 0.08, "{by_day} by day, {by_night} by night");
    }

    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    };

    use super::{Timeout, escape_of};

    /// Escape never does the thing asked about: it takes Cancel wherever
    /// Cancel stands, and the first button where there is none.
    #[test]
    fn escape_takes_cancel_wherever_it_stands() {
        assert_eq!(escape_of(&["Cancel", "Delete"]), 0);
        assert_eq!(escape_of(&["Stop All", "Cancel"]), 1, "Cancel last, the default: Escape is not Stop All");
        assert_eq!(escape_of(&["Turn On", "Cancel"]), 1);
        assert_eq!(escape_of(&["Cancel", "Keep Both", "Replace"]), 0);
        assert_eq!(escape_of(&["Deny", "Allow"]), 0);
        assert_eq!(escape_of(&["OK"]), 0);
    }

    fn timeout(left: Duration) -> Timeout {
        Timeout { at: Rc::new(Cell::new(Instant::now() + left)), choice: 0, says: Rc::new(|n| format!("{n}")) }
    }

    #[test]
    fn the_seconds_left_round_up_and_end_at_nought() {
        assert_eq!(timeout(Duration::from_millis(14_200)).left(), 15);
        assert_eq!(timeout(Duration::from_millis(900)).left(), 1);
        assert_eq!(timeout(Duration::ZERO).left(), 0);
        // More time given while it asks.
        let t = timeout(Duration::from_millis(2_500));
        t.at.set(Instant::now() + Duration::from_secs(10) + Duration::from_millis(500));
        assert_eq!(t.left(), 11);
    }
}
