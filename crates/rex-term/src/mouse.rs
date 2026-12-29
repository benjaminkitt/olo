//! The mouse over a terminal: where a turn of the wheel goes, and what a program that
//! asked for the mouse is told of it. (Olo Rex Client's own until 2026-12-04, in its hub.)

use olo_rex_vt::GhosttyTerminal;
use olo_rex_vt::input::{KeyMods, MouseAction, MouseButton, MouseEncoder, MouseGeometry};

/// OSC 22 changes the pointer appearance only. The program still needs to
/// request mouse reporting before a button press can reach it.
pub fn pointer_style(terminal: &GhosttyTerminal) -> olo_kit::CursorStyle {
    use olo_kit::CursorStyle::*;
    use olo_rex_vt::ffi::*;
    match terminal.mouse_shape() {
        GHOSTTY_MOUSE_SHAPE_TEXT => IBeam,
        GHOSTTY_MOUSE_SHAPE_VERTICAL_TEXT => IBeamCursorForVerticalLayout,
        GHOSTTY_MOUSE_SHAPE_CONTEXT_MENU => ContextualMenu,
        GHOSTTY_MOUSE_SHAPE_POINTER => PointingHand,
        GHOSTTY_MOUSE_SHAPE_CELL | GHOSTTY_MOUSE_SHAPE_CROSSHAIR | GHOSTTY_MOUSE_SHAPE_ZOOM_IN | GHOSTTY_MOUSE_SHAPE_ZOOM_OUT => Crosshair,
        GHOSTTY_MOUSE_SHAPE_ALIAS => DragLink,
        GHOSTTY_MOUSE_SHAPE_COPY => DragCopy,
        GHOSTTY_MOUSE_SHAPE_NO_DROP | GHOSTTY_MOUSE_SHAPE_NOT_ALLOWED => OperationNotAllowed,
        GHOSTTY_MOUSE_SHAPE_MOVE | GHOSTTY_MOUSE_SHAPE_GRAB | GHOSTTY_MOUSE_SHAPE_ALL_SCROLL => OpenHand,
        GHOSTTY_MOUSE_SHAPE_GRABBING => ClosedHand,
        GHOSTTY_MOUSE_SHAPE_COL_RESIZE => ResizeColumn,
        GHOSTTY_MOUSE_SHAPE_ROW_RESIZE => ResizeRow,
        GHOSTTY_MOUSE_SHAPE_N_RESIZE => ResizeUp,
        GHOSTTY_MOUSE_SHAPE_E_RESIZE => ResizeRight,
        GHOSTTY_MOUSE_SHAPE_S_RESIZE => ResizeDown,
        GHOSTTY_MOUSE_SHAPE_W_RESIZE => ResizeLeft,
        GHOSTTY_MOUSE_SHAPE_EW_RESIZE => ResizeLeftRight,
        GHOSTTY_MOUSE_SHAPE_NS_RESIZE => ResizeUpDown,
        GHOSTTY_MOUSE_SHAPE_NW_RESIZE | GHOSTTY_MOUSE_SHAPE_SE_RESIZE | GHOSTTY_MOUSE_SHAPE_NWSE_RESIZE => ResizeUpLeftDownRight,
        GHOSTTY_MOUSE_SHAPE_NE_RESIZE | GHOSTTY_MOUSE_SHAPE_SW_RESIZE | GHOSTTY_MOUSE_SHAPE_NESW_RESIZE => ResizeUpRightDownLeft,
        _ => Arrow,
    }
}

/// The size, in its own units, of a cell as the mouse encoder is told it.
const MOUSE_CELL: (u32, u32) = (10, 20);

/// A mouse sample on the terminal grid. The cell size and the point
/// sent to Ghostty must use the same pixel scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportPoint {
    cell: (u32, u32),
    at: (u32, u32),
}

