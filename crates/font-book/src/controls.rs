use std::{collections::HashMap, sync::Arc};

use olo_kit::{
    Bounds, ClipboardItem, Cx, Element, FontWeight, InteractiveElement as _, ParentElement as _, Pixels, ScrollHandle, SharedString, Styled as _, View, agent, canvas, clipboard, div, files,
    metrics as m, point, px, style, theme, tr,
    widgets::{ArrowButton, Button, Column, ColumnListView, MenuField, SCROLL_BAR, ScrollView, StringView, TextControl, control, list_height, turning_of},
    words,
};

use super::{Change, Mode, Sheet, Workspace, library, preview};

fn row() -> Element {
    div().flex().items_center().gap(px(m::TIGHT)).h(px(m::CONTROL_HEIGHT)).flex_shrink_0().min_w_0()
}

fn stretch() -> Element {
    div().flex_1().min_w_0().min_h_0()
}

fn count(n: usize, one: &'static str, many: &'static str) -> String {
    if n == 1 { words::tr(one).to_owned() } else { words::fill(words::tr(many), &[&style::thousands(n)]) }
}

impl Workspace {
    pub(super) fn controls(&self, cx: &Cx<Self>) -> Element {
        let w = f32::from(self.room.width);
        let h = f32::from(self.room.height);
        if w == 0. || h == 0. {
            return div();
        }
        let wide = w >= 602.;
        let compact = h < 175.;
        let single = !wide && h < 310.;
        let gap = if compact { m::TIGHT } else { m::SPACING };
        let footer = !compact || self.can_stop();
        let height = h - if footer { m::CONTROL_HEIGHT + gap } else { 0. };
        let mut body = stretch().flex();
        if wide {
            let sidebar = (w * 0.30).round().clamp(206., 320.);
            body = body.gap(px(m::SECTION)).child(div().w(px(sidebar)).flex_shrink_0().min_h_0().child(self.catalog(cx, sidebar, false))).child(stretch().child(self.detail(
                cx,
                w - sidebar - m::SECTION,
                false,
            )));
        } else if single {
            if self.show_list || self.selected.is_none() {
                body = body.child(self.catalog(cx, w, true));
            } else {
                body = body.child(self.detail(cx, w, true));
            }
        } else {
            let list_height = ((height * 0.36) / 2.).round() * 2.;
            body = body.flex_col().gap(px(gap)).child(div().h(px(list_height)).flex_shrink_0().child(self.catalog(cx, w, true))).child(stretch().child(self.detail(cx, w, false)));
        }
        let mut root = div().size_full().min_h_0().min_w_0().flex().flex_col().gap(px(gap)).child(body);
        if footer {
            root = root.child(self.footer(cx, w));
        }
        root
    }

