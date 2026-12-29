//! The print panel and PDF export use the same row and column boundaries.
//! A filtered or hidden record never takes space on a page.

use std::sync::atomic::AtomicBool;

use olo_print::{Font, Item, Page, Paper};

use crate::{
    Workbook, data,
    format::Align,
    formula::{self, Value},
    preview,
    sheet::{Cell, Selection},
};

type Band = Vec<(usize, f32)>;

fn bands(items: &[(usize, f32)], repeat: usize, room: f32) -> Result<Vec<Band>, String> {
    let repeat = repeat.min(items.len());
    let header = &items[..repeat];
    let occupied: f32 = header.iter().map(|(_, extent)| extent).sum();
    if occupied > room || (occupied >= room - 1. && repeat < items.len()) {
        return Err("The repeating headers fill the page. Choose fewer rows or columns.".into());
    }
    let mut pages = Vec::new();
    let mut current = header.to_vec();
    let mut remaining = room - occupied;
    for &(index, extent) in &items[repeat..] {
        if remaining < extent && current.len() > repeat {
            pages.push(current);
            current = header.to_vec();
            remaining = room - occupied;
        }
        current.push((index, extent.min(remaining)));
        remaining = (remaining - extent).max(0.);
    }
    if !current.is_empty() {
        pages.push(current);
    }
    Ok(pages)
}

pub(crate) fn pages(book: &Workbook, paper: Paper, stop: &AtomicBool, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Vec<Page>, String> {
    let sheet = book.sheet();
    let setup = &sheet.page;
    let result = formula::calculate_book(book, stop, |n| {
        let _ = tick(n);
    });
    tick(0)?;
    let hidden = sheet.layout.filter.as_ref().map(|f| data::filtered_rows(sheet, &result, f, stop)).unwrap_or_default();
    let (width, height) = if setup.landscape { (paper.height, paper.width) } else { (paper.width, paper.height) };
    let margin = f32::from(setup.margin);
    let usable = width - 2. * margin;
    let high = height - 2. * margin - 18.;
    let (a, b) = setup.area.unwrap_or(Selection { anchor: Cell::default(), cursor: sheet.last }).corners();
    let mut cols: Band = (a.col..=b.col).map(|c| (c, f32::from(sheet.layout.width(c)))).filter(|(_, w)| *w > 0.).collect();
    let full: f32 = cols.iter().map(|(_, w)| w).sum();
    let factor = if setup.fit_width { (usable / full).min(1.) } else { 1. };
    if factor < 0.15 {
        return Err("The text would be too small. Turn off Fit to Width or select a smaller print area.".into());
    }
    for (_, size) in &mut cols {
        *size *= factor;
    }
    let rows: Band = (a.row..=b.row).filter(|r| !hidden.contains(r)).map(|r| (r, f32::from(sheet.layout.height(r)) * factor)).filter(|(_, h)| *h > 0.).collect();
    if rows.is_empty() || cols.is_empty() {
        return Err("The print area has no visible cells.".into());
    }
    let horizontal = bands(&cols, setup.repeat_cols, usable)?;
    let vertical = bands(&rows, setup.repeat_rows, high)?;
    let count = horizontal.len() * vertical.len();
    let cells = horizontal.iter().map(Vec::len).sum::<usize>() * vertical.iter().map(Vec::len).sum::<usize>();
    if count > 2048 || cells > 300_000 {
        return Err("Choose a smaller print area or fewer repeating headers.".into());
    }
    let mut output = Vec::with_capacity(count);
    for rows in vertical {
        for cols in &horizontal {
            let mut items = Vec::new();
            let mut y = margin;
            for &(row, h) in &rows {
                tick(output.len() + 1)?;
                let mut x = margin;
                for &(col, w) in cols {
                    let at = Cell { row, col };
                    let value = data::value(sheet, &result, at);
                    let style = data::visible_style(sheet, at, &value);
                    if let Some(color) = style.fill {
                        items.push(Item::Rect { x, y, w, h, color });
                    }
                    if style.border || setup.grid_lines {
                        let color = if style.border { [50; 3] } else { [194, 201, 209] };
                        let width = if style.border { 1. } else { 0.4 };
                        for (from, to) in [((x, y), (x + w, y)), ((x, y), (x, y + h)), ((x + w, y), (x + w, y + h)), ((x, y + h), (x + w, y + h))] {
                            items.push(Item::Line { from, to, width, color });
                        }
                    }
                    if !matches!(value, Value::Empty) {
                        let size = (f32::from(style.size) * factor).min(h * 0.8);
                        let label = style.display(&value);
                        let (text, tw) = preview::fit(&label, size * 1.38, (w - 6. * factor).max(0.));
                        let align = if style.align == Align::Auto && matches!(value, Value::Number(_)) { Align::Right } else { style.align };
                        let left = x + match align {
                            Align::Center => (w - tw) / 2.,
                            Align::Right => w - tw - 3. * factor,
                            _ => 3. * factor,
                        };
                        let font = Font { family: style.family, bold: style.bold, italic: style.italic, mono: false };
                        items.push(Item::Text { x: left, y: y + (h + size * 0.7) * 0.5, text, font, size, color: style.ink.unwrap_or([0; 3]), width: tw, underline: style.underline, strike: false });
                    }
                    x += w;
                }
                y += h;
            }
            let footer = format!("{}  ·  {} / {}", sheet.name, output.len() + 1, count);
            let (text, tw) = preview::fit(&footer, 12., usable);
            items.push(Item::Text { x: margin, y: height - margin - 2., text, font: Font::default(), size: 9., color: [80, 89, 101], width: tw, underline: false, strike: false });
            output.push(Page { width, height, items });
        }
    }
    Ok(output)
}

pub(crate) fn pdf(book: &Workbook, choice: Option<&olo_print::panel::Choice>, stop: &AtomicBool, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Vec<u8>, String> {
    let paper = choice.map(|c| c.paper).or_else(|| olo_print::paper(&book.sheet().page.paper)).unwrap_or_else(olo_print::local_paper);
    let pages = pages(book, paper, stop, tick)?;
    let selected = if let Some((a, b)) = choice.and_then(|c| c.pages) {
        if a == 0 || a > b || a as usize > pages.len() {
            return Err("Choose a page range within this sheet.".into());
        }
        &pages[(a - 1) as usize..(b as usize).min(pages.len())]
    } else {
        pages.as_slice()
    };
    tick(selected.len())?;
    olo_print::pdf(selected, &book.sheet().name)
}
