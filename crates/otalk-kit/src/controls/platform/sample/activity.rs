//! Activity previews draw fixed readings. In a comparison, only a section
//! name can go back to the simulated app. No monitor runs here.

use super::*;
use olo_kit::{
    widgets::{SCROLL_BAR, dashboard},
    words::tr_keyed,
};

/// The example opens with the monitor's built-in chart groups. A
/// comparison never reads a saved monitor configuration.
pub(super) fn collection() -> Vec<Piece> {
    olo_activity::Settings::default().views.into_iter().map(|keys| Piece::Art(Scene::CollectionGraph(keys.iter().filter_map(|k| example_series(k).map(|s| s.key)).collect()))).collect()
}

pub(super) fn page(parts: Vec<Piece>) -> Piece {
    Piece::MonitorPage(Box::new(Piece::Stack(false, parts)))
}

// Use the same bounds for graphs, facts and the table below the readings.
// Only Overview reserves a scroll track alongside the grid. Keep the
// sidebar outside these margins, even when the menu takes its place.
pub(super) fn area(b: Rect, body: &Piece) -> Rect {
    let grid = matches!(body, Piece::Stack(_, parts) if parts.iter().any(|part| matches!(part, Piece::Tiles(..))));
    let track = if grid { SCROLL_BAR } else { 0. };
    let gap = dashboard::GAP;
    let width = f32::from(b.size.width);
    let height = f32::from(b.size.height);
    let rect = if width >= 2. * gap + track + m::CONTROL_HEIGHT { slice(b, true, gap, width - 2. * gap - track) } else { b };
    if height >= 2. * gap + m::CONTROL_HEIGHT { slice(rect, false, gap, height - 2. * gap) } else { rect }
}

pub(super) fn columns(b: Rect, max: usize, count: usize) -> usize {
    let width = f32::from(b.size.width);
    let cols = dashboard::across(width, olo_activity::OVERVIEW_MIN_WIDTH, max).min(count);
    // An inert preview cannot scroll. Widen the grid only enough to
    // keep the titles visible. Preserve the requested order and limit.
    let rows = ((f32::from(b.size.height) + dashboard::GAP) / (m::LIST_ROW + m::TIGHT + dashboard::GAP)) as usize;
    let need = count.div_ceil(rows.max(1));
    cols.max(need.min(dashboard::across(width, 84., max)))
}

pub(super) fn fold_processes(b: Rect, max: usize, count: usize) -> bool {
    let rows = count.div_ceil(columns(b, max, count)) as f32;
    let titles = rows * (m::LIST_ROW + m::TIGHT + dashboard::GAP) - dashboard::GAP;
    let table = 2. * (m::LIST_ROW + m::TIGHT);
    f32::from(b.size.height) < (titles + table).max(5. * m::LIST_ROW + m::SECTION)
}

pub(super) fn tiles(g: &mut Painter, b: Rect, p: &Palette, max: usize, items: &[Piece]) {
    let cols = columns(b, max, items.len());
    let rows = items.len().div_ceil(cols);
    let height = (f32::from(b.size.height) - dashboard::GAP * (rows - 1) as f32) / rows as f32;
    if height <= 0. {
        return;
    }
    for (card, rect) in items.iter().zip(dashboard::flow(b, items.len(), 0., cols, height)) {
        olo_kit::review::own_grid(g, rect);
        card.paint(g, rect, p);
    }
}

#[derive(Hash)]
pub(super) struct Tile {
    icon: Option<&'static str>,
    caption: String,
    legend: bool,
}

impl Tile {
    pub(super) fn new(source: &str, caption: bool, legend: bool) -> Option<Self> {
        let section = Section::ALL.into_iter().find(|s| s.name() == source)?;
        let icon = if section == Section::Sensors { "power" } else { section.icon() };
        let caption = if caption { olo_activity::example_caption(section) } else { String::new() };
        Some(Self { icon: Some(icon), caption, legend })
    }

    pub(super) fn graph() -> Self {
        Self { icon: None, caption: String::new(), legend: true }
    }

    pub(super) fn icon(&self, g: &mut Painter, row: Rect, labels: f32, show_value: bool) -> f32 {
        let Some(icon) = self.icon else { return 0. };
        if !show_value || row.size.height < px(m::LIST_ROW) || row.size.width < px(labels + m::LIST_ROW + 8.) {
            return 0.;
        }
        let at = point(row.left() + px(m::SPACING), icon_middle(g, row));
        if icons::paint(g, style::snap_centred(g, at, 16., 16.), icon) { m::LIST_ROW } else { 0. }
    }

