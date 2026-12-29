use olo_kit::{
    Bounds, ContentMask, Cx, Element, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, Menu, MouseButton, MouseDownEvent, MouseMoveEvent, Painter, ParentElement as _, Pixels, Point,
    Styled as _, View as _, agent, div, metrics as m, palette, px, size, style, theme, tr,
    widgets::{Cell, Column, ColumnListView, SCROLL_BAR, ScrollView, StringView},
};

use crate::{Report, Status, Workspace, engine::Entry, files::Lines, images::Display};

impl Workspace {
    pub(super) fn diff_lines(&self, lines: &Lines, width: f32, cx: &Cx<Self>) -> Element {
        let inner = (width - SCROLL_BAR - m::TIGHT).floor();
        let unified = !lines.binary && self.editing.unified;
        let folded = !lines.binary && !unified && self.editing.folded;
        let count = if unified {
            lines.unified.len()
        } else if folded {
            lines.compact.len()
        } else {
            lines.rows.len()
        };
        let half = (inner / 2.).floor().max(if lines.binary { 680. } else { 96. });
        let digit = f32::from(style::text_width("0", style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL)));
        let columns = if unified { vec![Column::new("Unified Diff", inner.max(150.)).no_sort()] } else { vec![Column::new("Left", half).no_sort(), Column::new("Right", half).no_sort()] };
        let empty = if folded {
            "No differences."
        } else if lines.binary {
            "Both files have the same bytes."
        } else {
            "Both files are empty."
        };
        ColumnListView::new(cx, "compare-lines", &self.list, columns, count, move |v, cell, g| {
            if let Some(Report::Files(lines)) = &v.report {
                let (index, side) = if unified {
                    let Some(&pair) = lines.unified.get(cell.row) else { return };
                    pair
                } else if folded {
                    let Some(&n) = lines.compact.get(cell.row) else { return };
                    (n, cell.column)
                } else {
                    (cell.row, cell.column)
                };
                paint_line(lines, index, side, v.editing.show_numbers, digit, cell, g);
            }
        })
        .empty_text(empty)
        .row_key(|v, row| style::key((v.task, v.revision, v.editing.generation, v.editing.folded, v.editing.unified, v.editing.show_numbers, row)))
        .on_context(cx.listener(|v, &(row, at), cx| {
            v.list.select_row(row);
            v.row_context(false, at, cx);
        }))
        .on_open(cx.listener(|v, &row, cx| {
            if v.editing.draft.is_none() {
                return;
            }
            v.list.select_row(row);
            let at = v.current_row();
            v.perform("edit", cx);
            v.go(at, cx);
        }))
        .on_select(cx.listener(|_, _, cx| cx.invalidate()))
        .into_element()
    }

    pub(super) fn folder_entries(&self, rows: &[Entry], width: f32, cx: &Cx<Self>) -> Element {
        let inner = (width - SCROLL_BAR - m::TIGHT).floor();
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
        .on_context(cx.listener(|v, &(row, at), cx| {
            v.list.select_row(row);
            v.row_context(true, at, cx);
        }))
        .empty_text(if rows.is_empty() { "Both folders are empty." } else { "No differences." })
        .type_select(|v, row| {
            if let Some(Report::Folders(rows)) = &v.report
                && let Some(entry) = rows.get(row)
            {
                return crate::write::display_path(&entry.path).into();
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

    pub(super) fn image_pane(&self, side: usize, lead: bool, images: &crate::images::Images, height: f32, cx: &Cx<Self>) -> Element {
        let (w, h) = images.originals[side].dimensions();
        let caption = if let Some((x, y)) = self.image.probe {
            let pixel = |i: usize| images.originals[i].get_pixel_checked(x, y).map(|p| format!("#{:02X}{:02X}{:02X}{:02X}", p[0], p[1], p[2], p[3])).unwrap_or_else(|| tr!("Outside image").to_owned());
            match self.image.kind {
                Display::Pair => format!("({x}, {y})  {}", pixel(side)),
                Display::Blink => {
                    let current = if self.image.right { tr!("Right image") } else { tr!("Left image") };
                    format!("{current} · ({x}, {y})  {}", pixel(usize::from(self.image.right)))
                }
                _ => format!("({x}, {y})  {}  /  {}", pixel(0), pixel(1)),
            }
        } else {
            match self.image.kind {
                Display::Difference => tr!("White marks changed pixels.").to_owned(),
                Display::Pair => format!("{w} × {h}"),
                Display::Blink => {
                    if self.image.right {
                        tr!("Right image").to_owned()
                    } else {
                        tr!("Left image").to_owned()
                    }
                }
                _ => format!("{} × {}", images.extent.0, images.extent.1),
            }
        };
        let mut pane = div().size_full().min_w_0().min_h_0().flex().flex_col();
        if height >= 95. {
            pane = pane.child(StringView::new(caption).centred(true).cut(true).dim(true));
        }
        let mut canvas = cx
            .canvas(move |v, g, b| v.paint_image(side, g, b))
            .size_full()
            .flex_shrink_0()
            .on_mouse_move(cx.listener(move |v, e: &MouseMoveEvent, cx| v.probe(side, e.position, false, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(move |v, e: &MouseDownEvent, cx| v.probe(side, e.position, true, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v, e: &MouseDownEvent, cx| {
                    let menu = Menu::new("Images")
                        .item("Copy Left Image", "copy-image-left")
                        .item("Copy Right Image", "copy-image-right")
                        .separator()
                        .item("Zoom In", "zoom-in")
                        .item("Zoom Out", "zoom-out")
                        .item("Fit Images", "zoom-fit");
                    v.context(menu, e.position, cx);
                }),
            );
        if lead {
            canvas = canvas.on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.canvas != b.size {
                    v.canvas = b.size;
                    v.fit(cx);
                }
            }));
        }
        let well = ScrollView::new(&self.wells[side]).vertical(false).horizontal(false).scrolls_itself(true).background(theme::palette().document_background).child(canvas);
        pane.child(div().relative().flex_1().min_h_0().child(well))
    }

    pub(super) fn context(&self, menu: Menu, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let choose = cx.listener(|v, cmd: &str, cx| {
            v.perform(cmd, cx);
        });
        olo_kit::menu::context_menu(cx, menu, at, choose);
    }

    fn row_context(&self, folder: bool, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let menu = if folder {
            let inspect = self.selected().is_some_and(|r| r.can_open());
            Menu::new("Folders")
                .item("Compare as Files", "inspect-files")
                .enabled(inspect)
                .item("Compare as Images", "inspect-images")
                .enabled(inspect)
                .separator()
                .item("Preview Left to Right…", "sync-right")
                .item("Preview Right to Left…", "sync-left")
        } else if self.editing.draft.is_none() {
            Menu::new("Files").item("Previous Page", "page-prev").item("Next Page", "page-next")
        } else {
            let change = self.lines().is_some_and(|l| l.rows.get(self.current_row()).is_some_and(|r| r.changed));
            Menu::new("Files")
                .item("Edit Both Sides", "edit")
                .item("Copy Change to Left", "copy-left")
                .enabled(change)
                .item("Copy Change to Right", "copy-right")
                .enabled(change)
                .separator()
                .item("Unified Diff", "unified")
                .item("Fold Unchanged Lines", "fold")
        };
        self.context(menu, at, cx);
    }

    fn probe(&mut self, side: usize, at: Point<Pixels>, select: bool, cx: &mut Cx<Self>) {
        let Some(Report::Images(images)) = &self.report else { return };
        let scale = cx.scale_factor();
        let Some(request) = self.request(scale) else { return };
        let fit = images.fitted(request);
        // A self-scrolling canvas does not track a ScrollHandle. Use the
        // actual snapped image rectangle, including any letterboxing.
        let bounds = self.image_bounds[side].get();
        let x = f32::from(at.x - bounds.left()) / f32::from(bounds.size.width);
        let y = f32::from(at.y - bounds.top()) / f32::from(bounds.size.height);
        let pos = ((0.0..1.).contains(&x) && (0.0..1.).contains(&y)).then(|| (fit.origin.0 + (x * fit.crop.0 as f32) as u32, fit.origin.1 + (y * fit.crop.1 as f32) as u32));
        if self.image.probe != pos || select {
            self.image.probe = pos;
            if select {
                self.image.center = pos;
                self.fit(cx);
            }
            cx.invalidate();
        }
    }

    fn paint_image(&self, side: usize, g: &mut Painter, b: Bounds<Pixels>) {
        let Some(Report::Images(images)) = &self.report else { return };
        let scale = g.scale_factor();
        let Some(request) = self.request(scale) else { return };
        let preview = self.preview.as_ref().filter(|p| p.request.difference == request.difference);
        let fit = images.fitted(request);
        let (w, h) = fit.extent;
        let common = style::snap_centred(g, b.center(), w as f32 / scale, h as f32 / scale);
        self.image_bounds[side].set(common);
        let bounds = |n: usize| {
            let (fw, fh) = fit.sizes[n];
            Bounds::new(common.origin, size(px(fw as f32 / scale), px(fh as f32 / scale)))
        };
        let draw = |g: &mut Painter, n: usize| {
            if fit.sizes[n].0 > 0
                && fit.sizes[n].1 > 0
                && let Some(image) = preview.and_then(|p| p.frames.get(n))
            {
                let _ = g.paint_image(bounds(n), Default::default(), image.clone(), 0, false);
            }
        };
        let amount = f32::from(self.image.amount) / 100.;
        let caption = match self.image.kind {
            Display::Reveal => {
                let mut left = common;
                left.size.width *= amount;
                let mut right = common;
                right.origin.x += left.size.width;
                right.size.width -= left.size.width;
                g.with_content_mask(Some(ContentMask { bounds: left }), |g| draw(g, 0));
                g.with_content_mask(Some(ContentMask { bounds: right }), |g| draw(g, 1));
                style::vline(g, right.left(), common.top(), common.bottom(), style::c(theme::palette().selection_edge()));
                tr!("Reveal")
            }
            Display::Overlay => {
                draw(g, 0);
                g.with_element_opacity(Some(amount), |g| draw(g, 1));
                tr!("Overlay")
            }
            Display::Blink => {
                draw(g, usize::from(self.image.right));
                tr!("Blink")
            }
            Display::Difference => {
                draw(g, 0);
                tr!("Difference")
            }
            Display::Pair => {
                draw(g, side);
                if side == 0 { tr!("Left image") } else { tr!("Right image") }
            }
        };
        let busy = preview.is_none_or(|p| p.request != request);
        let picture = if self.image.kind == Display::Pair { bounds(side) } else { common };
        agent::record(g, agent::Node { role: "Image", name: Some(caption.into()), bounds: picture, enabled: true, busy, ..Default::default() });
    }
}

pub(super) fn colors(lines: &Lines, side: usize, line: usize, text: &str) -> Vec<(std::ops::Range<usize>, Hsla)> {
    let p = theme::palette();
    lines.colors[side].get(line).into_iter().flatten().filter_map(|(r, c)| text.get(r.clone()).map(|_| (r.clone(), style::c(p.syntax(*c))))).collect()
}

fn paint_line(lines: &Lines, index: usize, side: usize, numbers: bool, digit: f32, cell: &mut Cell, g: &mut Painter) {
    let Some(row) = lines.rows.get(index) else { return };
    let Some(data) = &row.cells[side] else { return };
    let p = theme::palette();
    let accent = if side == 0 { p.failure } else { p.success };
    let (ground, number_ink) = if row.changed && !cell.selected {
        let fill = palette::mix(cell.ground, accent, 0.12);
        style::fill_rect(g, cell.bounds, style::c(fill));
        (fill, style::c(palette::readable(accent, fill, 4.5)))
    } else {
        (cell.ground, if cell.selected { cell.text_color } else { style::secondary_on(&p, cell.ground) })
    };
    let mark = if !row.changed {
        " "
    } else if side == 0 {
        "−"
    } else {
        "+"
    };
    let digits = if lines.binary {
        lines.sizes[0].max(lines.sizes[1]).max(255).ilog(16) + 1
    } else if numbers {
        lines.rows.len().max(99).ilog10() + 1
    } else {
        0
    };
    let number = if lines.binary {
        format!("{:0width$X} {mark}", data.number, width = digits as usize)
    } else if numbers {
        format!("{} {mark}", data.number)
    } else {
        mark.to_string()
    };
    let gutter = px(m::CELL_INSET + ((digits + 2) as f32 * digit).ceil());
    let x = cell.bounds.left() + gutter;
    let (anchor, alignment) = if lines.binary { (cell.bounds.left() + px(m::CELL_INSET), style::Align::Left) } else { (x, style::Align::Right) };
    style::label_fit(g, anchor, cell.bounds.center().y, alignment, number.clone(), style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL), number_ink, gutter - px(m::CELL_INSET));
    cell.say(number);
    if cell.bounds.size.width > gutter + px(2. * m::CELL_INSET) {
        cell.bounds.origin.x = x;
        cell.bounds.size.width -= gutter;
        let ink = if cell.selected { cell.text_color } else { style::c(palette::readable(p.list_item_text, ground, 4.5)) };
        let spans = if lines.binary || cell.selected { Vec::new() } else { colors(lines, side, data.number.saturating_sub(1) as usize, &data.text) };
        let highlight = style::c(palette::mix(ground, accent, 0.34));
        let runs = olo_kit::search::runs(&data.text, &style::mono_font(FontWeight::NORMAL), ink, &spans, &data.marks, highlight);
        cell.text_runs(g, data.text.clone(), &runs);
    }
}

fn paint_entry(entry: &Entry, cell: &mut Cell, g: &mut Painter) {
    let font = style::ui_font(FontWeight::NORMAL);
    let ink = cell.text_color;
    match cell.column {
        0 => {
            let mut name = crate::write::display_path(&entry.path);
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
                Status::Backup => (tr!("Backup"), None),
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
