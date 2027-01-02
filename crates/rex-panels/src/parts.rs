//! The small parts the Host and Server pages are made of (and the app's
//! other windows that say what a host said): a host's light, a light in
//! a list's cell, a sunken well, a command set on lines. They were the
//! app's `panels`, which still gives them out under their names.

pub use olo_kit::widgets::{LIGHT, Light, busy_of, light, light_of, ring_of};
use olo_kit::{Element, ParentElement as _, SharedString, Styled as _, canvas, div, metrics as m, point, px, style, theme, widgets::StringView};

use crate::records::HostConnState;

/// How a host's connection stands, as a light. (One it was never asked
/// to connect to, or was disconnected from, is off, not down: red is
/// for what went wrong.)
pub fn light_for(conn: &HostConnState) -> Light {
    match conn {
        HostConnState::Connected => Light::On,
        HostConnState::Connecting | HostConnState::Reconnecting { .. } => Light::Waiting,
        HostConnState::Error(_) => Light::Down,
        HostConnState::Disconnected => Light::Off,
    }
}

/// How a host's connection stands, in a word or two (its row's Status:
/// a state, not a message; an error's own words are the row's
/// `trouble`).
pub fn host_state(conn: &HostConnState, waits_for_agent: bool) -> String {
    match conn {
        HostConnState::Connected => olo_kit::words::tr("Connected").into(),
        HostConnState::Connecting if waits_for_agent => olo_kit::words::tr("Waiting for your key agent…").into(),
        HostConnState::Connecting => olo_kit::words::tr("Connecting…").into(),
        HostConnState::Disconnected => olo_kit::words::tr("Disconnected").into(),
        HostConnState::Reconnecting { attempt, .. } => olo_kit::tr!("Reconnecting (try {})…", attempt).to_string(),
        HostConnState::Error(_) => olo_kit::words::tr("Failed").into(),
    }
}

/// How many rows a list of the Hosts window has room for: all of a few,
/// never fewer than `least` (a list of one row reads as a field), and
/// past eight it scrolls.
pub fn list_rows(rows: usize, least: usize) -> usize {
    rows.clamp(least, 8)
}

/// Some languages put a counter after the number of pending items.
/// “Set Up {}” elsewhere can also take a host name.
pub(crate) fn set_up_count(count: usize) -> String {
    olo_kit::words::fill(olo_kit::words::tr_keyed("Set Up Account Items {}", "Set Up {}"), &[&count])
}

/// Where the Status column begins in the lists of the app's windows
/// (the repositories', what is carried: the lights in one line with what
/// is over them), and how wide it is: a state is a word or two.
pub const STATUS_AT: f32 = 384.0;

pub const STATUS: f32 = 146.0;

/// A light and the words beside it, in a list's cell: the light where
/// the cell's text begins, the words after it.
pub fn lit_cell(g: &mut olo_kit::Painter, cell: &mut olo_kit::widgets::Cell, light: Light, words: &str) {
    let b = cell.bounds;
    style::dot(g, point(b.left() + px(m::CELL_INSET + LIGHT / 2.0), b.center().y), LIGHT, light.color(&theme::palette()));
    let x = b.left() + px(m::CELL_INSET + LIGHT + m::TIGHT);
    style::label_fit(g, x, b.center().y, style::Align::Left, words.to_owned(), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL), cell.text_color, b.right() - px(m::CELL_INSET) - x);
    cell.say(words.to_owned());
}

/// [`lit_cell`] for a thing being done now: the kit's neutral
/// three-quarter arc where the light would be (`busy_of`'s, in a list's
/// cell; a closed ring in the waiting light's colour read as waiting, or
/// at rest), the words after it.
pub fn ring_cell(g: &mut olo_kit::Painter, cell: &mut olo_kit::widgets::Cell, words: &str) {
    let b = cell.bounds;
    olo_kit::widgets::paint_busy(g, point(b.left() + px(m::CELL_INSET + LIGHT / 2.0), b.center().y), LIGHT);
    let x = b.left() + px(m::CELL_INSET + LIGHT + m::TIGHT);
    style::label_fit(g, x, b.center().y, style::Align::Left, words.to_owned(), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL), cell.text_color, b.right() - px(m::CELL_INSET) - x);
    cell.say(words.to_owned());
}

/// How wide a list's column must be to show the longest of `words`
/// whole. `lit` leaves room for the light in a [`lit_cell`].
pub fn column_width<'a>(words: impl IntoIterator<Item = &'a str>, lit: bool) -> f32 {
    let font = style::ui_font(olo_kit::FontWeight::NORMAL);
    let longest = words.into_iter().map(|word| f32::from(style::text_width(word.to_owned(), style::PLAIN_SIZE, font.clone()))).fold(0.0, f32::max);
    let light = if lit { LIGHT + m::TIGHT } else { 0.0 };
    (longest + light + 2.0 * m::CELL_INSET).ceil() + 1.0
}