    pub(super) fn details(&self, g: &mut Painter, b: Rect, p: &Palette, lines: &[(&ExampleSeries, Hsla)], plot: bool) -> Rect {
        let mut area = b;
        let reserve = if plot { m::LIST_ROW } else { 0. };
        let width = f32::from(b.size.width);
        if !self.caption.is_empty() && b.size.height >= px(reserve + m::LABEL_ROW) && measure(&self.caption) + 8. <= width {
            let band = slice(b, false, 0., m::LABEL_ROW);
            text(g, band, &self.caption, style::Align::Left, false, style::secondary_on(p, p.document_background));
            describe(g, band, "Label", &self.caption, None);
            area = slice(b, false, m::LABEL_ROW, f32::from(b.size.height) - m::LABEL_ROW);
        }
        let h = f32::from(area.size.height);
        if !self.legend || h < reserve + charts::FACT_ROW + m::TIGHT {
            return area;
        }
        let mut items: Vec<_> = lines.iter().map(|&(series, color)| legend_item(series, color, self.icon.is_some())).collect();
        if self.icon.is_some() && lines.len() == 1 && lines[0].0.key == "battery" {
            items.extend(ExampleSeries::lines(p, &["battery-power"]).into_iter().map(|(s, color)| legend_item(s, color, true)));
        }
        let length = width - 2. * m::TIGHT;
        let fits = items.iter().all(|i| measure(i.name.as_str()) + measure(i.value.as_str()) + 2. * m::SPACING <= length);
        let height = charts::legend_height(length, &items);
        if !fits || height <= 0. || h < height + m::TIGHT + reserve {
            return area;
        }
        let band = slice(slice(area, false, h - height, height), true, m::TIGHT, length);
        charts::legend(g, band, &items);
        let label = items.iter().map(|it| format!("{} {}", it.name, it.value)).collect::<Vec<_>>().join(" · ");
        describe(g, band, "Label", &label, None);
        slice(area, false, 0., h - height - m::TIGHT)
    }
}

fn legend_item(series: &ExampleSeries, color: Hsla, tile: bool) -> charts::LegendItem {
    let name = match series.key {
        _ if !tile => tr(series.name),
        "gpu-busy" | "cpu" => tr("Busy"),
        "memory" => tr("Used"),
        "net-rx" => tr_keyed("Network In", "In"),
        "net-tx" => tr_keyed("Network Out", "Out"),
        "disk-read" => tr_keyed("Disk Read", "Read"),
        "disk-write" => tr_keyed("Disk Written", "Written"),
        "battery-power" => tr_keyed("Electrical Power", "Power"),
        _ => tr(series.name),
    };
    charts::LegendItem { color, name: name.into(), value: series.format(series.values[60]).into() }
}

/// Separate the app's own page chooser from its picture. All remaining
/// controls, including process actions, stay inside the drawing.
pub(super) struct Navigation {
    order: Vec<Section>,
    current: Section,
    width: f32,
    right: bool,
    target: gestures::SampleSection,
}

impl Navigation {
    pub(super) fn take(n: &Node, body: &mut Piece) -> Option<Self> {
        let target = gestures::SampleSection::new(n)?;
        let (nav, right) = match body {
            Piece::Stack(true, parts) if parts.len() == 2 => {
                let index = parts.iter().position(|part| matches!(part, Piece::Navigation(..)))?;
                let nav = parts.remove(index);
                *body = parts.pop()?;
                (nav, index == 1)
            }
            Piece::Navigation(..) => (std::mem::replace(body, Piece::Stack(false, Vec::new())), false),
            _ => return None,
        };
        let Piece::Navigation(order, current, _) = nav else { return None };
        Some(Self { order, current, width: navigation_width(n), right, target })
    }

    pub(super) fn build(self, n: &Node, body: Piece, cx: &mut Cx<Window>) -> Element {
        use olo_kit::widgets::{MenuField, Sidebar, sidebar::Row};
        use std::cell::Cell;

        let Self { order, current, width, right, target } = self;
        let id = format!("sample-sections-{}", n.key);
        let chosen = order.iter().position(|&s| s == current).unwrap_or_default();
        // Measure each pane separately. Rebuild only when its width
        // crosses Activity's sidebar threshold.
        let fits = move |w| olo_activity::section_layout(f32::from(w), width).0;
        let room = cx.keyed_view_state(id.clone(), |cx| Cell::new(cx.viewport_size().width));
        let sidebar = fits(room.get());
        let key = n.key.clone();
        let sections = order.clone();
        let choose = cx.listener(move |w: &mut Window, index: &usize, cx| {
            if w.controls.platform.sample == Some(Sample::Interactive)
                && w.component_node(&key).is_some()
                && let Some(page) = sections.get(*index)
            {
                w.invoke_guarded(&key, "change", vec![page.name().into()], gestures::Guard::SampleSection(target), cx);
            }
        });
        let key = style::key(&body);
        let picture = canvas(move |g, b| body.paint(g, b, &theme::palette())).paint_key(key).flex_1().min_w_0().min_h_0();
        let row = div().flex().flex_1().min_h_0().min_w_0();
        let section = if sidebar {
            let rows = order.iter().map(|s| Row::new(s.icon(), s.name())).collect::<Vec<_>>();
            let list = Sidebar::new(id, rows, chosen).on_choose(choose).build_in_view(cx);
            let list = div().w(px(width)).flex_shrink_0().h_full().child(list);
            if right { row.child(picture).child(list) } else { row.child(list).child(picture) }
        } else {
            let names = order.iter().map(|s| s.name().into()).collect();
            let menu = MenuField::new(id, names, chosen).name("Section").on_change(choose);
            row.flex_col().child(div().flex().flex_shrink_0().px(px(m::WINDOW_INSET)).py(px(m::TIGHT)).child(menu)).child(picture)
        };
        section.on_bounds_changed(cx.listener(move |_, b: &Rect, cx| {
            if b.size.width > px(0.) {
                room.set(b.size.width);
                if fits(b.size.width) != sidebar {
                    cx.invalidate();
                }
            }
        }))
    }
}

