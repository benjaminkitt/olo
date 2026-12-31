use std::{collections::HashMap, sync::Arc};

use olo_kit::{
    Bounds, ClipboardItem, Cx, Element, FontWeight, InteractiveElement as _, ParentElement as _, Pixels, ScrollHandle, SharedString, Styled as _, View, agent, canvas, clipboard, div, files,
    metrics as m, point, px, style, theme, tr,
    widgets::{ArrowButton, Button, Column, ColumnListView, EmptyState, MenuField, SCROLL_BAR, ScrollView, StringView, TextControl, control, list_height, turning_of},
    words,
};

use super::{Event, Message, Mode, Sheet, Workspace, library, preview, samples, studio};

const FAMILY_ROW: f32 = m::TOOLBAR_HEIGHT;

pub(super) fn row() -> Element {
    div().flex().items_center().gap(px(m::TIGHT)).h(px(m::CONTROL_HEIGHT)).flex_shrink_0().min_w_0()
}

pub(super) fn stretch() -> Element {
    div().flex_1().min_w_0().min_h_0()
}

fn count(n: usize, one: &'static str, many: &'static str) -> String {
    if n == 1 { words::tr(one).to_owned() } else { words::fill(words::tr(many), &[&style::thousands(n)]) }
}

impl Workspace {
    pub(super) fn scope(&self, cx: &Cx<Self>, width: f32, single: bool) -> Element {
        let menu = MenuField::new("font-filter", library::FILTERS.iter().copied().map(Into::into).collect(), self.filter).name("Collection").on_change(cx.listener(|v, &index, cx| {
            v.filter = index;
            v.wanted = None;
            v.filter(cx);
        }));
        if single {
            let back = ArrowButton::on("Show Preview").on_click(cx.listener(|v, _, cx| {
                v.studio.pane.show_rest();
                cx.invalidate();
            }));
            row().child(menu).child(back)
        } else {
            let families = count(self.families.len(), "1 family", "{} families");
            let room = width - menu.natural_width() - m::TIGHT;
            let label =
                if f32::from(style::text_width(families.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() <= room { families } else { style::thousands(self.families.len()) };
            row().child(menu).child(stretch().child(StringView::new(label).right(true).dim(true).cut(true)))
        }
    }

    pub(super) fn family_list(&self, cx: &Cx<Self>, width: f32, show_samples: bool) -> Element {
        let styles = Column::new("Styles", 54.).right().no_sort().fits_title();
        let columns = vec![Column::new("Family", width - styles.width - SCROLL_BAR - m::TIGHT).no_sort(), styles];
        let empty = if self.scanning.is_some() || self.filtering.is_some() {
            "Finding fonts…"
        } else if self.filter == 4 {
            "No removed fonts"
        } else {
            "No matching fonts"
        };
        let me = cx.messenger();
        let scale = cx.scale_factor();
        let list = ColumnListView::new(cx, "font-book-families", &self.list, columns, self.families.len(), move |v, cell, g| {
            let Some(family) = v.families.get(cell.row) else { return };
            if cell.column == 0 {
                let palette = theme::palette();
                let font = &family.styles[0];
                let ink = if cell.selected { palette.list_selected_item_text } else { palette.list_item_text };
                let key = samples::Key::new(font, g.scale_factor(), ink);
                let slot = if show_samples { 42. } else { m::CELL_INSET };
                let art = show_samples.then(|| v.samples.get(&key)).flatten();
                if let Some(art) = art {
                    let pic = &art.mark;
                    let mid = point(cell.bounds.left() + px(slot / 2.), cell.bounds.center().y);
                    let dest = style::snap_centred(g, mid, pic.width, pic.height);
                    let _ = g.paint_image(dest, Default::default(), pic.image.clone(), 0, false);
                } else if show_samples && v.samples.need(key, font) {
                    me.send(Message(Event::NeedSamples));
                }
                let mut left = cell.bounds.left() + px(slot);
                if v.groups.favorites.contains(&family.name) {
                    style::label(g, left, cell.bounds.center().y, style::Align::Left, "★", style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), cell.text_color);
                    left += px(m::LABEL_ROW);
                }
                let space = cell.bounds.right() - left - px(m::CELL_INSET);
                if let Some(name) = art.and_then(|p| p.name.as_ref()).filter(|p| px(p.width) <= space) {
                    let mid = point(left + px(name.width / 2.), cell.bounds.center().y);
                    let dest = style::snap_centred(g, mid, name.width, name.height);
                    let _ = g.paint_image(dest, Default::default(), name.image.clone(), 0, false);
                } else {
                    // Keep names readable where the face lacks Latin letters or a name needs ellipsis.
                    style::label_fit(g, left, cell.bounds.center().y, style::Align::Left, family.name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), cell.text_color, space);
                }
                cell.say(family.name.clone());
            } else {
                cell.text(g, style::thousands(family.styles.len()));
            }
        })
        .empty_text(empty)
        .row_height(FAMILY_ROW)
        .type_select(|v, row| v.families[row].name.clone().into())
        .row_key(move |v, row| {
            let f = &v.families[row];
            let palette = theme::palette();
            let ids = show_samples.then(|| [palette.list_selected_item_text, palette.list_item_text].map(|ink| v.samples.get(&samples::Key::new(&f.styles[0], scale, ink)).map(|p| p.mark.image.id.0)));
            style::key((&f.styles[0].key, f.styles.len(), show_samples, ids, v.groups.favorites.contains(&f.name), scale.to_bits()))
        })
        .on_context(cx.listener(|v, &(_, at), cx| {
            v.show_family(cx);
            let choose = cx.listener(|v, command: &str, cx| {
                v.command(command, cx);
            });
            let _ = olo_kit::menu::context_menu(cx, v.font_menu(), at, choose);
        }))
        .on_select(cx.listener(|v, _, cx| v.show_family(cx)))
        .on_open(cx.listener(|v, _, cx| {
            v.studio.pane.show_rest();
            cx.invalidate();
        }))
        .on_click(cx.listener(|v, _, cx| {
            if v.studio.pane.alone() {
                v.studio.pane.show_rest();
                cx.invalidate();
            }
        }));
        stretch().child(list).on_bounds_changed(cx.listener(|v, bounds: &Bounds<Pixels>, cx| {
            v.reveal_family(cx, f32::from(bounds.size.height) - list_height(0, FAMILY_ROW, true));
        }))
    }