impl ReportPoint {
    pub fn centered((col, row): (u16, u16)) -> Self {
        let (w, h) = MOUSE_CELL;
        Self { cell: MOUSE_CELL, at: (u32::from(col) * w + w / 2, u32::from(row) * h + h / 2) }
    }

    /// A second viewer may own the grid. Keep the position within a
    /// cell when its dimensions on that viewer differ from ours.
    pub fn pixels(at: (f32, f32), drawn: (u32, u32), grid: (u16, u16), reported: Option<(u32, u32)>) -> Self {
        let cell = reported.filter(|&(w, h)| w > 0 && h > 0).unwrap_or(drawn);
        let axis = |pos: f32, source: u32, target: u32, count: u16| {
            let pixel = f64::from(pos) * f64::from(target) / f64::from(source.max(1));
            (pixel as u32).min(target.saturating_mul(u32::from(count)).saturating_sub(1))
        };
        let x = axis(at.0, drawn.0, cell.0, grid.0);
        let y = axis(at.1, drawn.1, cell.1, grid.1);
        Self { cell, at: (x, y) }
    }
}

/// Where a turn of the wheel over a pane goes, as in a local terminal
/// (Terminal's rules: `apps/terminal/src/view.rs`, `Mouse::wheel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wheel {
    /// Its history scrolls.
    Scrollback,
    /// Its program asked for the mouse: told of each step (Shift keeps it).
    Report,
    /// The alternate screen (a pager, an editor), the program asked for
    /// arrows for the wheel (mode 1007): an arrow key a line.
    Arrows,
    /// The alternate screen, no history to scroll and nothing asked for.
    Nothing,
}

pub fn wheel_goes(tracking: bool, shift: bool, alternate: bool, alternate_scroll: bool) -> Wheel {
    let reporting = tracking && !shift;
    if !reporting && !alternate {
        Wheel::Scrollback
    } else if reporting {
        Wheel::Report
    } else if alternate_scroll {
        Wheel::Arrows
    } else {
        Wheel::Nothing
    }
}

/// `n` presses of the up or down arrow, as the program reads them (its
/// application cursor keys, mode 1, or not).
pub fn arrows(up: bool, n: u32, app_cursor: bool) -> Vec<u8> {
    let key = if up { "A" } else { "B" };
    let one = if app_cursor { format!("\x1bO{key}") } else { format!("\x1b[{key}") };
    one.repeat(n as usize).into_bytes()
}

/// The modifiers held, as a terminal's mouse report says them.
pub fn key_mods(m: &olo_kit::Modifiers) -> KeyMods {
    KeyMods((if m.shift { KeyMods::SHIFT } else { 0 }) | (if m.control { KeyMods::CTRL } else { 0 }) | (if m.alt { KeyMods::ALT } else { 0 }) | (if m.platform { KeyMods::SUPER } else { 0 }))
}

/// A press, a release or a move of the mouse over cell `(col, row)` of `terminal`, as
/// its program asked to be told of them (its terminal's modes: which events, and how
/// written): the bytes to send it, or None where it hasn't asked for the mouse, or for
/// this (a move with no button held under plain tracking). A wheel's step is a press of
/// button four or five, never held. `encoder` and `held` are the pane's own, kept
/// between calls (the encoder made at the first; the button held, if one is).
pub fn report(
    encoder: &mut Option<MouseEncoder>,
    held: &mut Option<MouseButton>,
    terminal: &GhosttyTerminal,
    action: MouseAction,
    button: Option<MouseButton>,
    mods: KeyMods,
    cell: (u16, u16),
) -> Option<Vec<u8>> {
    report_at(encoder, held, terminal, action, button, mods, ReportPoint::centered(cell))
}