pub(super) fn detail(kind: &str) -> Option<Scene> {
    let graph = |source| reading_with_tile(&[source], true, Tile::new(source, true, true));
    Some(match kind {
        // The CPU page also shows user time. The Overview tile omits it.
        "ProcessorUse" => reading_with_tile(&["cpu", "cpu-user", "cpu-system", "cpu-iowait"], true, Tile::new("CPU", false, true)),
        "MemoryUse" => graph("Memory"),
        "NetworkLinks" => graph("Network"),
        "DriveActivity" => graph("Disks"),
        "GraphicsLoad" => graph("GPU"),
        "BatteryLevel" => graph("Sensors"),
        "SensorReadings" => reading(&["temperature"], true),
        _ => {
            let card = olo_activity::example_detail(kind)?;
            if card.rows.is_empty() { Scene::Reading(card.title, card.value, false, vec![], None) } else { Scene::Facts(card) }
        }
    })
}

// Give new lines to long translated labels and figures. Reuse the same
// measurement when allocating cards and painting them.
fn lines(card: &olo_activity::ExampleDetail, width: f32) -> impl Iterator<Item = (&str, &str, f32, bool)> {
    let heading = std::iter::once((card.title, card.value.as_str()));
    let fields = card.rows.iter().map(|(name, value)| (name.as_str(), value.as_str()));
    heading.chain(fields).enumerate().map(move |(i, (name, value))| {
        let label = if i == 0 { f32::from(style::text_width(name.to_owned(), style::SMALL_SIZE, style::ui_font(FontWeight::BOLD))).ceil() } else { measure(name) };
        let reserved = if value.is_empty() { 0. } else { measure(value) + m::SPACING };
        (name, value, reserved, label + m::SPACING + reserved > width)
    })
}

