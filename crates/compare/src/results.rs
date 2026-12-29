use olo_kit::{
    Bounds, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, Painter, ParentElement as _, Pixels, Styled as _, View as _, agent, div, metrics as m, palette, px, size, style, theme,
    tr,
    widgets::{Cell, Column, ColumnListView, SCROLL_BAR, ScrollView, StringView},
};

use crate::{Report, Status, Workspace, engine::Entry, files::Lines};

impl Workspace {
    pub(super) fn results(&self, report: &Report, height: f32, cx: &Cx<Self>) -> Element {
        let width = f32::from(self.room.width);
        let inner = (width - SCROLL_BAR - m::TIGHT).floor();
        match report {
            Report::Files(lines) => {
                let half = (inner / 2.).floor().max(96.);
                let columns = vec![Column::new("Left", half).no_sort(), Column::new("Right", half).no_sort()];
                let empty = if lines.binary { "Both files have the same bytes." } else { "Both files are empty." };
                ColumnListView::new(cx, "compare-lines", &self.list, columns, lines.rows.len(), |v, cell, g| {
                    if let Some(Report::Files(lines)) = &v.report {
                        paint_line(lines, cell, g);
                    }
                })
                .empty_text(empty)
                .row_key(|v, row| style::key((v.task, row)))
                .on_select(cx.listener(|_, _, cx| cx.invalidate()))
                .into_element()
            }
            Report::Folders(rows) => {
                let count = if self.progress.is_none() && self.changes_only { rows.partition_point(|r| r.status != Status::Same) } else { rows.len() };
                let sizes = width >= 510.;
                let mut tail = vec![Column::new("Status", 126.).no_sort().fits_title()];
                if sizes {
                    tail.push(Column::new("Left size", 98.).no_sort().right().fits_title());
                    tail.push(Column::new("Right size", 98.).no_sort().right().fits_title());
                }
                let name = (inner - tail.iter().map(|c| c.width).sum::<f32>()).max(94.);
                tail.insert(0, Column::new("Path", name).no_sort());
                ColumnListView::new(cx, "compare-folders", &self.list, tail, count, |v, cell, g| {
                    if let Some(Report::Folders(rows)) = &v.report
                        && let Some(row) = rows.get(cell.row)
                    {
                        paint_entry(row, cell, g);
                    }
                })
                .row_key(|v, row| style::key((v.task, row, v.progress.is_some())))
                .empty_text(if rows.is_empty() { "Both folders are empty." } else { "No differences." })
                .type_select(|v, row| {
                    if let Some(Report::Folders(rows)) = &v.report
                        && let Some(entry) = rows.get(row)
                    {
                        return entry.path.to_string_lossy().into_owned().into();
                    }
                    "".into()
                })
                .on_open(cx.listener(|v, &row, cx| {
                    v.list.select_row(row);
                    v.command("inspect", cx);
                }))
                .on_select(cx.listener(|_, _, cx| cx.invalidate()))
                .into_element()
            }
            Report::Images(images) => {
                let mut panes = div().size_full().flex().gap(px(m::SPACING));
                for side in 0..if self.difference { 1 } else { 2 } {
                    let (w, h) = images.originals[side].dimensions();
                    let caption = if self.difference { tr!("White marks changed pixels.").to_owned() } else { format!("{w} × {h}") };
                    let mut pane = div().flex_1().min_w_0().min_h_0().flex().flex_col();
                    if height >= 95. {
                        pane = pane.child(StringView::new(caption).centred(true).cut(true).dim(true));
                    }
                    let mut canvas = cx.canvas(move |v, g, b| v.paint_image(side, g, b)).size_full().flex_shrink_0();
                    if side == 0 {
                        canvas = canvas.on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                            if v.canvas != b.size {
                                v.canvas = b.size;
                                v.fit(cx);
                            }
                        }));
                    }
                    let well = ScrollView::new(&self.wells[side]).vertical(false).horizontal(false).scrolls_itself(true).background(theme::palette().document_background).child(canvas);
                    panes = panes.child(pane.child(div().relative().flex_1().min_h_0().child(well)));
                }
                panes
            }
        }
    }

    fn paint_image(&self, side: usize, g: &mut Painter, b: Bounds<Pixels>) {
        let Some(Report::Images(images)) = &self.report else { return };
        let preview = self.preview.as_ref().filter(|p| p.request.difference == self.difference);
        let scale = g.scale_factor();
        // As in ImageView, the last preview stands in at the current
        // size while the worker prepares the exact device pixels.
        let Some(request) = self.request(scale) else { return };
        let fitted = images.fitted(request);
        let (w, h) = fitted.extent;
        let common = style::snap_centred(g, b.center(), w as f32 / scale, h as f32 / scale);
        let (fw, fh) = fitted.sizes[side];
        let picture = Bounds::new(common.origin, size(px(fw as f32 / scale), px(fh as f32 / scale)));
        if let Some(image) = preview.and_then(|p| p.frames.get(side)) {
            let _ = g.paint_image(picture, Default::default(), image.clone(), 0, false);
        }
        let busy = preview.is_none_or(|p| p.request != request);
        let name = if self.difference {
            tr!("Difference")
        } else if side == 0 {
            tr!("Left image")
        } else {
            tr!("Right image")
        };
        agent::record(g, agent::Node { role: "Image", name: Some(name.into()), bounds: picture, enabled: true, busy, ..Default::default() });
    }
}

