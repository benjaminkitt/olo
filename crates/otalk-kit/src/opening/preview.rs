//! A preview and its settings share the height of the taller pane.
//! Leave complicated splits to the ordinary workspace policy.

use super::{Control, Op, Program, WIDE, automatic_view, m};
use olo_kit::{style, widgets::SCROLL_BAR};
use otalk_lang::emit::Const;

// Opening runs before the desktop starts. Asking the kit to shape text
// here would start its display. Estimate a literal caption in ems and
// let the live form measure the translated labels and wrap as needed.
fn caption(text: &str) -> f32 {
    let thirds = text.chars().take(128).map(|c| if c.is_ascii() { 2 } else { 3 }).sum::<u32>();
    thirds as f32 * style::PLAIN_SIZE / 3.
}

pub(super) fn size(program: &Program) -> Option<(f32, f32)> {
    use Control::*;
    let mut panel = false;
    let mut split = false;
    let mut capture = None;
    let mut form = false;
    let mut footer = None;
    let mut separate_caption = false;
    let mut needs_capture = false;
    let mut above = false;
    let mut labels = 0;
    let mut rows = 0;
    let mut lines = 0;
    let mut message = false;
    let mut note = 0_f32;
    let mut field_note = 0_f32;
    let mut actions = 0_f32;
    let mut label = 0_f32;
    let mut check = 0_f32;
    automatic_view(program, |parent, kind, values, usage| {
        let args = &kind.element().args;
        let index = |key: &str| usage.args.iter().position(|&i| &*args[i as usize].name == key);
        // Positional correspondence is safe only when each argument
        // emits one instruction. Never evaluate a callback or expression.
        let literal = |key: &str| {
            if values.len() != usage.args.len() {
                return None;
            }
            match values[index(key)?] {
                Op::Const(i) => match &program.tables.consts[i as usize] {
                    Const::Text(s) => Some(&**s),
                    _ => None,
                },
                Op::Case(e, c) => Some(&*program.types.enums[e as usize].cases[c as usize].0),
                _ => None,
            }
        };
        match (parent, kind) {
            (None, Title | Commands) | (Some(Commands), Button) => {}
            (None, Panel) if !panel && !split => panel = true,
            (None | Some(Panel), Split) if !split && parent.is_some() == panel => {
                if index("balance").is_some() && literal("balance") != Some("even") {
                    return None;
                }
                split = true;
            }
            (Some(Split), Preview | CapturePreview) if capture.is_none() => capture = Some(kind == CapturePreview),
            (Some(Split), Form) if !form => {
                above = literal("labels") == Some("above");
                form = true;
            }
            (Some(Form), Check | Switch) => {
                check = check.max(literal("label").map_or(0., caption) + m::MARK_SIZE + m::MARK_GAP);
                rows += 1;
            }
            (Some(Form), Labeled | Property) => {
                label = label.max(literal("label").map_or(0., caption));
                labels += 1;
                rows += 1;
            }
            (Some(Form), Line) => lines += 1,
            (Some(Form | Labeled), Help | Problem) => {
                message = true;
                if let Some(text) = literal("content") {
                    let icon = if kind == Problem { m::MARK_SIZE + m::MARK_GAP } else { 0. };
                    let room = (caption(text) / 2.).ceil() + icon;
                    if parent == Some(Labeled) {
                        field_note = field_note.max(room);
                    } else {
                        note = note.max(room);
                    }
                }
            }
            (Some(Labeled), Field) if index("many_lines").is_none() => {}
            (Some(Labeled), Stepper | Choices | Slider | Button) => {}
            (Some(Labeled), Text) if index("lines").is_none() && index("size").is_none() => {}
            (Some(Labeled), CaptureDestination) => needs_capture = true,
            (Some(Panel), CaptureCaption) => {
                needs_capture = true;
                separate_caption = true;
            }
            (Some(ActionBar), CopyScreenshot | ScreenRecording | TakeScreenshot | SaveScreenshot) => {
                needs_capture = true;
                let label = match kind {
                    CopyScreenshot => "Copy",
                    ScreenRecording => "Record",
                    TakeScreenshot => "New Screenshot",
                    _ => "Save",
                };
                actions += (caption(label) + 2. * m::CONTROL_PAD).max(m::BUTTON_MIN_WIDTH) + m::SPACING;
            }
            (Some(Panel), CaptureActions | ActionBar) if footer.is_none() => {
                needs_capture |= kind == CaptureActions;
                footer = Some(kind);
            }
            (Some(ActionBar), Button) => actions += (literal("label").map_or(0., caption) + 2. * m::CONTROL_PAD).max(m::BUTTON_MIN_WIDTH) + m::SPACING,
            (Some(ActionBar), Space) => actions += m::SPACING,
            _ => return None,
        }
        Some(())
    })?;
    let capture = capture?;
    if !form || rows == 0 || (needs_capture && !capture) {
        return None;
    }

    // Split needs three button widths per pane. Keep that room when
    // the form acquires a scroll bar after a validation error.
    let inset = if panel { m::WINDOW_INSET } else { 0. };
    let minimum = 3. * m::BUTTON_MIN_WIDTH;
    above |= label > 2. * m::BUTTON_MIN_WIDTH;
    let field = if above { label } else { label + m::SPACING + 2. * m::BUTTON_MIN_WIDTH };
    let controls = rows + if above { labels } else { 0 };
    let form = controls as f32 * m::CONTROL_HEIGHT + (rows + 2 * lines - 1) as f32 * m::TIGHT;
    // Give the picture and its caption the same depth as the settings.
    // A long form can still scroll without making the window wider.
    let caption = if capture && !separate_caption { m::LABEL_ROW + m::TIGHT } else { 0. };
    let margins = 2. * inset + m::SECTION;
    let picture_width = ((form - caption) * 16. / 10.).floor();
    let label_column = if above { 0. } else { label + m::SPACING };
    // A scrollbar reduces the width used to wrap a warning. Count the
    // gutter here so wrapping cannot leave the scrollbar stuck on.
    let preferred = (note.max(label_column + field_note) + SCROLL_BAR + m::TIGHT).max(picture_width);
    let pane = (minimum.max(field).max(check).ceil() + SCROLL_BAR + m::TIGHT).max(preferred.min((WIDE.0 - margins) / 2.));
    let width = 2. * inset + (2. * pane + m::SECTION).max(actions);
    if program.about.width_given && (program.about.width as f32) < margins + 2. * minimum {
        return None;
    }
    let picture = (pane * 10. / 16.).ceil() + caption;
    // One validation message can wrap. Alternative messages for the
    // same field share this space.
    let help = if message { m::TIGHT + 2. * (style::PLAIN_SIZE * style::LINE_HEIGHT).ceil() } else { 0. };
    let bar = if capture { 0. } else { m::MENU_BAR_HEIGHT };
    // Screenshot's compact panel uses a stack gap above its status
    // line. The action bar below it has the standard window inset.
    let status = if separate_caption { m::STACK + m::LABEL_ROW } else { 0. };
    let buttons = match footer {
        Some(ActionBar) if capture => m::WINDOW_INSET + m::CONTROL_HEIGHT,
        Some(_) => m::STACK + m::CONTROL_HEIGHT,
        None => 0.,
    };
    let height = bar + 2. * inset + (form + help).max(picture) + status + buttons;
    (width <= WIDE.0 && height <= WIDE.1).then_some((width, height))
}