    fn catalog(&self, cx: &Cx<Self>, width: f32, narrow: bool) -> Element {
        let menu = MenuField::new("font-filter", library::FILTERS.iter().copied().map(Into::into).collect(), self.filter).name("Collection").on_change(cx.listener(|v, &index, cx| {
            v.filter = index;
            v.wanted = None;
            v.filter(cx);
        }));
        let search = stretch().h(px(m::CONTROL_HEIGHT)).child(&self.search);
        let mut panel = div().size_full().flex().flex_col().gap(px(m::TIGHT)).min_h_0();
        if narrow {
            panel = panel.child(row().child(search).child(menu));
        } else {
            let families = count(self.families.len(), "1 family", "{} families");
            let room = width - menu.natural_width() - m::TIGHT;
            let label =
                if f32::from(style::text_width(families.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() <= room { families } else { style::thousands(self.families.len()) };
            panel =
                panel.child(row().child(menu).child(stretch().child(StringView::new(label).right(true).dim(true).cut(true)))).child(div().h(px(m::CONTROL_HEIGHT)).flex_shrink_0().child(&self.search));
        }
        let styles = Column::new("Styles", 54.).right().no_sort().fits_title();
        let columns = vec![Column::new("Family", width - styles.width - SCROLL_BAR - m::TIGHT).no_sort(), styles];
        let empty = if self.scanning.is_some() || self.filtering.is_some() {
            "Finding fonts…"
        } else if self.filter == 4 {
            "No removed fonts"
        } else {
            "No matching fonts"
        };
        let list = ColumnListView::new(cx, "font-book-families", &self.list, columns, self.families.len(), |v, cell, g| {
            let Some(family) = v.families.get(cell.row) else { return };
            if cell.column == 0 {
                cell.text(g, family.name.clone());
            } else {
                cell.text(g, style::thousands(family.styles.len()));
            }
        })
        .empty_text(empty)
        .type_select(|v, row| v.families[row].name.clone().into())
        .row_key(|v, row| style::key((&v.families[row].name, v.families[row].styles.len())))
        .on_select(cx.listener(|v, _, cx| v.show_family(cx)))
        .on_open(cx.listener(|v, _, cx| {
            v.show_list = false;
            cx.invalidate();
        }))
        .on_click(cx.listener(|v, _, cx| {
            if v.show_list {
                v.show_list = false;
                cx.invalidate();
            }
        }));
        panel.child(stretch().child(list).on_bounds_changed(cx.listener(|v, bounds: &Bounds<Pixels>, cx| {
            v.reveal_family(cx, f32::from(bounds.size.height) - list_height(0, m::LIST_ROW, true));
        })))
    }

    // Start on a whole row when the list first opens or changes height.
    // Centering by pixels can leave part of a name under the header.
    pub(super) fn reveal_family(&self, cx: &mut Cx<Self>, height: f32) {
        let Some(row) = self.list.selected_row() else { return };
        let visible = (height / m::LIST_ROW).floor().max(1.) as usize;
        let last_start = self.families.len().saturating_sub((height / m::LIST_ROW).ceil() as usize);
        let first = row.saturating_sub(visible / 2).min(last_start).max((row + 1).saturating_sub(visible));
        self.list.scroll().set_offset_once_laid_out(cx, point(px(0.), px(-(first as f32) * m::LIST_ROW)));
    }

    fn detail(&self, cx: &Cx<Self>, width: f32, single: bool) -> Element {
        let mut panel = div().size_full().flex().flex_col().gap(px(m::TIGHT)).min_h_0().min_w_0();
        let Some(font) = &self.selected else {
            let busy = self.scanning.is_some() || self.filtering.is_some();
            let prompt = if busy {
                "Finding fonts…"
            } else if self.filter == 4 {
                "Removed fonts appear here."
            } else {
                "Try another name or collection."
            };
            let mut message = div().size_full().flex().flex_col().justify_center().items_center().gap(px(m::SPACING));
            if busy {
                message = message.child(turning_of(m::LABEL_ROW));
            }
            return message.child(StringView::new(prompt).dim(true).centred(true).cut(true));
        };
        let mut head = row();
        let mut space = width;
        if single {
            let show = Button::new("Fonts").min_width(0.).on_click(cx.listener(|v, _, cx| {
                v.show_list = true;
                v.list.focus(cx);
                cx.invalidate();
            }));
            space -= show.natural_width() + m::TIGHT;
            head = head.child(show);
        }
        let heading = if single { style::PLAIN_SIZE } else { style::LEAD_SIZE };
        head = head.child(stretch().child(StringView::new(font.family.clone()).bold(true).size(heading).beside(style::PLAIN_SIZE).cut(true)));
        let mut number_width = 2. * m::CONTROL_HEIGHT + 3. * m::TIGHT;
        if self.mode == Mode::Glyphs {
            number_width = Button::new("Find").min_width(number_width).natural_width();
        }
        let weights = if font.weights.len() > 1 {
            let choices = font.weights.iter().map(|n| n.to_string().into()).collect();
            let selected = font.weights.iter().position(|&w| w == self.weight).unwrap_or_default();
            let mut menu = MenuField::new("font-weight", choices, selected).name("Font weight").on_change(cx.listener(|v, &i: &usize, cx| {
                if let Some(&w) = v.selected.as_ref().and_then(|f| f.weights.get(i)) {
                    v.weight = w;
                    cx.invalidate();
                }
            }));
            let extra = (number_width - menu.natural_width()).max(0.);
            if space >= 500. {
                menu = menu.label("Weight:");
            }
            let field_width = menu.natural_width() + extra;
            space -= field_width + m::TIGHT;
            Some(menu.width(field_width))
        } else {
            None
        };
        if let Some(family) = self.list.state().single().and_then(|row| self.families.get(row)) {
            let mut names = HashMap::new();
            let mut copies = HashMap::new();
            for face in &family.styles {
                *names.entry(&face.style).or_insert(0) += 1;
                *copies.entry((&face.style, face.source)).or_insert(0) += 1;
            }
            let options: Vec<SharedString> = family
                .styles
                .iter()
                .map(|f| {
                    if copies[&(&f.style, f.source)] > 1 {
                        format!("{} · {} · {}", f.style, f.source.title(), files::display_basename(f.path.file_name().unwrap_or_default())).into()
                    } else if names[&f.style] > 1 {
                        format!("{} · {}", f.style, f.source.title()).into()
                    } else {
                        f.style.clone().into()
                    }
                })
                .collect();
            let selected = family.styles.iter().position(|f| f == font).unwrap_or_default();
            let shown = options[selected].clone();
            let menu = MenuField::new("font-style", options, selected).name("Style").said(shown).said_short(font.style.clone()).on_change(cx.listener(|v, &index, cx| {
                let row = v.list.state().single();
                if let Some(font) = row.and_then(|i| v.families.get(i)).and_then(|f| f.styles.get(index)).cloned() {
                    v.wanted = None;
                    v.select(font, cx);
                }
            }));
            let width = menu.natural_width().max(92.).min((space * 0.52).max(72.));
            head = head.child(menu.width(width));
        }
        if let Some(weights) = weights {
            head = head.child(weights);
        }
        panel = panel.child(head);
        let fields = match self.mode {
            Mode::Specimen => {
                let index = preview::SIZES.iter().position(|n| *n == self.size).unwrap_or_default();
                let options = preview::SIZES.iter().map(|n| tr!("{} pt", n).into()).collect();
                let sizes = MenuField::new("font-size", options, index).name("Size").on_change(cx.listener(|v, &index: &usize, cx| {
                    if let Some(&size) = preview::SIZES.get(index) {
                        v.size = size;
                        cx.invalidate();
                    }
                }));
                let width = sizes.natural_width().max(number_width);
                row().child(stretch().child(TextControl::new(cx, &self.sample))).child(sizes.width(width))
            }
            Mode::Glyphs => {
                let pages = self.sheet.as_ref().map_or(0, |sheet| sheet.data.chars.len().div_ceil(preview::PAGE));
                let prev = ArrowButton::back("Previous Page").enabled(self.page > 0).on_click(cx.listener(|v, _, cx| v.change_page(v.page.saturating_sub(1), cx)));
                let next = ArrowButton::on("Next Page").enabled(self.page + 1 < pages).on_click(cx.listener(|v, _, cx| v.change_page(v.page + 1, cx)));
                let mut bar = row().child(prev);
                if width >= 280. {
                    let current = format!("{} / {}", (self.page + 1).min(pages), pages);
                    let page_width = style::text_width(format!("{pages} / {pages}"), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
                    bar = bar.child(div().w(px(f32::from(page_width).ceil())).flex_shrink_0().child(StringView::new(current).centred(true).cut(true).dim(true)));
                }
                bar.child(next).child(stretch().child(TextControl::new(cx, &self.jump))).child(Button::new("Find").min_width(number_width).on_click(cx.listener(|v, _, cx| v.find_character(cx))))
            }
            Mode::Info => row().child(stretch().child(StringView::new(files::display_basename(font.path.file_name().unwrap_or_default())).name(true).dim(true).cut(true))),
        };
        panel = panel.child(fields);
        let mut content = ScrollView::new(&self.scroll).background(theme::palette().document_background);
        let room = (width - SCROLL_BAR - m::TIGHT).max(1.);
        if let Some(issue) = &self.preview_error {
            content = content.child(div().p(px(m::SPACING)).child(StringView::new(issue.clone()).color(style::c(theme::palette().failure)).wrap(true)));
        } else if let Some(sheet) = &self.sheet {
            content = content.child(match self.mode {
                Mode::Specimen => specimen(sheet, room),
                Mode::Glyphs => self.glyphs(cx, sheet, room),
                Mode::Info => information(sheet, room),
            });
        } else {
            content = content.child(div().p(px(m::SPACING)).child(StringView::new("Loading font…").dim(true)));
        }
        panel.child(stretch().child(content))
    }

    fn change_page(&mut self, page: usize, cx: &mut Cx<Self>) {
        self.page = page;
        self.notice = None;
        self.scroll = ScrollHandle::new();
        cx.invalidate();
    }

    fn footer(&self, cx: &Cx<Self>, width: f32) -> Element {
        let mut bar = row();
        let busy = self.can_stop();
        let mut status = if self.changing.is_some() {
            tr!("Updating fonts…").into()
        } else if self.inspecting.is_some() {
            tr!("Checking font…").into()
        } else if self.scanning.is_some() {
            count(self.incoming.len(), "1 face found", "{} faces found")
        } else if let Some(note) = &self.notice {
            note.clone()
        } else if let Some(font) = &self.selected {
            if self.mode == Mode::Glyphs && width >= 500. {
                tr!("Click a character to copy it.").into()
            } else if width >= 500. {
                format!("{} · {} · {}", font.source.title(), count(font.glyphs as usize, "1 glyph", "{} glyphs"), files::format_size(font.stamp.bytes))
            } else {
                font.source.title().into()
            }
        } else {
            count(self.families.len(), "1 family", "{} families")
        };
        if !busy && self.skipped > 0 {
            status.push_str(" · ");
            status.push_str(&tr!("{} skipped", style::thousands(self.skipped)));
        }
        if busy {
            bar = bar.child(turning_of(m::LABEL_ROW));
        }
        bar = bar.child(stretch().child(StringView::new(status).dim(true).cut_words(true)));
        if busy {
            return bar.child(Button::new("Stop").on_click(cx.listener(|v, _, cx| v.stop(cx))));
        }
        let manage = Button::new(self.manage_label())
            .enabled(!self.busy() && self.selected.as_ref().and_then(Change::for_font).is_some())
            .tip("Font Book can remove and restore fonts in its own folders.")
            .on_click(cx.listener(|v, _, cx| {
                v.command("manage", cx);
            }));
        let install = Button::new("Install Font…").enabled(!self.busy()).on_click(cx.listener(|v, _, cx| v.pick(true, cx)));
        if width >= manage.natural_width() + install.natural_width() + 92. {
            bar = bar.child(manage);
        }
        bar.child(install)
    }

    pub(super) fn reveal_character(&mut self, cx: &mut Cx<Self>) {
        let Some(index) = self.reveal.take() else { return };
        let width = f32::from(self.room.width);
        let room = if width >= 602. { width - (width * 0.30).round().clamp(206., 320.) - m::SECTION } else { width };
        let cols = glyph_columns(room - SCROLL_BAR - m::TIGHT);
        let top = m::TIGHT + ((index % preview::PAGE) / cols) as f32 * CELL;
        self.scroll.reveal_in_middle(cx, px(top), px(top + CELL));
    }

    fn glyphs(&self, cx: &Cx<Self>, sheet: &Sheet, room: f32) -> Element {
        let cols = glyph_columns(room);
        let width = ((room - 2. * m::TIGHT) / cols as f32).floor();
        let mut grid = div().flex().flex_col().p(px(m::TIGHT));
        for line in sheet.glyphs.chunks(cols) {
            let mut row = div().flex().h(px(CELL)).flex_shrink_0();
            for (ch, image) in line {
                let ch = *ch;
                let code = format!("U+{:04X}", ch as u32);
                let label = code.clone();
                let marked = self.marked == Some(ch);
                let image = image.clone();
                let key = (ch, image.as_ref().map(|p| p.image.id.0), marked);
                let glyph = control(code.clone(), width, CELL, move |g, bounds, state| {
                    let p = theme::palette();
                    if state.hovered || state.focused || state.pressed || marked {
                        style::selection_wash(g, bounds, &p);
                    }
                    if let Some(pic) = &image {
                        let mid = point(bounds.center().x, bounds.center().y - px(m::LABEL_ROW / 2.));
                        let size = style::snap_centred(g, mid, pic.width, pic.height);
                        let _ = g.paint_image(size, Default::default(), pic.image.clone(), 0, false);
                    }
                    style::label(
                        g,
                        bounds.center().x,
                        bounds.bottom() - px(m::SPACING),
                        style::Align::Center,
                        label.clone(),
                        style::SMALL_SIZE,
                        style::mono_font(FontWeight::NORMAL),
                        style::secondary_on(&p, p.document_background),
                    );
                })
                .look(key)
                .agent_value("Button", code.clone(), ch.to_string())
                .tip(tr!("Copy {}", code))
                .on_click(cx.listener(move |v, _, cx| {
                    clipboard::write(ClipboardItem::new_string(ch.to_string()));
                    v.marked = Some(ch);
                    v.notice = Some(tr!("Copied {}", format!("U+{:04X}", ch as u32)));
                    cx.invalidate();
                }));
                row = row.child(glyph);
            }
            grid = grid.child(row);
        }
        grid
    }
}

const CELL: f32 = 60.;

fn glyph_columns(room: f32) -> usize {
    (((room - 2. * m::TIGHT) / CELL) as usize).max(1)
}

fn specimen(sheet: &Arc<Sheet>, room: f32) -> Element {
    let width = (room - 2. * m::WINDOW_INSET).max(1.);
    let mut column = div().w_full().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING));
    for (index, line) in sheet.lines.iter().enumerate() {
        let mut positions = Vec::with_capacity(line.items.len());
        let (mut above, mut below) = (line.size * 0.93, line.size * 0.31);
        for item in &line.items {
            if let Some(pic) = &item.image {
                above = above.max(pic.top + item.dy);
                below = below.max(pic.height - pic.top - item.dy);
            }
        }
        let pitch = (above + below).ceil();
        let mut x = 0.;
        let mut y = above;
        for (i, item) in line.items.iter().enumerate() {
            if item.space && x > 0. {
                let word_width = line.items[i + 1..].iter().take_while(|g| !g.space).map(|g| g.advance).sum::<f32>();
                if x + item.advance + word_width > width {
                    x = 0.;
                    y += pitch;
                    continue;
                }
            }
            if x > 0. && x + item.advance > width {
                x = 0.;
                y += pitch;
            }
            if let Some(pic) = &item.image {
                positions.push((i, x + item.dx + pic.left, y - item.dy - pic.top));
            }
            x += item.advance;
        }
        let sheet = sheet.clone();
        let height = (y + below).ceil();
        let art = canvas(move |g, b| {
            let line = &sheet.lines[index];
            for &(i, left, top) in &positions {
                let Some(pic) = &line.items[i].image else { continue };
                let center = point(b.left() + px(left + pic.width / 2.), b.top() + px(top + pic.height / 2.));
                let dest = style::snap_centred(g, center, pic.width, pic.height);
                if dest.intersects(&g.visible_bounds()) {
                    let _ = g.paint_image(dest, Default::default(), pic.image.clone(), 0, false);
                }
            }
            agent::record(g, agent::Node { role: "Image", name: Some(format!("{} pt", line.size).into()), value: Some(line.text.clone().into()), bounds: b, enabled: true, ..Default::default() });
        })
        .w_full()
        .h(px(height))
        .flex_shrink_0();
        column = column.child(art);
    }
    column
}

fn information(sheet: &Sheet, room: f32) -> Element {
    let font = &sheet.data.font;
    let p = theme::palette();
    let mut rows = vec![
        ("Source", font.source.title().to_owned()),
        ("Location", style::one_line(&font.path.to_string_lossy()).into_owned()),
        ("File size", files::format_size(font.stamp.bytes)),
        ("Face in collection", tr!("{} of {}", font.index + 1, font.faces)),
        ("Glyphs", style::thousands(font.glyphs as usize)),
        ("Characters", style::thousands(sheet.data.chars.len())),
        ("Character width", words::tr(if font.mono { "Fixed width" } else { "Proportional" }).into()),
    ];
    rows.extend_from_slice(&sheet.data.details);
    let mut column = div().flex().flex_col().w_full().p(px(m::WINDOW_INSET)).gap(px(m::STACK));
    let label_width = rows.iter().map(|(label, _)| f32::from(style::text_width(words::tr(label), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)))).fold(0., f32::max).ceil();
    for (label, value) in rows {
        let key = StringView::new(label).line(style::line_row(style::PLAIN_SIZE)).color(style::secondary_on(&p, p.document_background));
        let text = StringView::new(value).color(style::c(p.document_text)).wrap(true);
        if room < 330. {
            column = column.child(div().flex().flex_col().gap(px(m::TIGHT)).child(key).child(text));
        } else {
            column = column.child(div().flex().gap(px(m::SPACING)).child(div().w(px(label_width)).flex_shrink_0().child(key)).child(stretch().child(text)));
        }
    }
    column
}