fn paint_line(lines: &Lines, cell: &mut Cell, g: &mut Painter) {
    let Some(row) = lines.rows.get(cell.row) else { return };
    let Some(data) = &row.cells[cell.column] else { return };
    let p = theme::palette();
    let accent = if cell.column == 0 { p.failure } else { p.success };
    let (ground, number_ink) = if row.changed && !cell.selected {
        let fill = palette::mix(cell.ground, accent, 0.12);
        style::fill_rect(g, cell.bounds, style::c(fill));
        (fill, style::c(palette::readable(accent, fill, 4.5)))
    } else {
        (cell.ground, if cell.selected { cell.text_color } else { style::secondary_on(&p, cell.ground) })
    };
    let mark = if !row.changed {
        " "
    } else if cell.column == 0 {
        "−"
    } else {
        "+"
    };
    let number = if lines.binary { format!("{:X} {mark}", data.number) } else { format!("{} {mark}", data.number) };
    let digits = if lines.binary { lines.sizes[0].max(lines.sizes[1]).max(255).ilog(16) + 1 } else { lines.rows.len().max(99).ilog10() + 1 };
    let gutter = px(m::CELL_INSET + (digits + 2) as f32 * 8.);
    let x = cell.bounds.left() + gutter;
    style::label_fit(g, x, cell.bounds.center().y, style::Align::Right, number.clone(), style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL), number_ink, gutter - px(m::CELL_INSET));
    cell.say(number);
    if cell.bounds.size.width > gutter + px(2. * m::CELL_INSET) {
        cell.bounds.origin.x = x;
        cell.bounds.size.width -= gutter;
        let ink = if cell.selected { cell.text_color } else { style::c(palette::readable(p.list_item_text, ground, 4.5)) };
        if row.changed {
            cell.name_with(g, data.text.clone(), style::mono_font(FontWeight::NORMAL), ink);
        } else {
            cell.text_with(g, data.text.clone(), style::mono_font(FontWeight::NORMAL), ink);
        }
    }
}

fn paint_entry(entry: &Entry, cell: &mut Cell, g: &mut Painter) {
    let font = style::ui_font(FontWeight::NORMAL);
    let ink = cell.text_color;
    match cell.column {
        0 => {
            let mut name = entry.path.to_string_lossy().into_owned();
            if entry.sizes == [None, None] && matches!(entry.status, Status::Same | Status::Left | Status::Right) {
                name.push('/');
            }
            cell.name_with(g, name, font, ink);
        }
        1 => {
            let p = theme::palette();
            let (text, accent) = match entry.status {
                Status::TypeChanged => (tr!("Type changed"), Some(p.warning)),
                Status::Changed => (tr!("Changed"), None),
                Status::Same => (tr!("Same"), None),
                Status::Left => (tr!("Left only"), None),
                Status::Right => (tr!("Right only"), None),
                Status::Unreadable => (tr!("Couldn’t read"), Some(p.failure)),
                Status::SkippedLink => (tr!("Skipped link"), Some(p.warning)),
                Status::Special => (tr!("Special file"), Some(p.warning)),
            };
            let color = match accent {
                Some(accent) if !cell.selected => style::c(palette::readable(accent, cell.ground, 4.5)),
                _ if !cell.selected && entry.status == Status::Same => style::secondary_on(&p, cell.ground),
                _ => ink,
            };
            cell.text_with(g, text, font, color);
        }
        side => {
            if let Some(n) = entry.sizes[side - 2] {
                cell.text(g, olo_kit::files::format_size(n));
            } else if entry.status == Status::TypeChanged {
                cell.text(g, tr!("Folder"));
            }
        }
    }
}