pub fn report_at(
    encoder: &mut Option<MouseEncoder>,
    held: &mut Option<MouseButton>,
    terminal: &GhosttyTerminal,
    action: MouseAction,
    button: Option<MouseButton>,
    mods: KeyMods,
    point: ReportPoint,
) -> Option<Vec<u8>> {
    if !terminal.mouse_tracking() {
        if action == MouseAction::Release {
            *held = None;
        }
        return None;
    }
    if encoder.is_none() {
        *encoder = MouseEncoder::new().ok();
    }
    let encoder = encoder.as_mut()?;
    encoder.sync_from_terminal(terminal).ok()?;
    let (cols, rows) = terminal.size();
    let (w, h) = point.cell;
    encoder
        .set_geometry(MouseGeometry {
            screen_width: u32::from(cols.max(1)).checked_mul(w)?,
            screen_height: u32::from(rows.max(1)).checked_mul(h)?,
            cell_width: w,
            cell_height: h,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        })
        .ok()?;
    let wheel = matches!(button, Some(MouseButton::Four | MouseButton::Five));
    if action == MouseAction::Press && !wheel {
        *held = button;
    }
    encoder.set_any_button_pressed(held.is_some()).ok()?;
    let bytes = encoder.encode(action, button, mods, point.at.0 as f32, point.at.1 as f32).ok();
    if action == MouseAction::Release {
        *held = None;
    }
    bytes.filter(|b| !b.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_the_pointer_shape_does_not_enable_mouse_reports() {
        use olo_kit::CursorStyle;
        let mut term = GhosttyTerminal::new(80, 24).unwrap();
        assert_eq!(pointer_style(&term), CursorStyle::IBeam);
        for (shape, expected) in [("pointer", CursorStyle::PointingHand), ("ew-resize", CursorStyle::ResizeLeftRight), ("grab", CursorStyle::OpenHand), ("text", CursorStyle::IBeam)] {
            term.vt_write(format!("\x1b]22;{shape}\x1b\\").as_bytes());
            assert_eq!(pointer_style(&term), expected);
            assert!(!term.mouse_tracking());
        }
    }

    #[test]
    fn mouse_points_keep_the_pixel_inside_a_cell_on_a_different_display() {
        let pixels = |at, reported| ReportPoint::pixels(at, (12, 24), (80, 20), reported);
        assert_eq!(pixels((29.9, 81.1), None).at, (29, 81));
        assert_eq!(pixels((29.9, 81.1), Some((0, 0))).at, (29, 81));
        assert_eq!(pixels((29.9, 81.1), Some((8, 16))).at, (19, 54));
        assert_eq!(pixels((-2., 5000.), Some((8, 16))).at, (0, 319));
        assert_ne!(pixels((37., 53.), None), pixels((38., 53.), None));
    }

    #[test]
    fn pixel_tracking_distinguishes_motion_within_one_cell() {
        let mut terminal = GhosttyTerminal::new(80, 20).unwrap();
        let mut encoder = None;
        let mut held = None;
        terminal.vt_write(b"\x1b[?1002h\x1b[?1016h");
        assert!(terminal.dec_mode(1016));
        let position = |x| ReportPoint::pixels((x, 53.), (12, 24), (80, 20), None);
        let mut send = |action, x| report_at(&mut encoder, &mut held, &terminal, action, Some(MouseButton::Left), KeyMods::NONE, position(x)).unwrap();
        let press = send(MouseAction::Press, 37.);
        let first = send(MouseAction::Motion, 38.);
        let second = send(MouseAction::Motion, 39.);
        let release = send(MouseAction::Release, 39.);
        assert_ne!(first, second);
        assert!(press.ends_with(b"M") && release.ends_with(b"m"));
        assert_eq!(held, None);
        terminal.vt_write(b"\x1b[?1016l\x1b[?1006h");
        let click = report_at(&mut encoder, &mut held, &terminal, MouseAction::Press, Some(MouseButton::Left), KeyMods::NONE, position(37.)).unwrap();
        assert_eq!(click, b"\x1b[<0;4;3M");
        terminal.vt_write(b"\x1b[?1002l");
        assert!(report_at(&mut encoder, &mut held, &terminal, MouseAction::Release, Some(MouseButton::Left), KeyMods::NONE, position(37.)).is_none());
        assert_eq!(held, None);
    }
}
