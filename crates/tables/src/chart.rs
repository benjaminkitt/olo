//! Chart data comes from the calculated sheet revision. Redrawing or
//! resizing a chart never asks the evaluator to scan its source again.

use crate::{
    data,
    formula::{Results, Value},
    sheet::{Cell, Sheet, column},
    workbook::{Chart, ChartKind},
};
use olo_kit::{
    Bounds, Element, FontWeight, Painter, PathBuilder, Pixels, Styled as _, agent, canvas,
    palette::Hue,
    point, px, size,
    style::{self, Align},
    theme,
};
use std::{
    f32::consts::{FRAC_PI_2, TAU},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

struct Point {
    category: String,
    x: f64,
    y: f64,
    bar_left: f32,
}

struct Category {
    x: f64,
    name: String,
}

struct Series {
    name: String,
    points: Vec<Point>,
}

#[derive(Clone)]
pub struct Plot {
    definition: Chart,
    series: Arc<Vec<Series>>,
    categories: Arc<Vec<Category>>,
    bars_per_group: usize,
}

impl Plot {
    pub fn read(sheet: &Sheet, result: &Results, chart: &Chart, filtered: Option<&std::collections::BTreeSet<usize>>, stop: &AtomicBool) -> Self {
        let (a, b) = chart.range.corners();
        let first = a.col + usize::from(a.col < b.col);
        let start = a.row + usize::from(chart.headers);
        let mut series = Vec::new();
        let maximum = if chart.kind == ChartKind::Pie { 1 } else { 8 };
        // Filter before sampling. Otherwise a thin set of matching rows
        // can disappear entirely from a chart of a large table.
        let visible: Vec<_> = (start..=b.row).take_while(|_| !stop.load(Ordering::Relaxed)).filter(|&row| sheet.layout.height(row) > 0 && !filtered.is_some_and(|set| set.contains(&row))).collect();
        let step = if chart.kind == ChartKind::Pie { 1 } else { visible.len().div_ceil(2048).max(1) };
        for col in (first..=b.col).filter(|&col| sheet.layout.width(col) > 0).take(maximum) {
            let mut points = Vec::new();
            let name = if chart.headers { data::value(sheet, result, Cell { row: a.row, col }).display() } else { column(col) };
            let last = visible.len().saturating_sub(1);
            let end = (last % step != 0).then_some(last);
            for index in (0..visible.len()).step_by(step).chain(end) {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let row = visible[index];
                let Value::Number(y) = data::value(sheet, result, Cell { row, col }) else { continue };
                if chart.kind == ChartKind::Pie && y <= 0. {
                    continue;
                }
                let value = if first > a.col { data::value(sheet, result, Cell { row, col: a.col }) } else { Value::Number((row - start + 1) as f64) };
                let x = match value {
                    Value::Number(n) if chart.kind == ChartKind::Scatter => n,
                    _ if chart.kind == ChartKind::Scatter => continue,
                    _ => index as f64,
                };
                let category = value.display().chars().take(60).collect();
                points.push(Point { category, x, y, bar_left: 0. });
            }
            if chart.kind == ChartKind::Pie && points.len() > 8 {
                points.sort_by(|a, b| b.y.total_cmp(&a.y));
                let other = points.drain(7..).map(|p| p.y).sum();
                points.push(Point { x: 7., y: other, bar_left: 0., category: olo_kit::tr!("Other").into() });
            }
            if !points.is_empty() {
                series.push(Series { name, points });
            }
        }
        // A row can have a number in only its second or third series.
        // Share an axis across the series and center each group of bars
        // on its label. Keep every bar the same width.
        let mut categories = Vec::new();
        let mut bars_per_group = 1;
        if chart.kind != ChartKind::Pie {
            let mut points: Vec<_> = series.iter_mut().flat_map(|s| &mut s.points).collect();
            points.sort_by(|a, b| a.x.total_cmp(&b.x));
            for group in points.chunk_by_mut(|a, b| a.x == b.x) {
                let first = &mut group[0];
                categories.push(Category { x: first.x, name: std::mem::take(&mut first.category) });
                if chart.kind == ChartKind::Bar {
                    let count = group.len();
                    bars_per_group = bars_per_group.max(count);
                    for (i, pt) in group.iter_mut().enumerate() {
                        pt.bar_left = i as f32 - count as f32 * 0.5;
                    }
                }
            }
        }
        Self { definition: chart.clone(), series: Arc::new(series), categories: Arc::new(categories), bars_per_group }
    }

    pub fn view(&self, width: f32, room: f32) -> Element {
        let chart = self.clone();
        let legend = self.series.first().map_or(0, |s| s.points.len()) as f32 * 18.;
        let natural = 152. + legend;
        let room = if room > 0. { room.max(72.) } else { natural.max(192.) };
        let beside = self.definition.kind == ChartKind::Pie && width >= 250. && room < natural;
        let height = if beside {
            room.max(legend + 10.)
        } else if self.definition.kind == ChartKind::Pie {
            natural
        } else {
            room.min(192.)
        };
        canvas(move |g, b| chart.paint(g, b, beside.then_some(room))).w_full().h(px(height)).flex_shrink_0()
    }

    fn paint(&self, g: &mut Painter, b: Bounds<Pixels>, beside: Option<f32>) {
        // Category labels line up with the plotted points. The controls
        // below the plot have their own label and text columns.
        olo_kit::review::own_grid(g, b);
        let p = theme::palette();
        let ink = style::c(p.document_text);
        let stroke = style::shade(&p, p.document_background, 1.18);
        let font = style::ui_font(FontWeight::NORMAL);
        style::fill_rect(g, b, style::c(p.document_background));
        style::sunken(g, b, &p, false);
        let width = f32::from(b.size.width);
        let height = f32::from(b.size.height);
        if width < 100. || height < 70. {
            return;
        }
        let xy = |x, y| point(b.left() + px(x), b.top() + px(y));
        let label = |g: &mut Painter, x, y, text: String, align, room| {
            let pt = xy(x, y);
            style::label_fit(g, pt.x, pt.y, align, text, style::DETAIL_SIZE, font.clone(), ink, px(room));
        };
        let hues = [Hue::Blue, Hue::Orange, Hue::Teal, Hue::Purple, Hue::Green, Hue::Pink, Hue::Brown, Hue::Gray];
        let color = |index: usize| style::c(p.hue(hues[index % hues.len()]));
        let title = &self.definition.title;
        let Some(first) = self.series.first() else {
            label(g, width / 2., height / 2., olo_kit::tr!("No numeric values").to_owned(), Align::Center, width - 14.);
            return;
        };
        let summary = self.series.iter().map(|s| format!("{} ({})", s.name, s.points.len())).collect::<Vec<_>>().join(", ");
        g.agent(agent::Node { role: "Chart", name: Some(title.clone().into()), value: Some(summary.into()), bounds: b, enabled: true, ..Default::default() });
        if self.definition.kind == ChartKind::Pie {
            let disk = beside.map_or(152., |room| room.min(width * 0.42).min(152.));
            let radius = (disk * 0.5 - 8.).min(width * 0.5 - 8.).min(62.);
            let center = if let Some(room) = beside { xy(disk * 0.5, room * 0.5) } else { xy(width * 0.5, 76.) };
            let total = first.points.iter().map(|pt| pt.y).sum::<f64>();
            if !total.is_finite() || total <= 0. {
                return;
            }
            let mut angle = -FRAC_PI_2;
            for (i, pt) in first.points.iter().enumerate() {
                let share = (pt.y / total) as f32;
                let count = (share * 160.).ceil().max(1.) as usize;
                let mut wedge = PathBuilder::fill();
                wedge.move_to(center);
                for step in 0..=count {
                    let a = angle + TAU * share * step as f32 / count as f32;
                    wedge.line_to(point(center.x + px(radius * a.cos()), center.y + px(radius * a.sin())));
                }
                wedge.close();
                if let Ok(path) = wedge.build() {
                    g.paint_path(path, color(i));
                }
                angle += TAU * share;
                if i < 8 {
                    let (start, top) = if beside.is_some() { (disk, 14.) } else { (0., 155.) };
                    let y = top + 18. * i as f32;
                    style::dot(g, xy(start + 12., y), 7., color(i));
                    label(g, start + 22., y, pt.category.clone(), Align::Left, (width - start - 80.).max(1.));
                    label(g, width - 10., y, format!("{:.1}%", share * 100.), Align::Right, 46.);
                }
            }
            return;
        }
        let mut xmin = f64::MAX;
        let mut xmax = f64::MIN;
        let mut ymin = f64::MAX;
        let mut ymax = f64::MIN;
        for pt in self.series.iter().flat_map(|s| s.points.iter()) {
            xmin = xmin.min(pt.x);
            xmax = xmax.max(pt.x);
            ymin = ymin.min(pt.y);
            ymax = ymax.max(pt.y);
        }
        let bar = self.definition.kind == ChartKind::Bar;
        if bar {
            ymin = ymin.min(0.);
            ymax = ymax.max(0.);
        }
        if ymin == ymax {
            let gap = (ymin.abs() * 0.1).max(1.);
            ymin -= gap;
            ymax += gap;
        }
        if xmin == xmax {
            xmin -= 0.5;
            xmax += 0.5;
        }
        let whole = self.series.iter().flat_map(|s| s.points.iter()).all(|p| p.y.fract() == 0.);
        let categories = height >= 96.;
        let legend = height >= 120. || (self.series.len() > 1 && height >= 96.);
        let (left, right, top) = (46., width - 10., 14.);
        let bottom = height - (if categories { 26. } else { 10. }) - (if legend { 20. } else { 0. });
        let maximum = ((bottom - top) / 21.).floor().clamp(2., 4.) as usize;
        let wanted = (ymax - ymin) / maximum as f64;
        let magnitude = 10f64.powf(wanted.log10().floor());
        let mut intervals = maximum;
        for step in [1., 2., 2.5, 5., 10., 20., 25.].map(|m| m * magnitude) {
            if step < wanted || (whole && step.fract() != 0.) {
                continue;
            }
            let lo = (ymin / step).floor();
            let hi = (ymax / step).ceil();
            if hi > lo && hi - lo <= maximum as f64 && (hi * step - lo * step).is_finite() {
                ymin = lo * step;
                ymax = hi * step;
                intervals = (hi - lo) as usize;
                break;
            }
        }
        let slot = (right - left) / (xmax - xmin + 1.) as f32;
        let pad = if bar { slot * 0.5 } else { 0. };
        let x = |value: f64| left + pad + ((value - xmin) / (xmax - xmin)) as f32 * (right - left - 2. * pad);
        let y = |value: f64| bottom - ((value - ymin) / (ymax - ymin)) as f32 * (bottom - top);
        if !(xmax - xmin).is_finite() || !(ymax - ymin).is_finite() {
            return;
        }
        for j in 0..=intervals {
            let n = ymin + (ymax - ymin) * j as f64 / intervals as f64;
            let yy = y(n);
            style::hline_above(g, b.left() + px(left), b.left() + px(right), b.top() + px(yy), stroke);
            let label_text = if n.abs() >= 100000. || (n != 0. && n.abs() < 0.001) { format!("{n:.0e}") } else { Value::Number(n).display() };
            label(g, left - 5., yy, label_text, Align::Right, left - 10.);
        }
        let key_width = (width - 14.) / self.series.len() as f32;
        for (index, s) in self.series.iter().enumerate() {
            let hue = color(index);
            let mut line = PathBuilder::stroke(px(1.5));
            let w = slot * 0.8 / self.bars_per_group as f32;
            for (i, pt) in s.points.iter().enumerate() {
                let (xx, yy) = (x(pt.x), y(pt.y));
                match self.definition.kind {
                    ChartKind::Line => {
                        if i == 0 {
                            line.move_to(xy(xx, yy));
                        } else {
                            line.line_to(xy(xx, yy));
                        }
                        if s.points.len() < 30 {
                            style::dot(g, xy(xx, yy), 4., hue);
                        }
                    }
                    ChartKind::Scatter => style::dot(g, xy(xx, yy), 5., hue),
                    ChartKind::Bar => {
                        let origin = xy(xx + w * pt.bar_left, yy.min(y(0.)));
                        style::fill_rect(g, Bounds { origin, size: size(px(w.max(0.5)), px((yy - y(0.)).abs())) }, hue);
                    }
                    ChartKind::Pie => {}
                }
            }
            if self.definition.kind == ChartKind::Line
                && let Ok(path) = line.build()
            {
                g.paint_path(path, hue);
            }
            if !legend {
                continue;
            }
            let xx = 10. + index as f32 * key_width;
            style::dot(g, xy(xx, height - 12.), 6., hue);
            label(g, xx + 6., height - 12., s.name.clone(), Align::Left, (key_width - 10.).max(1.));
        }
        if !categories {
            return;
        }
        if let Some((a, b)) = self.categories.first().zip(self.categories.last()) {
            // Reserve the outer categories, then fit additional labels
            // under their actual bars. A long label must leave the next
            // category intact even at a fractional scale.
            let gap = olo_kit::metrics::TIGHT;
            let space = right - left;
            let measure = |pt: &Category| f32::from(style::text_width(pt.name.clone(), style::DETAIL_SIZE, font.clone())).ceil() + 1.;
            let draw = |g: &mut Painter, pt: &Category, mid: f32, width: f32| {
                label(g, mid, bottom + 11., pt.name.clone(), Align::Center, width);
            };
            if a.x == b.x {
                draw(g, a, (left + right) * 0.5, space);
                return;
            }
            let mut first_width = measure(a);
            let mut last_width = measure(b);
            let available = space - gap;
            if first_width + last_width > available {
                first_width = first_width.min((available * 0.5).max(available - last_width));
                last_width = available - first_width;
            }
            let start = (x(a.x) - first_width * 0.5).max(left).min(right - gap - last_width - first_width);
            let finish = (x(b.x) + last_width * 0.5).min(right).max(start + first_width + gap + last_width);
            draw(g, a, start + first_width * 0.5, first_width);
            draw(g, b, finish - last_width * 0.5, last_width);
            if self.definition.kind == ChartKind::Scatter {
                return;
            }
            let mut cursor = start + first_width + gap;
            let limit = finish - last_width - gap;
            for pt in self.categories.iter() {
                let center = x(pt.x);
                if center >= limit {
                    break;
                }
                if center <= cursor {
                    continue;
                }
                let width = measure(pt);
                if center - width * 0.5 < cursor || center + width * 0.5 > limit {
                    continue;
                }
                draw(g, pt, center, width);
                cursor = center + width * 0.5 + gap;
            }
        }
    }
}
