//! Pick a starting size before the first frame. The desktop restores
//! saved windows separately. A resize or live edit never runs this policy.

use olo_kit::metrics as m;
use otalk_lang::{
    Program,
    ast::Sort,
    bindings::Control,
    emit::{Code, ElementUse, Op},
};

mod preview;

const WIDE: (f32, f32) = (840., 560.);

/// Choose a resizable window for the controls in the compiled view.
/// Read only view instructions. Running a second copy of the app here
/// would also run its startup actions and ask its providers for data.
pub fn opening_size(program: &Program) -> (f32, f32) {
    let about = &program.about;
    let mut size = (about.width as f32, about.height as f32);
    if about.width_given && about.height_given {
        return size;
    }
    let mut plan = Plan::default();
    let mut seen = vec![false; program.funcs.len()];
    let mut pending: Vec<_> = program.view.into_iter().collect();
    while let Some(index) = pending.pop() {
        let index = index as usize;
        if std::mem::replace(&mut seen[index], true) {
            continue;
        }
        for op in &program.funcs[index].ops {
            match *op {
                Op::Call(f) if program.funcs[f as usize].sort == Some(Sort::View) => pending.push(f),
                Op::Element(slot) => {
                    let usage = &program.tables.elements[slot as usize];
                    if let Some(control) = Control::from_index(usage.element) {
                        plan.add(control);
                    }
                }
                _ => {}
            }
        }
    }
    if let Some((width, height)) = plan.preferred(program) {
        if !about.width_given {
            size.0 = width.max(about.min_width as f32);
        }
        if !about.height_given {
            size.1 = height.max(about.min_height as f32);
        }
    } else if plan.matrix
        && !about.height_given
        && let Some(height) = matrix_height(program, size.0)
    {
        size.1 = size.1.min(height).max(about.min_height as f32);
    }
    size
}

#[derive(Default)]
struct Plan {
    wide: bool,
    matrix: bool,
    preview: bool,
    lists: usize,
    captions: usize,
    actions: usize,
    sliders: usize,
    other: usize,
}

impl Plan {
    fn add(&mut self, control: Control) {
        use Control::*;
        match control {
            Workspace | Split | Editor | Table | DataTable | Playfield => self.wide = true,
            kind if crate::controls::platform::document(kind.name()) => self.wide = true,
            Preview | CapturePreview => {
                self.preview = true;
                self.other += 1;
            }
            ToggleMatrix => {
                self.matrix = true;
                self.other += 1;
            }
            ItemList | Rows => self.lists += 1,
            Text => self.captions += 1,
            Button => self.actions += 1,
            Slider => self.sliders += 1,
            Panel | Title | Commands | ActionBar | ListItem | EmptyState | DayTrack | Icon => {}
            _ => self.other += 1,
        }
    }

    // Reserve room for both panes before the renderer picks which one
    // would have to fold. Short lists and single readings can start small.
    fn preferred(&self, program: &Program) -> Option<(f32, f32)> {
        if self.wide {
            Some(if self.preview { preview::size(program).unwrap_or(WIDE) } else { WIDE })
        } else if (1..=3).contains(&self.sliders) {
            Some((480., 348.))
        } else if self.other == 0 && self.lists == 0 && self.captions == 1 && self.actions == 1 {
            Some((320., 240.))
        } else if self.other == 0 && self.lists == 1 && self.actions == 0 {
            Some((400., 280.))
        } else {
            None
        }
    }
}

// Follow each view helper once, carrying the control that contains it.
// Repeated, looping and explicitly sized layouts need the usual room.
fn automatic_view(program: &Program, mut measure: impl FnMut(Option<Control>, Control, &[Op], &ElementUse) -> Option<()>) -> Option<()> {
    let mut seen = vec![false; program.funcs.len()];
    let mut pending = vec![(program.view?, None)];
    while let Some((index, parent)) = pending.pop() {
        if std::mem::replace(&mut seen[index as usize], true) {
            return None;
        }
        let code = &program.funcs[index as usize];
        let mut stack = Vec::new();
        for (at, op) in code.ops.iter().enumerate() {
            let owner = stack.last().copied().or(parent);
            match *op {
                Op::Call(f) if program.funcs[f as usize].sort == Some(Sort::View) => pending.push((f, owner)),
                Op::Jump(target) if target as usize <= at => return None,
                // A split can show a preview or a form in different
                // branches. Only size panes that can appear together.
                Op::JumpFalse(_) | Op::JumpNone(_) | Op::NotCase(..) if owner == Some(Control::Split) => return None,
                Op::NextInt(..) | Op::NextItem(..) | Op::NextEntry(..) => return None,
                Op::Close => {
                    stack.pop()?;
                }
                Op::Element(slot) => {
                    let usage = &program.tables.elements[slot as usize];
                    let control = Control::from_index(usage.element)?;
                    let args = &control.element().args;
                    if usage.args.iter().any(|&i| {
                        let key = args[i as usize].name.as_ref();
                        key.ends_with("height") || key.ends_with("width") || key.starts_with("pad") || key.starts_with("margin") || matches!(key, "grow" | "shrink" | "away")
                    }) {
                        return None;
                    }
                    measure(owner, control, arguments(code, at), usage)?;
                    stack.push(control);
                }
                _ => {}
            }
        }
    }
    Some(())
}

// A matrix caps each row at the width of one cell. Allocate one column
// for row headings and one line for the toolbar. Leave other layouts,
// repeated views and computed headings at the normal opening size.
fn matrix_height(program: &Program, width: f32) -> Option<f32> {
    use Control::*;
    let mut panel = false;
    let mut toolbar = false;
    let mut matrix = None;
    automatic_view(program, |owner, control, values, usage| {
        match (owner, control) {
            (None, Panel) if !panel => panel = true,
            (Some(Panel), Toolbar) if !toolbar => toolbar = true,
            (Some(Panel), ToggleMatrix) if matrix.is_none() && usage.args.starts_with(&[0, 1]) => matrix = Some(matrix_axes(values)?),
            (Some(Toolbar), Button | Choices | CommandMenu) | (Some(CommandMenu), Button) => {}
            _ => return None,
        }
        Some(())
    })?;
    let (rows, columns) = matrix?;
    let available = width - 2. * m::WINDOW_INSET;
    if !toolbar || columns * (m::SMALL_BUTTON_HEIGHT + m::TIGHT) > available * 2. / 3. - m::STACK {
        return None;
    }
    let pitch = (available / (columns + 1.)).min(3. * m::CONTROL_HEIGHT + m::TIGHT);
    Some(m::MENU_BAR_HEIGHT + 2. * m::WINDOW_INSET + m::TOOLBAR_HEIGHT + m::LABEL_ROW + (rows * pitch).ceil())
}

// The emitter writes the arguments in source order before Element.
// Limit the scan to this call so a preceding local cannot supply a value.
fn arguments(code: &Code, at: usize) -> &[Op] {
    let span = code.spans[at];
    let first = code.spans[..at].iter().rposition(|s| s.start < span.start || s.end > span.end).map_or(0, |i| i + 1);
    &code.ops[first..at]
}

fn matrix_axes(values: &[Op]) -> Option<(f32, f32)> {
    let mut ops = values.iter();
    let mut headings = || {
        let mut count = 0;
        loop {
            match *ops.next()? {
                Op::Const(_) => count += 1,
                Op::List(n) if n > 0 && n == count => return Some(n as f32),
                _ => return None,
            }
        }
    };
    Some((headings()?, headings()?))
}

#[cfg(test)]
mod tests;