/// Add Host's width: room for an address, and for a command a host is
/// asked to run, on a line.
pub const ADD_HOST_WIDTH: f32 = 480.0;

/// The size of what a host is asked to run, and of what it says.
pub const COMMAND_SIZE: f32 = style::SMALL_SIZE;

/// A well's room round what it holds.
pub const WELL_INSET: f32 = 8.0;

/// A key as the menu of them has it: its name, its kind, and enough of
/// its fingerprint to tell it by.
pub fn key_called(key: &olo_rex_client::AgentKey) -> SharedString {
    let print = key.fingerprint.strip_prefix("SHA256:").unwrap_or(&key.fingerprint);
    let short =
        if print.chars().count() > 16 { format!("{}…{}", print.chars().take(8).collect::<String>(), print.chars().skip(print.chars().count() - 6).collect::<String>()) } else { print.to_owned() };
    let name = if key.name.trim().is_empty() { olo_kit::words::tr("A key with no name").to_string() } else { key.name.clone() };
    format!("{name}  ·  {}  ·  {short}", key.kind).into()
}

/// Start a new line after `&&`. Keep each pipe with its command,
/// marking a line break before it with a backslash.
pub fn command_lines(command: &str, most: usize) -> Vec<String> {
    const IN: &str = "  ";
    let mut lines: Vec<String> = Vec::new();
    for part in command.trim().split_inclusive(" && ") {
        let mut line = String::new();
        let mut words = part.trim().split(' ').peekable();
        while let Some(word) = words.next() {
            let after_pipe = if word == "|" { words.next() } else { None };
            let width = word.chars().count() + after_pipe.map_or(0, |s| 1 + s.chars().count());
            let lead = if lines.is_empty() { 0 } else { IN.len() };
            let continuation = if words.peek().is_some() { 2 } else { 0 };
            if !line.is_empty() && lead + line.chars().count() + 1 + width + continuation > most {
                lines.push(format!("{}{line} \\", if lines.is_empty() { "" } else { IN }));
                line.clear();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
            if let Some(command) = after_pipe {
                line.push(' ');
                line.push_str(command);
            }
        }
        lines.push(format!("{}{line}", if lines.is_empty() { "" } else { IN }));
    }
    lines
}

/// A sunken well, as a field's, round `inner`: what is read as it
/// stands and not typed (a command to be run, what a host said).
pub fn well(inner: Element) -> Element {
    let back = canvas(|g, b| {
        let p = theme::palette();
        // (One step darker than the panel in both light and dark looks,
        // matching `TextView::panel_well` so every raw-output well reads
        // sunken rather than white or flat: Opus's review, 2026-11-25.)
        let fill = if p.mode == olo_theme::ThemeMode::Dark { style::c(olo_theme::mix(p.panel_background, olo_theme::BLACK, 0.28)) } else { style::tint(p.panel_background, 1.06) };
        style::fill_rect(g, b, fill);
        style::sunken(g, b, &p, false);
    })
    .paint_key(0)
    .absolute()
    .inset_0();
    div().relative().w_full().child(back).child(div().relative().w_full().px(px(WELL_INSET)).py(px(5.0)).child(inner))
}

/// A single-line sunken command well matching a button's height (`m::CONTROL_H`),
/// used beside Copy in empty states so the field and button sit flush.
pub fn command_well(inner: Element) -> Element {
    let back = canvas(|g, b| {
        let p = theme::palette();
        let fill = if p.mode == olo_theme::ThemeMode::Dark { style::c(olo_theme::mix(p.panel_background, olo_theme::BLACK, 0.28)) } else { style::tint(p.panel_background, 1.06) };
        style::fill_rect(g, b, fill);
        style::sunken(g, b, &p, false);
    })
    .paint_key(0)
    .absolute()
    .inset_0();
    div().relative().w_full().h(px(m::CONTROL_HEIGHT)).flex().flex_row().items_center().child(back).child(div().relative().w_full().px(px(WELL_INSET)).child(inner))
}

/// `lines`, each on a line of its own, in the fixed-width font.
pub fn mono_lines(lines: Vec<String>) -> Element {
    div().flex().flex_col().w_full().children(lines.into_iter().map(|line| StringView::new(line).mono(true).size(COMMAND_SIZE).wrap(true)))
}

/// How many characters of a command fit a well `width` points wide.
pub fn command_room(width: f32) -> usize {
    let ten = f32::from(style::text_width("0000000000", COMMAND_SIZE, style::mono_font(olo_kit::FontWeight::NORMAL)));
    (((width - 2.0 * WELL_INSET - 2.0) / (ten / 10.0)).floor() as usize).max(20)
}
