//! The first sixteen program colors still belong to the PTY. The optional
//! text filter matches against the theme, before correcting low contrast.

use super::{Rgb, TerminalTheme, settings, themes};
use olo_rex_vt::RenderCell;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Palette {
    pub ansi: [Rgb; 16],
    text: Option<[Rgb; 16]>,
}

impl Palette {
    pub(super) fn new(active: &[Rgb; 256], theme: &TerminalTheme, force: bool) -> Self {
        let ansi = *active.first_chunk::<16>().unwrap();
        let text = force.then(|| std::array::from_fn(|i| theme.palette.get(i).copied().unwrap_or(ansi[i])));
        Self { ansi, text }
    }

    pub(super) fn row(&self, minimum: f32) -> Ink<'_> {
        let minimum = if self.text.is_some() { minimum.max(settings::MINIMUM_CONTRAST) } else { minimum };
        Ink { colors: self.text.as_ref(), minimum, last: None }
    }
}

// Repeated cells in a run share the match and contrast calculation. The
// same RGB value can be an explicit ANSI entry or a color to remap.
pub(super) struct Ink<'a> {
    colors: Option<&'a [Rgb; 16]>,
    minimum: f32,
    last: Option<((Rgb, Rgb, bool), Rgb)>,
}

impl Ink<'_> {
    pub(super) fn resolve(&mut self, cell: &RenderCell, glyph: char, fg: Rgb, bg: Rgb, selected: bool) -> Rgb {
        if self.minimum <= 1. || themes::is_graphic_char(glyph) {
            return fg;
        }
        // Claude Code sets its answer marker to white and leaves the
        // paper to the theme. Apply normal contrast when they coincide.
        // Keep concealed text and explicit color pairs hidden.
        if fg == bg && (glyph != '●' || selected || cell.fg.is_none() || cell.bg.is_some() || cell.style.inverse || cell.style.invisible) {
            return fg;
        }
        let map = self.colors.filter(|_| {
            if selected {
                return false;
            }
            // Inverse video puts the program's paper color in the glyph.
            let (rgb, index) = if cell.style.inverse { (cell.bg, cell.style.bg_palette_index) } else { (cell.fg, cell.style.fg_palette_index) };
            rgb.is_some() && index.is_none_or(|i| i >= 16)
        });
        let key = (fg, bg, map.is_some());
        if let Some((previous, ink)) = self.last
            && previous == key
        {
            return ink;
        }
        let matched = map.map_or(fg, |choices| nearest(choices, fg));
        let ink = themes::visible_ink(matched, bg, self.minimum);
        self.last = Some((key, ink));
        ink
    }
}

// Squared sRGB distance. Ties go to the first ANSI index.
fn nearest(palette: &[Rgb; 16], ink: Rgb) -> Rgb {
    let square = |a: u8, b: u8| i32::from(a.abs_diff(b)).pow(2);
    *palette.iter().min_by_key(|c| square(c.r, ink.r) + square(c.g, ink.g) + square(c.b, ink.b)).unwrap()
}

#[cfg(test)]
mod tests;