// A short set of facts keeps its natural height. Leave the rest of
// the page to the plots. In a short pane share the space by row count.
pub(super) fn paint_page(g: &mut Painter, b: Rect, p: &Palette, body: &Piece) {
    let Piece::Stack(false, items) = body else { return body.paint(g, b, p) };
    if !items.iter().any(|item| matches!(item, Piece::Art(Scene::Facts(_)))) {
        return body.paint(g, b, p);
    }
    let mut plots = 0;
    let mut legend = false;
    let mut extra = 0.;
    let mut savings = 0.;
    let minimum = m::LIST_ROW + m::TIGHT;
    let mut room = f32::from(b.size.height) - m::TIGHT * items.len().saturating_sub(1) as f32;
    let mut sizes = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Piece::Art(Scene::Facts(card)) => {
                let width = f32::from(well(g, b).size.width);
                let count = card.rows.len() + 1;
                let wrapped = lines(card, width).filter(|(_, _, _, wrap)| *wrap).count();
                let fields = (count - wrapped) as f32 * m::LIST_ROW + wrapped as f32 * 2. * m::LABEL_ROW;
                let saving = if wrapped == 0 { count as f32 * (m::LIST_ROW - m::LABEL_ROW) } else { 0. };
                let wanted = fields + 3. * m::TIGHT - minimum;
                sizes.push((minimum, wanted, saving));
                savings += saving;
                extra += wanted;
                room -= minimum;
            }
            Piece::Art(Scene::Reading(_, _, true, keys, tile)) => {
                plots += 1;
                legend |= keys.len() > 1 && tile.as_ref().is_some_and(|t| t.legend && t.caption.is_empty());
                sizes.push((0., 0., 0.));
                room -= 2. * m::LIST_ROW;
            }
            Piece::Art(Scene::Reading(_, _, false, ..)) => {
                sizes.push((m::LIST_ROW, 0., 0.));
                room -= m::LIST_ROW;
            }
            _ => return body.paint(g, b, p),
        }
    }
    if room < 0. {
        // A narrow window adds a section menu. Fit one title per well
        // before reserving any room for extra lines or sparklines.
        let status = sizes.iter().filter(|(base, ..)| *base == m::LIST_ROW).count();
        let wells = items.len() - status;
        let free = f32::from(b.size.height) - status as f32 * m::LABEL_ROW;
        // Once every title fits, give a small trace priority over gaps.
        let trace = if legend { ((free - wells as f32 * m::CONTROL_HEIGHT) / plots as f32).clamp(0., 2. * m::TIGHT) } else { 0. };
        let free = free - trace * plots as f32;
        let gaps = items.len().saturating_sub(1) as f32;
        let gap = ((free - wells as f32 * m::CONTROL_HEIGHT) / gaps.max(1.)).clamp(0., m::TIGHT);
        let height = (free - gaps * gap) / wells as f32;
        if height < m::LABEL_ROW + m::TIGHT {
            return body.paint(g, b, p);
        }
        let mut y = 0.;
        for (item, (base, ..)) in items.iter().zip(sizes) {
            let h = if base == m::LIST_ROW {
                m::LABEL_ROW
            } else if base == 0. {
                height + trace
            } else {
                height
            };
            item.paint(g, slice(b, false, y, h), p);
            y += h + gap;
        }
        return;
    }
    // A graph already has one row for its heading and one for its trace.
    // Leave room for the well, the legend and their spacing. Use the
    // compact fact pitch only if every fact still fits, including wraps.
    let legend_room = (charts::FACT_ROW + 2. * m::TIGHT) * plots as f32;
    if legend && room - extra < legend_room + m::LIST_ROW * plots as f32 && room - extra + savings >= legend_room {
        for (_, wanted, saving) in &mut sizes {
            *wanted -= *saving;
        }
        extra -= savings;
    }
    let share = (room / extra.max(1.)).min(1.);
    let plot = 2. * m::LIST_ROW + (room - extra).max(0.) / plots.max(1) as f32;
    let mut y = 0.;
    for (item, (base, wanted, _)) in items.iter().zip(sizes) {
        let height = if base == 0. { plot } else { base + share * wanted };
        item.paint(g, slice(b, false, y, height), p);
        y += height + m::TIGHT;
    }
}

pub(super) fn facts(g: &mut Painter, b: Rect, p: &Palette, card: &olo_activity::ExampleDetail) {
    let height = f32::from(b.size.height);
    let width = f32::from(b.size.width);
    if height < m::LABEL_ROW || width < m::LABEL_ROW {
        return;
    }
    let count = card.rows.len() + 1;
    let pitch = if height >= count as f32 * m::LIST_ROW { m::LIST_ROW } else { m::LABEL_ROW };
    // Count only rows that can be drawn. A card with room for its
    // heading alone should leave the same space above and below it.
    let visible = count.min((height / pitch) as usize);
    let mut spare = (height - visible as f32 * pitch).max(0.);
    let mut y = if visible == 1 { spare * 0.5 } else { (spare * 0.5).min(m::TIGHT) };
    spare -= y;
    let ink = style::c(p.document_text);
    let dim = style::secondary_on(p, p.document_background);
    olo_kit::review::own_grid(g, b);
    for (i, (name, value, reserved, wrap)) in lines(card, width).enumerate() {
        if y + pitch > height {
            break;
        }
        let head = i == 0;
        let more = 2. * m::LABEL_ROW - pitch;
        let stacked = wrap && !value.is_empty() && spare >= more;
        let h = if stacked { 2. * m::LABEL_ROW } else { pitch };
        let row = slice(b, false, y, h);
        let (label, figure) = if stacked {
            spare -= more;
            (slice(row, false, 0., m::LABEL_ROW), slice(row, false, m::LABEL_ROW, m::LABEL_ROW))
        } else {
            let reserved = if wrap { reserved.min(width * 0.58) } else { reserved };
            (slice(row, true, 0., width - reserved), slice(row, true, width - reserved, reserved))
        };
        text(g, label, name, style::Align::Left, head, if head { ink } else { dim });
        if !value.is_empty() {
            text(g, figure, value, style::Align::Right, false, ink);
        }
        if !stacked && let Some(key) = i.checked_sub(1).and_then(|at| card.traces.get(at)) {
            let start = measure(name) + m::SPACING;
            let room = f32::from(label.size.width) - start;
            if room > 3. * m::CONTROL_HEIGHT {
                trace(g, slice(slice(row, true, start, room), false, 2., pitch - 4.), &ExampleSeries::lines(p, &[*key]), false);
            }
        }
        describe(g, row, if head { "Heading" } else { "Status" }, name, (!value.is_empty()).then_some(value));
        y += h;
    }
}
