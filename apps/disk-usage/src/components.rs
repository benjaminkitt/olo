//! The volume picker and the scan share one UsagePane. The app can
//! rearrange its views without receiving the selected path, the contents
//! of the folder or a capability to remove anything.

use super::*;
use olo_kit::parts::Part;
use std::sync::OnceLock;

fn usual_parts() -> Arc<Part> {
    static DEFAULT: OnceLock<Arc<Part>> = OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            fn leaf(name: &str) -> Part {
                Part { kind: name.to_owned(), ..Part::default() }
            }
            let mut pair = leaf("UsageSplit");
            pair.children = vec![leaf("UsageRings"), leaf("UsageList")];
            let mut scan = leaf("UsageModel");
            scan.children = vec![leaf("UsagePath"), pair, leaf("UsageStatus"), leaf("UsageDetails"), leaf("UsageGuide"), leaf("UsageCollector")];
            Arc::new(scan)
        })
        .clone()
}

impl UsagePane {
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        let Some(host) = self.host.as_mut() else { return };
        let rebinding = host.composition.as_ref().map(|p| &p.key) != tree.as_ref().map(|p| &p.key);
        if !rebinding && host.composition.as_ref().map(|p| &p.children) == tree.as_ref().map(|p| &p.children) {
            return;
        }
        host.composition = tree;
        if rebinding {
            // A small scan can finish before the picker hands the view
            // to UsageModel. Its last update then belongs to the old key.
            // Tell the new control which toolbar to show, once.
            host.last = "";
            self.tell_host(cx);
        }
        // A pointer down belongs to the old arrangement. A later release
        // must not target a new row or a different part of the chart.
        self.pointer = Pointer::default();
        self.geometry.set(None);
        self.drag = None;
        self.list.cancel_row_press();
        if !self.target_visible() {
            self.collector = None;
            self.well_at = None;
        }
        if !self.has_component("UsageList") {
            if !self.has_component("UsageRings") {
                self.select_item(None);
                self.clear_row();
            }
            self.rows = (ROOT, u64::MAX, None, Vec::new());
            self.shown.clear();
            self.shown_for = Default::default();
        }
        cx.invalidate();
    }

    pub(super) fn has_component(&self, kind: &str) -> bool {
        self.host.as_ref().and_then(|h| h.composition.as_ref()).is_none_or(|tree| tree.find(kind).is_some())
    }

    pub(super) fn target_visible(&self) -> bool {
        self.host.as_ref().is_none_or(|host| host.collector) && self.has_component("UsageCollector")
    }

    fn path_part(&self, width: f32, short: bool, cx: &Cx<Self>) -> Element {
        let Some(scan) = self.scan.as_ref() else { return div() };
        let running = scan.running();
        let tree = &scan.tree;
        let folder_path = tree.read().unwrap().path(self.folder);
        let where_text = display_path(&folder_path);
        let inset = if self.host.is_some() { 0. } else { 4. };
        let path_height = if self.host.is_some() && short { m::LIST_ROW } else { m::CONTROL_HEIGHT };
        let look = style::key((&where_text, self.host.is_some()));
        let path = olo_kit::canvas(move |g, b| {
            let p = theme::palette();
            let (font, room) = (style::ui_font(FontWeight::BOLD), b.size.width - px(inset));
            let shown = path_fit(&where_text, f32::from(room), |t| f32::from(style::text_width(t.to_owned(), style::PLAIN_SIZE, font.clone())));
            // (Its folder's name cut too where even that's too
            // wide; then drawn, and its whole noted once: cut by
            // `label_fit` as well, it was two labels to agents;
            // Neon's review, 2026-11-28.)
            let shown = style::fit(g, shown.into(), style::PLAIN_SIZE, &font, room);
            let at = style::label(g, b.left() + px(inset), b.center().y, style::Align::Left, shown.clone(), style::PLAIN_SIZE, font, style::c(p.panel_text));
            // (Whole in a tip where it's cut, and to agents.)
            if shown.as_ref() != where_text {
                g.note_cut(where_text.clone().into(), at);
            } else {
                g.agent(olo_kit::agent::Node::label(where_text.clone(), at));
            }
        })
        .paint_key(look)
        .flex_1()
        .h_full();
        let top = div().flex().items_center().h(px(path_height)).flex_shrink_0();
        if self.host.is_some() {
            top.child(path)
        } else {
            let mut buttons = [Button::new("Volumes"), Button::new("Up"), Button::new(if running { "Stop" } else { "Rescan" })];
            let button_width = |buttons: &[Button]| buttons.iter().map(Button::natural_width).sum::<f32>();
            let path_room = m::BUTTON_MIN_WIDTH;
            let tight = button_width(&buttons) + path_room + 3. * m::SPACING > width;
            let space = if tight { m::TIGHT } else { m::SPACING };
            if tight {
                buttons = buttons.map(|button| button.min_width(2. * m::CONTROL_HEIGHT));
                if button_width(&buttons) + path_room + 3. * space > width {
                    buttons = buttons.map(|button| button.small().height(m::CONTROL_HEIGHT).beside(style::PLAIN_SIZE));
                }
            }
            let [volumes, up, scan] = buttons;
            top.gap(px(space))
                .child(volumes.enabled(self.busy.is_none()).on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("volumes".into()))))
                .child(up.enabled(self.folder != ROOT).on_click(cx.msg_with(|_: &ClickEvent| Msg::Command("up".into()))))
                .child(path)
                .child(scan.enabled(running || self.busy.is_none()).on_click(cx.msg_with(move |_: &ClickEvent| Msg::Command(if running { "stop" } else { "rescan" }.into()))))
        }
    }

    fn list_part(&mut self, width: f32, files: bool, cx: &Cx<Self>) -> Element {
        let Some(scan) = &self.scan else { return div() };
        let running = scan.running();
        let tree = scan.tree.clone();
        let columns = list_columns(width - 2.0 - SCROLL_BAR, files);
        // Keep the row labels while the pointer moves across a scan.
        // The slice allocation changes on every new folder, generation,
        // depth or palette. The list also changes when its sort changes.
        if !self.shown_for.ptr_eq(&Arc::downgrade(&self.slices)) || self.list.state().sort != self.rows.2 {
            let rows = self.rows();
            let p = theme::palette();
            // Each row's bar in its slice's colour, tying the list to the
            // rings.
            let hues: HashMap<NodeId, Hsla> = self.slices.iter().filter(|s| s.ring == 1).map(|s| (s.node, s.color)).collect();
            let bar_other = style::c(mix(p.document_text, p.document_background, 0.5));
            {
                let t = tree.read().unwrap();
                self.shown = rows
                    .iter()
                    .map(|&r| {
                        let n = &t.nodes[r as usize];
                        Shown { name: n.name.to_string(), size: n.size, dir: n.dir, files: n.files, icon: icon_for(&n.name, n.dir), bar: hues.get(&r).copied().unwrap_or(bar_other) }
                    })
                    .collect();
            }

            self.shown_for = Arc::downgrade(&self.slices);
        }
        self.sync_row(&self.rows.3);
        let list = ColumnListView::new(cx, "disk-usage-list", &self.list, columns, self.shown.len(), |d: &DiskUsage, cell, g| {
            let Some(row) = d.shown.get(cell.row) else { return };
            match cell.column {
                0 => {
                    let icon_r = Bounds { origin: point(cell.bounds.left() + px(m::CELL_INSET), cell.bounds.center().y - px(8.0)), size: size(px(16.0), px(16.0)) };
                    icons::paint(g, style::snap(g, icon_r), row.icon);
                    cell.bounds = Bounds::from_corners(point(icon_r.right() + px(2.0), cell.bounds.top()), cell.bounds.bottom_right());
                    cell.text(g, row.name.clone());
                }
                1 => cell.text(g, format_size(row.size)),
                2 => {
                    // The share of the folder, as a bar.
                    let p = theme::palette();
                    let b = cell.bounds;
                    let r = style::snap(g, Bounds { origin: point(b.left() + px(4.0), b.center().y - px(4.0)), size: size(b.size.width - px(8.0), px(8.0)) });
                    style::fill_rect(g, r, style::c(mix(p.document_background, p.document_text, 0.12)));
                    // Whole device pixels long, at least one for anything
                    // at all.
                    let s = g.scale_factor();
                    let w = ((f32::from(r.size.width) * (row.size as f32 / d.total as f32) * s).round().max(if row.size > 0 { 1.0 } else { 0.0 })) / s;
                    style::fill_rect(g, Bounds { origin: r.origin, size: size(px(w), r.size.height) }, row.bar);
                }
                _ => cell.text(g, if row.dir { count(row.files) } else { String::new() }),
            }
        })
        .row_key(|d: &DiskUsage, row| d.shown.get(row).map_or(0, |r| style::key((&r.name, r.size, r.dir, r.files, d.total, [r.bar.h, r.bar.s, r.bar.l].map(f32::to_bits)))))
        .empty_text(if running { "Scanning…" } else { "Empty" })
        .on_select(cx.msg_with(|_: &()| Msg::Selected))
        .on_open(cx.msg_with(|r: &usize| Msg::Open(*r)))
        .on_context(cx.msg_with(|(r, at): &(usize, Point<Pixels>)| Msg::Context(*r, *at)))
        .on_drag(cx.msg_with(|r: &usize| Msg::Drag(*r)))
        // (Sorted as it is drawn, from the list's sort: nothing to be told.)
        .on_sort(|_, _| {});

        // Pressing a row that Show already highlighted does not emit a
        // selection change. That press is a fresh choice of the current item.
        let list = if self.reviewing.is_some() {
            list.on_press(cx.asks(|d: &mut Self, &(row, _): &(usize, Point<Pixels>), cx| {
                if let Some(id) = d.reviewing
                    && d.rows.3.get(row) == Some(&id)
                {
                    d.select_item(Some(id));
                    cx.invalidate();
                }
                false
            }))
        } else {
            list
        };

        div().flex_1().min_h_0().min_w_0().child(list)
    }

    fn status_text(&self, width: f32, short: bool) -> (String, String) {
        let Some(scan) = &self.scan else { return Default::default() };
        let (tree, progress, running, total) = (&scan.tree, &scan.progress, scan.running(), self.total);
        // What the pointer is over, or how the scan is going.
        let hovered = self.pointer.at.and_then(|pos| self.hit(pos)).map(|i| self.slices[i].node);
        if let Some((what, _)) = &self.busy {
            (what.clone(), String::new())
        } else if let Some(id) = hovered.or(self.selected) {
            let t = tree.read().unwrap();
            let n = &t.nodes[id as usize];
            let share = n.size as f64 / total as f64 * 100.0;
            let kind = if n.dir { format!(" — {}", plural(n.files, "1 file", "{n} files")) } else { String::new() };
            let floor = if n.unreadable { format!(" ({})", olo_kit::words::tr("some of it couldn’t be read")) } else { String::new() };
            let size = format_size(n.size);
            let mut details = olo_kit::tr!("{} — {} ({}% of this folder){}{}", n.name, size, olo_kit_base::numbers::fixed(share, 1), kind, floor);
            if short && style::text_width(details.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) > px(width) {
                details = format!("{} · {size} · {}{floor}", n.name, olo_kit_base::numbers::percent(share, 1));
            }
            (details, display_path(&t.path(id)))
        } else if running {
            let files = progress.files.load(Ordering::Relaxed);
            let bytes = progress.bytes.load(Ordering::Relaxed);
            let current = display_path(&progress.current.lock().unwrap());
            (olo_kit::tr!("Scanning… {}, {}", plural(files, "1 file", "{n} files"), format_size(bytes)), current)
        } else {
            let t = tree.read().unwrap();
            let unreadable = progress.unreadable.load(Ordering::Relaxed);
            let n = &t.nodes[self.folder as usize];
            let note = if unreadable > 0 { format!(" — {}", olo_kit::words::count(unreadable, "1 folder couldn’t be read", "{n} folders couldn’t be read")) } else { String::new() };
            (format!("{}{note}", olo_kit::tr!("{} in {}", format_size(n.size), plural(n.files, "1 file", "{n} files"))), String::new())
        }
    }

    /// Choose a side or a stack for the two displays. Either can be
    /// present alone, and a layer can reverse their reading order.
    fn displays(&mut self, part: &Part, room: Layout, width: f32, cx: &Cx<Self>) -> Element {
        let list = part.find("UsageList");
        let rings = part.find("UsageRings");
        let mut body = div().flex_1().min_h_0().min_w_0().flex().gap(px(m::SPACING));
        let Some(table) = list else {
            return body.child(self.chart_view(cx));
        };
        let files = table.props.get("files").and_then(serde_json::Value::as_bool).unwrap_or(true);
        if rings.is_none() || room == Layout::ListOnly {
            return body.child(self.list_part(width, files, cx));
        }
        let (chart, list_width) = match room {
            Layout::Beside(side) => (div().w(px(side)).h_full().flex_shrink_0(), width - side - m::SPACING),
            Layout::Stacked(side) => {
                body = body.flex_col();
                (div().w_full().h(px(side)).flex_shrink_0(), width)
            }
            Layout::ListOnly => unreachable!(),
        };
        let chart = chart.child(self.chart_view(cx));
        let list = self.list_part(list_width, files, cx);
        if part.children.first().is_some_and(|part| part.kind == "UsageList") { body.child(list).child(chart) } else { body.child(chart).child(list) }
    }

    pub(super) fn scan_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(scan) = &self.scan else { return div() };
        let running = scan.running();
        let tree = scan.tree.clone();
        let (width, height) = self.room(cx);
        let hosted = self.host.is_some();
        let short = height < SHORT;
        let gap = if hosted && short { m::TIGHT } else { m::SPACING };
        let parts = self.host.as_ref().and_then(|host| host.composition.clone()).unwrap_or_else(usual_parts);
        let rings = parts.find("UsageRings");
        let list = parts.find("UsageList").is_some();
        let displays = rings.is_some() || list;
        let show_path = parts.find("UsagePath").is_some();
        let collector = self.target_visible() && (!short || self.has_collection() || self.drag.is_some());
        let folded = short || parts.find("UsageCollector").is_some_and(|part| part.flag("compact"));
        let collector_h = collector.then_some(if folded { m::CONTROL_HEIGHT } else { COLLECTOR_HEIGHT });
        if !collector {
            self.collector = None;
            self.well_at = None;
        }
        let review = if collector { self.review_tip(short) } else { None };
        let has_status = parts.find("UsageStatus").is_some();
        let operation = running || self.busy.is_some();
        let status = has_status || operation || review.is_some();
        let stop = (!has_status && operation) || (!hosted && !collector && self.busy.is_some());
        let first_line = parts.children.first().is_some_and(|part| part.kind == "UsageStatus");
        let featured = hosted && !displays && !operation && review.is_none();
        let status_h = if stop || first_line || featured { m::CONTROL_HEIGHT } else { m::LABEL_ROW };
        let details = parts.find("UsageDetails").is_some();
        let guide = parts.find("UsageGuide").is_some() && collector && rings.is_some();
        let hint = review.unwrap_or_else(|| olo_kit::words::tr("Click a ring to go into a folder, the middle to go back up; drag anything you don’t need into the Collector."));
        let path_h = if hosted && short { m::LIST_ROW } else { m::CONTROL_HEIGHT };
        // The progress and details rows share their baseline spacing.
        // A selection or hover can change their text without resizing
        // the rings under the pointer.
        let note_h = if short && status {
            0.
        } else if review.is_some() || guide {
            paragraph_height(hint, width.max(1.))
        } else if details && (hosted || collector) {
            m::LABEL_ROW
        } else {
            0.
        };
        let split_gap = if !short && review.is_some() { gap / 2. } else { 0. };
        let room = if hosted {
            height - if show_path { path_h + gap } else { 0. } - if status { status_h + gap } else { 0. } - note_h - collector_h.map_or(0., |h| gap + h)
        } else {
            body_height(height, status_h + note_h, collector_h)
        };
        let shape = if list && rings.is_some() { layout(width, room, cx.scale_factor()) } else { Layout::ListOnly };
        let show_rings = rings.is_some() && (!list || shape != Layout::ListOnly);
        if !show_rings {
            self.pointer = Pointer::default();
            self.geometry.set(None);
        }
        if displays {
            let layers = if show_rings { rings.and_then(|part| part.number("depth")).unwrap_or(chart::RINGS as f32).clamp(1., chart::RINGS as f32) as usize } else { 1 };
            self.refresh_chart(&tree.read().unwrap(), &theme::palette(), layers);
        }
        self.total = tree.read().unwrap().nodes[self.folder as usize].size.max(1);
        let (mut line, more) = if status || details { self.status_text(width, short) } else { Default::default() };
        if short {
            if let Some(message) = review {
                line = message.to_owned();
            } else if details && !more.is_empty() {
                let joined = format!("{line} · {more}");
                if style::text_width(joined.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)) <= px(width) {
                    line = joined;
                }
            }
        }
        let label = StringView::new(line).cut(true);
        let label = if featured { label.size(style::LEAD_SIZE).bold(true) } else { label };
        let mut status_row = div().flex().items_center().h(px(status_h)).flex_shrink_0().gap(px(m::SPACING)).child(div().min_w_0().flex_1().child(label.height(status_h)));
        if stop {
            let command = if self.busy.is_some() { "stop-removing" } else { "stop" };
            status_row = status_row.child(Button::new("Stop").on_click(cx.msg_with(move |_: &ClickEvent| Msg::Command(command.into()))));
        }
        let mut status_row = Some(status_row);
        let mut note = div().h(px(note_h)).flex_shrink_0();
        let use_guide = guide && show_rings && !operation && more.is_empty() && review.is_none();
        if let Some(message) = review {
            note = note.child(StringView::new(message).wrap(true));
        } else if use_guide {
            note = note.child(StringView::new(hint).wrap(true).dim(true));
        } else if details && note_h > 0. {
            let text = if more.is_empty() && !show_path && !status { display_path(&tree.read().unwrap().path(self.folder)) } else { more };
            note = note.child(StringView::new(text).dim(true).cut(true).height(m::LABEL_ROW));
        }
        let mut note = (note_h > 0.).then_some(note);
        let mut out = div().size_full().flex().flex_col().min_w_0().min_h_0();
        let mut previous = "";
        let mut append = |kind: &'static str, item: Element| {
            let space = match (previous, kind) {
                ("", _) => 0.,
                ("status", "note") | ("note", "status") => split_gap,
                ("note", "collector") => gap - split_gap,
                _ => gap,
            };
            previous = kind;
            out.extend([item.mt(px(space))]);
        };
        for part in &parts.children {
            match part.kind.as_str() {
                "UsagePath" => append("path", self.path_part(width, short, cx)),
                "UsageSplit" | "UsageList" | "UsageRings" => append("visuals", self.displays(part, shape, width, cx)),
                "UsageStatus" => {
                    if let Some(item) = status_row.take() {
                        append("status", item);
                    }
                }
                "UsageGuide" if use_guide || !details => {
                    if let Some(item) = note.take() {
                        append("note", item);
                    }
                }
                "UsageDetails" if !use_guide => {
                    if let Some(item) = note.take() {
                        append("note", item);
                    }
                }
                "UsageCollector" if collector => {
                    if review.is_some()
                        && !details
                        && !guide
                        && let Some(item) = note.take()
                    {
                        append("note", item);
                    }
                    if let Some(h) = collector_h {
                        append("collector", self.collector_view(folded, h, cx));
                    }
                }
                _ => {}
            }
        }
        if status && let Some(item) = status_row.take() {
            append("status", item);
        }
        out
    }
}
