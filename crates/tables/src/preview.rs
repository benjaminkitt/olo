//! Tracker uses this reader on its worker without opening a toolkit window.

use std::sync::{OnceLock, atomic::AtomicBool};

use ab_glyph::{Font, FontVec, ScaleFont, point};
use fontdb::{Database, Family, Query};

use crate::{
    data,
    format::Align,
    formula::{self, Value},
    sheet::{COLS, Cell, ROWS, column},
    workbook::Workbook,
};

fn face() -> Option<&'static FontVec> {
    static FACE: OnceLock<Option<FontVec>> = OnceLock::new();
    FACE.get_or_init(|| {
        let mut db = Database::new();
        db.load_system_fonts();
        let id = db.query(&Query { families: &[Family::Name("Noto Sans"), Family::Name("DejaVu Sans"), Family::Name("Liberation Sans"), Family::SansSerif], ..Default::default() })?;
        db.with_face_data(id, |bytes, index| FontVec::try_from_vec_and_index(bytes.to_vec(), index).ok()).flatten()
    })
    .as_ref()
}

pub(crate) fn fit(text: &str, size: f32, space: f32) -> (String, f32) {
    let scaled = face().map(|f| f.as_scaled(size));
    let mut width = 0.;
    let mut label = String::new();
    for ch in text.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        let n = scaled.as_ref().map_or(size * 0.6, |f| f.h_advance(f.glyph_id(ch)));
        if width + n > space {
            break;
        }
        width += n;
        label.push(ch);
    }
    (label, width)
}

struct Image {
    data: Vec<u8>,
    width: u32,
    height: u32,
}

impl Image {
    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, color: [u8; 3]) {
        for j in y..(y + h).min(self.height) {
            for i in x..(x + w).min(self.width) {
                let at = ((j * self.width + i) * 4) as usize;
                self.data[at..at + 3].copy_from_slice(&color);
            }
        }
    }

    fn label(&mut self, text: &str, x: u32, y: u32, w: u32, h: u32, color: [u8; 3], align: Align) {
        let Some(font) = face() else { return };
        if h < 6 || w < 6 {
            return;
        }
        let size = (h as f32 * 0.85).min(30.);
        let scaled = font.as_scaled(size);
        let (text, width) = fit(text, size, (w - 5) as f32);
        let mut left = x as f32
            + match align {
                Align::Center => (w as f32 - width) / 2.,
                Align::Right => w as f32 - 3. - width,
                _ => 3.,
            };
        let base = (y as f32 + (h as f32 - size) / 2. + scaled.ascent()).round();
        for ch in text.chars() {
            let id = font.glyph_id(ch);
            let glyph = id.with_scale_and_position(size, point(left, base));
            if let Some(outline) = font.outline_glyph(glyph) {
                let min = outline.px_bounds().min;
                outline.draw(|a, b, alpha| {
                    let i = min.x as i32 + a as i32;
                    let j = min.y as i32 + b as i32;
                    if i >= x as i32 && j >= y as i32 && (i as u32) < (x + w).min(self.width) && (j as u32) < (y + h).min(self.height) {
                        let at = ((j as u32 * self.width + i as u32) * 4) as usize;
                        for (pixel, c) in self.data[at..at + 3].iter_mut().zip(color) {
                            *pixel = (f32::from(*pixel) * (1. - alpha) + f32::from(c) * alpha).round() as u8;
                        }
                    }
                });
            }
            left += scaled.h_advance(id);
        }
    }
}

/// A bounded RGBA thumbnail plus a short description of the active sheet.
pub fn preview(bytes: &[u8], edge: u32) -> Option<(Vec<u8>, u32, u32, String)> {
    if edge == 0 {
        return None;
    }
    let book = Workbook::decode(bytes, &mut |_| Ok(())).ok()?;
    let sheet = book.sheet();
    let stop = AtomicBool::new(false);
    let results = formula::calculate_book(&book, &stop, |_| {});
    let hidden = sheet.layout.filter.as_ref().map(|f| data::filtered_rows(sheet, &results, f, &stop)).unwrap_or_default();
    let width = edge.min(2048);
    let height = (width * 3 / 4).max(1);
    let scale = width as f32 / 530.;
    let row_label = (scale * 40.).round().max(1.) as u32;
    let head = (scale * 26.).round().max(1.) as u32;
    let mut image = Image { data: vec![255; (width * height * 4) as usize], width, height };
    let line = [184, 197, 207];
    let ink = [40, 58, 71];
    let labels = [229, 235, 240];
    image.fill(0, 0, width, height, line);
    image.fill(0, 0, width, head - 1, labels);
    image.fill(0, 0, row_label - 1, height, labels);
    let mut cols = Vec::new();
    let mut x = row_label;
    for col in 0..COLS {
        if x >= width {
            break;
        }
        let w = sheet.layout.width(col);
        if w == 0 {
            continue;
        }
        let w = (scale * f32::from(w)).round().max(1.) as u32;
        image.label(&column(col), x, 0, w, head, ink, Align::Center);
        cols.push((col, x, w));
        x += w;
    }
    let mut y = head;
    for row in 0..ROWS {
        if y >= height {
            break;
        }
        let h = sheet.layout.height(row);
        if hidden.contains(&row) || h == 0 {
            continue;
        }
        let h = (scale * f32::from(h)).round().max(1.) as u32;
        image.label(&(row + 1).to_string(), 0, y, row_label, h, ink, Align::Right);
        for &(col, x, w) in &cols {
            let at = Cell { col, row };
            let value = data::value(sheet, &results, at);
            let style = data::visible_style(sheet, at, &value);
            image.fill(x, y, w - 1, h - 1, style.fill.unwrap_or([255; 3]));
            let align = if style.align == Align::Auto && matches!(value, Value::Number(_)) { Align::Right } else { style.align };
            image.label(&style.display(&value), x, y, w, h, style.ink.unwrap_or(ink), align);
        }
        y += h;
    }
    let meta = olo_kit::tr!("{} · {} × {} · {} sheets", sheet.name, sheet.last.row + 1, sheet.last.col + 1, book.sheets.len());
    Some((image.data, width, height, meta))
}