    // Start on a whole row when the list first opens or changes height.
    // Centering by pixels can leave part of a name under the header.
    pub(super) fn reveal_family(&self, cx: &mut Cx<Self>, height: f32) {
        let Some(row) = self.list.selected_row() else { return };
        let visible = (height / FAMILY_ROW).floor().max(1.) as usize;
        let last_start = self.families.len().saturating_sub((height / FAMILY_ROW).ceil() as usize);
        let first = row.saturating_sub(visible / 2).min(last_start).max((row + 1).saturating_sub(visible));
        self.list.scroll().set_offset_once_laid_out(cx, point(px(0.), px(-(first as f32) * FAMILY_ROW)));
    }

    fn number_width(&self) -> f32 {
        let mut number_width = 2. * m::CONTROL_HEIGHT + 3. * m::TIGHT;
        if self.mode == Mode::Glyphs {
            number_width = Button::new("Find").min_width(number_width).natural_width();
        }
        number_width
    }

    fn glyph_counter(&self) -> (usize, f32) {
        let pages = self.sheet.as_ref().map_or(0, |sheet| sheet.data.chars.len().div_ceil(preview::PAGE));
        let width = style::text_width(format!("{pages} / {pages}"), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
        (pages, (f32::from(width) / 2.).ceil() * 2.)
    }

    pub(super) fn face_picker(&self, cx: &Cx<Self>, width: f32, single: bool) -> Option<Element> {
        let font = self.selected.as_ref()?;
        let number_width = self.number_width();
        let mut head = row();
        let mut space = width;
        if single {
            // Match the family name with the text in the glyph search below.
            let mut show = Button::new("Fonts").min_width(0.);
            if self.mode == Mode::Glyphs && self.has_part("GlyphSearch") && width >= 280. {
                let (_, counter) = self.glyph_counter();
                let inset = 2. * m::CONTROL_HEIGHT + 3. * m::TIGHT + counter;
                if (show.natural_width() - inset).abs() <= m::SPACING {
                    show = show.min_width(inset);
                }
            }
            let show = show.on_click(cx.listener(|v, _, cx| {
                v.show_panel(0, cx);
                v.list.focus(cx);
                cx.invalidate();
            }));
            space -= show.natural_width() + m::TIGHT;
            head = head.child(show);
        }
        let heading = if single { style::PLAIN_SIZE } else { style::LEAD_SIZE };
        head = head.child(stretch().child(StringView::new(font.family.clone()).bold(true).size(heading).beside(style::PLAIN_SIZE).cut(true)));
        let mut trailing = 0.;
        let weights = if font.weights.len() > 1 {
            let mut weights = font.weights.clone();
            if !weights.contains(&self.studio.draft.weight) && font.supports_weight(self.studio.draft.weight) {
                weights.push(self.studio.draft.weight);
                weights.sort_unstable();
            }
            let choices = weights.iter().map(|n| n.to_string().into()).collect();
            let selected = weights.iter().position(|&w| w == self.studio.draft.weight).unwrap_or_default();
            let mut menu = MenuField::new("font-weight", choices, selected).name("Font weight").on_change(cx.listener(move |v, &i: &usize, cx| {
                if let Some(&w) = weights.get(i) {
                    v.studio.edit("Change Weight", None, |d| d.weight = w);
                    cx.invalidate();
                }
            }));
            let extra = (number_width - menu.natural_width()).max(0.);
            if space >= 500. {
                menu = menu.label("Weight:");
            }
            let field_width = menu.natural_width() + extra;
            trailing = field_width + m::TIGHT;
            space -= trailing;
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
            let mut width = menu.natural_width().max(92.).min((space * 0.52).max(72.));
            if self.studio.preset.is_some() && self.has_part("FontProofActions") {
                let actions = Button::new("Cancel").min_width(0.).natural_width() + m::TIGHT + Button::new("Use Sample").min_width(0.).natural_width();
                // Align the two rows of controls when both groups fit comfortably.
                let aligned = actions - trailing;
                if aligned >= 72. && aligned <= space - 3. * m::CONTROL_HEIGHT && (aligned - width).abs() <= m::SPACING {
                    width = aligned;
                }
            }
            head = head.child(menu.width(width));
        }
        if let Some(weights) = weights {
            head = head.child(weights);
        }
        Some(head)
    }

    pub(super) fn proof_actions(&self, cx: &Cx<Self>) -> Option<Element> {
        let (sample, _) = self.studio.preset?;
        let accept = Button::new("Use Sample")
            .min_width(0.)
            .enabled(self.rendering.is_none() && self.sheet.is_some() && self.preview_error.is_none())
            .on_click(cx.listener(|v, _, cx| v.finish_preset(true, cx)));
        let cancel = Button::new("Cancel").min_width(0.).on_click(cx.listener(|v, _, cx| v.finish_preset(false, cx)));
        Some(row().child(stretch().child(StringView::new(sample.title()).bold(true).cut(true))).child(cancel).child(accept))
    }

    pub(super) fn specimen_size(&self, cx: &Cx<Self>) -> Element {
        let number_width = self.number_width();
        let index = preview::SIZES.iter().position(|n| *n == self.studio.draft.size_for(self.mode)).unwrap_or_default();
        let options = preview::SIZES.iter().map(|n| tr!("{} pt", n).into()).collect();
        let sizes = MenuField::new("font-size", options, index).name("Size").on_change(cx.listener(|v, &index: &usize, cx| {
            if let Some(&size) = preview::SIZES.get(index) {
                v.studio.edit("Change Size", None, |d| d.set_size(v.mode, size));
                cx.invalidate();
            }
        }));
        let width = sizes.natural_width().max(number_width);
        row().child(sizes.width(width))
    }

    pub(super) fn specimen_role(&self, cx: &Cx<Self>) -> Element {
        let role = self.studio.draft.role;
        let roles = if self.mode == Mode::Pair { &studio::ROLES[..2] } else { &studio::ROLES[..] };
        let choose = MenuField::new("sample-role", roles.iter().copied().map(Into::into).collect(), role.min(roles.len() - 1)).name("Specimen text").on_change(cx.listener(|v, &i, cx| {
            v.studio.draft.role = i;
            v.sync_sample(cx);
        }));
        row().child(choose)
    }

    pub(super) fn glyph_search(&self, cx: &Cx<Self>, width: f32) -> Element {
        let number_width = self.number_width();
        let (pages, page_width) = self.glyph_counter();
        let prev = ArrowButton::back("Previous Page").enabled(self.page > 0).on_click(cx.listener(|v, _, cx| v.change_page(v.page.saturating_sub(1), cx)));
        let next = ArrowButton::on("Next Page").enabled(self.page + 1 < pages).on_click(cx.listener(|v, _, cx| v.change_page(v.page + 1, cx)));
        let mut bar = row().child(prev);
        if width >= 280. {
            let current = format!("{} / {}", (self.page + 1).min(pages), pages);
            bar = bar.child(div().w(px(page_width)).flex_shrink_0().child(StringView::new(current).centred(true).cut(true).dim(true)));
        }
        bar.child(next).child(stretch().child(TextControl::new(cx, &self.jump))).child(Button::new("Find").min_width(number_width).on_click(cx.listener(|v, _, cx| v.find_character(cx))))
    }

    pub(super) fn file_name(&self) -> Option<Element> {
        let font = self.selected.as_ref()?;
        Some(row().child(stretch().child(StringView::new(files::display_basename(font.path.file_name().unwrap_or_default())).name(true).dim(true).cut(true))))
    }

    pub(super) fn proof_surface(&self, cx: &Cx<Self>, width: f32, single: bool, columns: usize) -> Element {
        if self.selected.is_none() {
            if self.scanning.is_some() || self.filtering.is_some() || self.inspecting.is_some() {
                return stretch()
                    .child(div().size_full().flex().flex_col().justify_center().items_center().gap(px(m::SPACING)).child(turning_of(m::LABEL_ROW)).child(StringView::new("Finding fonts…").dim(true)));
            }
            let available = !self.families.is_empty();
            let removed = self.filter == 4;
            let title = if available {
                "Select a family."
            } else if removed {
                "No removed fonts"
            } else {
                "No matching fonts"
            };
            let height = f32::from(self.room.height);
            let mut empty = EmptyState::new(title).icon("font").compact(height < 240.);
            if !available && height >= 120. {
                empty = empty.detail(if removed { "Removed fonts appear here." } else { "Try another name or collection." });
            }
            if !available && (self.filter != 0 || self.query != Default::default() || !self.search.read(cx).text(cx).is_empty()) {
                empty = empty.action(
                    "All Fonts",
                    cx.listener(|v, _, cx| {
                        v.clear_filters(cx);
                        v.show_panel(0, cx);
                    }),
                );
            } else if self.has_panel(0) && (single || self.studio.panel != 0 || !self.studio.pane.showing()) {
                empty = empty.action("Fonts", cx.listener(|v, _, cx| v.show_panel(0, cx)));
            }
            return stretch().overflow_hidden().child(empty);
        };
        // A new scale or theme replaces the bitmaps. Measuring a one-line
        // loading message on the proof's handle would scroll it to the top.
        let handle = if self.sheet.is_some() { self.scroll.clone() } else { ScrollHandle::new() };
        let mut content = ScrollView::new(&handle).background(theme::palette().document_background);
        let room = (width - SCROLL_BAR - m::TIGHT).max(1.);
        let changed = self.outdated_preview();
        if let Some(issue) = &self.preview_error {
            if changed {
                return stretch().child(changed_file(cx, self.busy()));
            }
            content = content.child(div().p(px(m::SPACING)).child(StringView::new(issue.clone()).color(style::c(theme::palette().failure)).wrap(true)));
        } else if let Some(sheet) = &self.sheet {
            content = content.child(match self.mode {
                Mode::Specimen | Mode::Compare | Mode::Pair | Mode::Interface => specimen(sheet, room, self.mode, columns),
                Mode::Glyphs => self.glyphs(cx, sheet, room),
                Mode::Info => information(sheet, room, changed),
            });
        } else {
            content = content.child(div().p(px(m::SPACING)).child(StringView::new("Loading font…").dim(true)));
        }
        let mut view = stretch().child(content);
        if self.mode == Mode::Glyphs
            && let Some(marked) = self.marked
            && let Some(index) = self.sheet.as_ref().and_then(|sheet| sheet.glyphs.iter().position(|(ch, _)| *ch == marked))
        {
            let top = glyph_top(index, room);
            view = view.on_bounds_changed(move |_, cx| handle.reveal_in_middle(cx, px(top), px(top + CELL)));
        }
        if changed { stretch().flex().flex_col().gap(px(m::SPACING)).child(changed_file(cx, self.busy())).child(view) } else { view }
    }

    fn change_page(&mut self, page: usize, cx: &mut Cx<Self>) {
        self.page = page;
        self.notice = None;
        self.scroll = ScrollHandle::new();
        cx.invalidate();
    }

    pub(super) fn font_status(&self, cx: &Cx<Self>, width: f32) -> Element {
        let mut bar = row().flex_1().max_h(px(m::CONTROL_HEIGHT));
        let busy = self.can_stop();
        let mut status = if self.proofing.is_some() {
            tr!("Preparing specimen…").into()
        } else if self.changing.is_some() {
            tr!("Updating fonts…").into()
        } else if self.inspecting.is_some() {
            tr!("Checking font…").into()
        } else if self.scanning.is_some() {
            count(self.incoming.len(), "1 face found", "{} faces found")
        } else if let Some(note) = &self.notice {
            note.clone()
        } else if let Some(font) = &self.selected {
            if self.finding.is_some() {
                tr!("Finding character…").into()
            } else if self.mode == Mode::Glyphs && width >= 500. {
                tr!("Click a character to copy it.").into()
            } else if width >= 500. {
                format!("{} · {} · {}", font.source.title(), count(font.glyphs as usize, "1 glyph", "{} glyphs"), files::format_size(font.stamp.bytes))
            } else {
                font.source.title().into()
            }
        } else {
            count(self.families.len(), "1 family", "{} families")
        };
        if let Some((n, total)) = self.progress
            && total > 1
        {
            status.push_str(&format!("  {n} / {total}"));
        }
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
        bar
    }

    pub(super) fn management(&self, cx: &Cx<Self>, width: f32) -> Element {
        let mut bar = row();
        let temporary = self.selected.as_ref().filter(|_| self.list.state().selected.len() <= 1).and_then(|font| match font.source {
            library::Source::Opened => Some("Activate for This Session…"),
            library::Source::Session => Some("Deactivate Font…"),
            _ => None,
        });
        let manage = if let Some(label) = temporary {
            Button::new(label).enabled(!self.busy() && !self.outdated_preview()).on_click(cx.listener(|v, _, cx| {
                v.command("font-activate", cx);
            }))
        } else {
            Button::new(self.manage_label()).enabled(!self.busy() && self.can_manage()).tip("Font Book can remove and restore fonts in its own folders.").on_click(cx.listener(|v, _, cx| {
                v.command("manage", cx);
            }))
        };
        let install = Button::new("Install Font…").enabled(!self.busy()).on_click(cx.listener(|v, _, cx| v.pick(true, cx)));
        if width >= manage.natural_width() + install.natural_width() + 92. {
            bar = bar.child(manage);
        }
        bar.child(install)
    }

    pub(super) fn reveal_character(&mut self, cx: &mut Cx<Self>) {
        let Some(index) = self.reveal.take() else { return };
        let width = f32::from(self.room.width);
        let bar = self.studio.pane.shown(width, 350. + m::SECTION);
        let room = if bar > 0. && !self.studio.clean_view && self.has_part("FontSplit") { width - bar - m::SECTION } else { width };
        let top = glyph_top(index % preview::PAGE, room - SCROLL_BAR - m::TIGHT);
        self.scroll.reveal_in_middle(cx, px(top), px(top + CELL));
    }

    fn glyphs(&self, cx: &Cx<Self>, sheet: &Sheet, room: f32) -> Element {
        let cols = glyph_columns(room);
        let width = ((room - 2. * m::TIGHT) / cols as f32).floor();
        // Each code point is centered in its cell independently of the status row.
        let cells = canvas(|g, b| olo_kit::review::own_grid(g, b)).paint_key(0).absolute().inset_0();
        let mut grid = div().relative().flex().flex_col().p(px(m::TIGHT)).child(cells);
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
                    if marked || state.pressed {
                        style::selection_wash(g, bounds, &p);
                    } else if state.hovered {
                        style::fill_rect(g, bounds, style::c(style::hovered_ground(&p, p.document_background)));
                    }
                    if state.focused {
                        style::frame_rect(g, bounds, style::c(p.selection_edge()));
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
                .agent_checked(marked)
                .tip(tr!("Copy {}", preview::unicode(ch)))
                .on_click(cx.listener(move |v, _, cx| {
                    clipboard::write(ClipboardItem::new_string(ch.to_string()));
                    v.marked = Some(ch);
                    v.notice = Some(words::fill(words::tr_keyed("Copied {} in Font Book", "Copied {}"), &[&preview::unicode(ch)]));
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

fn glyph_top(index: usize, room: f32) -> f32 {
    m::TIGHT + (index / glyph_columns(room)) as f32 * CELL
}

fn glyph_columns(room: f32) -> usize {
    (((room - 2. * m::TIGHT) / CELL) as usize).max(1)
}

fn paint_line(g: &mut olo_kit::Painter, b: Bounds<Pixels>, line: &preview::Line, layout: &crate::text::Layout, x: f32, y: f32) {
    for &(i, left, top) in &layout.positions {
        let Some(pic) = &line.items[i].image else { continue };
        let center = point(b.left() + px(x + left + pic.width / 2.), b.top() + px(y + top + pic.height / 2.));
        let dest = style::snap_centred(g, center, pic.width, pic.height);
        if dest.intersects(&g.visible_bounds()) {
            let _ = g.paint_image(dest, Default::default(), pic.image.clone(), 0, false);
        }
    }
    agent::record(g, agent::Node { role: "Image", name: Some(format!("{} pt", line.size).into()), value: Some(line.text.clone().into()), bounds: b, enabled: true, ..Default::default() });
}

fn proof_line(sheet: &Arc<Sheet>, index: usize, width: f32) -> Element {
    let sheet = sheet.clone();
    let layout = sheet.lines[index].layout(width.max(1.));
    let height = layout.height;
    canvas(move |g, b| paint_line(g, b, &sheet.lines[index], &layout, 0., 0.)).w_full().h(px(height)).flex_shrink_0()
}

#[derive(Clone, Copy)]
enum Surface {
    Tab,
    Menu,
    Check,
    Button,
    Terminal,
}

fn sample_control(sheet: &Arc<Sheet>, surface: Surface, available: f32) -> Element {
    use olo_kit::{
        fill,
        widgets::{ControlState, button_face, check_box_look},
    };
    let (line, margin, min_height) = match surface {
        Surface::Tab => (0, m::CONTROL_HEIGHT, m::SMALL_BUTTON_HEIGHT),
        Surface::Menu => (1, m::CONTROL_PAD, m::MENU_BAR_HEIGHT),
        Surface::Check => (5, m::MARK_SIZE + m::MARK_GAP, m::CONTROL_HEIGHT),
        Surface::Button => (2, m::CONTROL_PAD, m::CONTROL_HEIGHT),
        Surface::Terminal => (3, m::WINDOW_INSET, 3. * m::LABEL_ROW + 2. * m::SPACING),
    };
    let sheet = sheet.clone();
    let layout = sheet.lines[line].layout((available - 2. * margin).max(1.));
    let height = match surface {
        Surface::Terminal => (layout.height + 2. * m::SPACING).max(min_height),
        Surface::Tab => (layout.height + 2.).max(min_height),
        _ => (layout.height + m::TIGHT).max(min_height),
    };
    let width = match surface {
        Surface::Tab | Surface::Button => (layout.width + 2. * margin).ceil().max(m::BUTTON_MIN_WIDTH).min(available),
        Surface::Check => (layout.width + margin).ceil().min(available),
        _ => available,
    }
    .max(1.);
    canvas(move |g, b| {
        let p = theme::palette();
        let y = (height - layout.height) / 2.;
        let (x, y) = match surface {
            Surface::Tab => {
                // As in app_server, the open tab shares its bottom edge
                // with the window frame.
                style::fill_rect(g, b, style::c(p.tab_focused));
                let edge = style::c(p.frame_focused[0]);
                style::hline(g, b.left(), b.right(), b.top(), edge);
                style::vline(g, b.left(), b.top(), b.bottom(), edge);
                style::vline_left_of(g, b.right(), b.top(), b.bottom(), edge);
                let inner = style::inset(g, b, 1.);
                let light = style::c(p.tab_focused_light);
                style::hline(g, inner.left(), inner.right(), inner.top(), light);
                style::vline(g, inner.left(), inner.top(), b.bottom(), light);
                style::vline_left_of(g, inner.right(), inner.top(), b.bottom(), style::c(p.tab_focused_shadow));
                let mark = m::MARK_SIZE;
                for x in [b.left() + px(margin / 2.), b.right() - px(margin / 2.)] {
                    let box_at = style::snap_centred(g, point(x, b.center().y), mark, mark);
                    style::frame_rect(g, box_at, style::c(p.tab_focused_shadow));
                    let inset = style::inset(g, box_at, 1.);
                    style::bevel(g, inset, style::c(p.tab_focused_light), style::c(p.tab_focused_shadow));
                    if x > b.center().x {
                        let zoom = Bounds::from_corners(box_at.origin, box_at.center());
                        style::frame_rect(g, zoom, style::c(p.tab_focused_shadow));
                    }
                }
                ((width - layout.width) / 2., y)
            }
            Surface::Menu => {
                style::fill_rect(g, b, style::c(p.menu_background));
                style::hline(g, b.left(), b.right(), b.top(), style::c(p.shine));
                style::vline(g, b.left(), b.top(), b.bottom(), style::c(p.shine));
                style::hline_above(g, b.left(), b.right(), b.bottom(), style::tint(p.menu_background, 1.4));
                (margin, y)
            }
            Surface::Check => {
                let well = style::snap_centred(g, point(b.left() + px(m::MARK_SIZE / 2.), b.center().y), m::MARK_SIZE, m::MARK_SIZE);
                check_box_look(g, well, &p, true);
                (margin, y)
            }
            Surface::Button => {
                button_face(g, b, ControlState { enabled: true, ..Default::default() });
                ((width - layout.width) / 2., y)
            }
            Surface::Terminal => {
                g.paint_quad(fill(b, style::c(p.terminal.background)));
                style::sunken(g, b, &p, false);
                if layout.height <= layout.pitch && layout.width + m::TIGHT + margin < width {
                    let cursor = Bounds::from_corners(
                        point(b.left() + px(margin + layout.width + 2.), b.top() + px(m::SPACING + 1.)),
                        point(b.left() + px(margin + layout.width + 4.), b.top() + px(m::SPACING + layout.pitch - 1.)),
                    );
                    g.paint_quad(fill(cursor, style::c(p.terminal.cursor)));
                }
                (margin, m::SPACING)
            }
        };
        paint_line(g, b, &sheet.lines[line], &layout, x, y);
    })
    .w(px(width))
    .h(px(height))
    .flex_shrink_0()
}

fn interface(sheet: &Arc<Sheet>, width: f32) -> Element {
    let p = theme::palette();
    let frame = width - 2.;
    let inside = frame - 2. * m::SPACING;
    let room = (frame - 2. * m::WINDOW_INSET).max(1.);
    let check = sheet.lines[5].layout(inside).width + m::MARK_SIZE + m::MARK_GAP;
    let button = (sheet.lines[2].layout(inside).width + 2. * m::CONTROL_PAD).max(m::BUTTON_MIN_WIDTH);
    let mut controls = div().flex().items_center().p(px(m::SPACING)).gap(px(m::SPACING));
    if check + button + m::SPACING + 2. <= inside {
        controls = controls.child(sample_control(sheet, Surface::Check, inside));
    }
    controls = controls.child(div().flex_1()).child(sample_control(sheet, Surface::Button, inside));
    let body = div()
        .flex()
        .flex_col()
        .w(px(width))
        .bg(style::c(p.panel_background))
        .border_1()
        .border_color(style::c(p.frame_focused[0]))
        .child(sample_control(sheet, Surface::Menu, frame))
        .child(div().p(px(m::WINDOW_INSET)).bg(style::c(p.document_background)).child(proof_line(sheet, 4, room)))
        .child(controls);
    div()
        .flex()
        .flex_col()
        .gap(px(m::SECTION))
        .child(div().flex().flex_col().child(sample_control(sheet, Surface::Tab, width)).child(body))
        .child(div().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new("Terminal").bold(true)).child(sample_control(sheet, Surface::Terminal, width)))
}

fn specimen(sheet: &Arc<Sheet>, room: f32, mode: Mode, columns: usize) -> Element {
    let width = (room - 2. * m::WINDOW_INSET).max(1.);
    let mut column = div().w_full().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING));
    if mode == Mode::Interface {
        column = column.child(interface(sheet, width));
    } else {
        let compare = mode == Mode::Compare;
        let n = if compare { sheet.labels.len().max(1) } else { 1 };
        let cols = ((width / 172.).floor().max(1.) as usize).min(n).min(columns);
        let cell = ((width - (cols - 1) as f32 * m::SECTION) / cols as f32).floor().max(1.);
        for start in (0..n).step_by(cols) {
            for band in (0..sheet.lines.len()).step_by(n) {
                // A long face name or missing-character list can wrap.
                // Keep the first line of every sample on the same row.
                let across = || div().flex().gap(px(m::SECTION)).flex_shrink_0();
                let block = || div().w(px(cell)).min_w_0().overflow_hidden();
                let mut captions = across();
                let mut samples = across();
                for i in start..(start + cols).min(n) {
                    let index = band + i;
                    if let Some(label) = sheet.labels.get(index) {
                        let mut caption = block().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new(label.clone()).bold(true).wrap(true));
                        if let Some(missing) = sheet.unsupported.get(index).filter(|s| !s.is_empty()) {
                            let text = format!("{} · {missing}", words::tr("Missing characters"));
                            caption = caption.child(StringView::new(text).dim(true).wrap(true));
                        }
                        captions = captions.child(caption);
                    }
                    samples = samples.child(block().child(proof_line(sheet, index, cell)));
                }
                column = if band + start < sheet.labels.len() { column.child(div().flex().flex_col().flex_shrink_0().gap(px(m::TIGHT)).child(captions).child(samples)) } else { column.child(samples) };
            }
        }
    }
    if !sheet.missing.is_empty() {
        column = column.child(missing_characters(sheet));
    }
    column
}

fn missing_characters(sheet: &Sheet) -> Element {
    let mut section = div().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new("Missing characters").bold(true));
    for (ch, fallback) in &sheet.missing {
        let label = fallback.as_deref().unwrap_or_else(|| words::tr("No matching font"));
        section = section.child(StringView::new(format!("{}   {}   ·   {label}", ch, preview::unicode(*ch))).wrap(true));
    }
    section
}

fn changed_file(cx: &Cx<Workspace>, busy: bool) -> Element {
    div()
        .flex()
        .items_center()
        .gap(px(m::SPACING))
        .flex_shrink_0()
        .child(stretch().child(StringView::new("The font file changed. Reopen it to update this preview.").wrap(true)))
        .child(Button::new("Open…").enabled(!busy).on_click(cx.listener(|v: &mut Workspace, _, cx| v.pick(false, cx))))
}

fn information(sheet: &Sheet, room: f32, changed: bool) -> Element {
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
    if !changed {
        let valid = if font.issues.is_empty() { tr!("Table checksums match").to_string() } else { tr!("Check these tables: {}", font.issues.join(", ")) };
        rows.insert(0, ("Validation", valid));
    }
    rows.push(("Class", words::tr(font.class).into()));
    for path in &sheet.copies {
        rows.push(("Duplicate", path.clone()));
    }
    if !font.features.is_empty() {
        rows.push(("OpenType", font.features.join(", ")));
    }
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
    if !sheet.missing.is_empty() {
        column = column.child(missing_characters(sheet));
    }
    column
}
