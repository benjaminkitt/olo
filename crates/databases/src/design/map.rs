//! Lay out parent tables after their children. Long links and cycles
//! travel above the cards. The selected link uses the navigation color.

use super::*;
use olo_kit::{Hsla, MouseButton, MouseDownEvent, Painter, widgets::ScrollView};
use std::{cell::Cell, collections::BTreeMap, rc::Rc};

const GAP: f32 = 68.;
const HEADER: f32 = olo_kit::metrics::CONTROL_HEIGHT;
const ROW: f32 = HEADER;
const PAD: f32 = 14.;
const TOP: f32 = 28.;
const MAX_TABLES: usize = 48;
const MAX_EDGES: usize = 96;

struct Key {
    name: String,
    primary: bool,
    foreign: bool,
    links: Vec<usize>,
}

struct Card {
    table: String,
    keys: Vec<Key>,
    rank: usize,
    top: f32,
}

impl Card {
    fn key(&mut self, name: &str, primary: bool, foreign: bool, edge: Option<usize>) -> usize {
        let index = self.keys.iter().position(|key| key.name.eq_ignore_ascii_case(name)).unwrap_or_else(|| {
            self.keys.push(Key { name: name.to_owned(), primary: false, foreign: false, links: vec![] });
            self.keys.len() - 1
        });
        let key = &mut self.keys[index];
        key.primary |= primary;
        key.foreign |= foreign;
        if let Some(edge) = edge {
            key.links.push(edge);
        }
        index
    }

    fn height(&self) -> f32 {
        HEADER + self.keys.len() as f32 * ROW + 4.
    }
}

struct Wire {
    from: usize,
    to: usize,
    from_key: usize,
    to_key: usize,
    link: usize,
}

pub(super) struct Graph {
    cards: Vec<Card>,
    wires: Vec<Wire>,
    ranks: usize,
    height: f32,
    pub(super) local: bool,
}

impl Graph {
    pub(super) fn build(links: &[db::Relation], tables: &db::TableKeys, selected: usize) -> Self {
        let local = links.len() > MAX_EDGES || tables.len() > MAX_TABLES || links.iter().take(MAX_EDGES).map(|e| e.columns.len()).sum::<usize>() > 192;
        let mut ids = BTreeMap::new();
        let mut cards = Vec::<Card>::new();
        let mut wires = Vec::new();
        let mut id = |name: &str, cards: &mut Vec<Card>| {
            *ids.entry(name.to_owned()).or_insert_with(|| {
                let index = cards.len();
                let mut card = Card { table: name.to_owned(), keys: Vec::new(), top: 0., rank: 0 };
                if let Some(keys) = tables.get(name) {
                    for key in keys {
                        card.key(key, true, false, None);
                    }
                }
                cards.push(card);
                index
            })
        };
        if !local {
            for table in tables.keys() {
                id(table, &mut cards);
            }
        }
        // Begin with the selected link when the full database would be dense.
        let first = if local { selected } else { 0 };
        for n in 0..links.len() {
            let index = (first + n) % links.len();
            let link = &links[index];
            if local {
                let current = &links[selected];
                if link.child != current.child && link.child != current.parent && link.parent != current.child && link.parent != current.parent {
                    continue;
                }
                if cards.len() >= 24 || wires.len() >= 48 {
                    break;
                }
            }
            let from = id(&link.child, &mut cards);
            let to = id(&link.parent, &mut cards);
            for (a, b) in &link.columns {
                let from_key = cards[from].key(a, false, true, Some(index));
                let to_key = cards[to].key(b, false, false, Some(index));
                wires.push(Wire { from, to, from_key, to_key, link: index });
            }
        }
        let mut indegree = vec![0usize; cards.len()];
        let mut assigned = vec![false; cards.len()];
        for edge in &wires {
            if edge.from != edge.to {
                indegree[edge.to] += 1;
            }
        }
        for _ in 0..cards.len() {
            let Some(index) = (0..cards.len()).filter(|&i| !assigned[i]).min_by_key(|&i| indegree[i]) else { break };
            assigned[index] = true;
            for edge in wires.iter().filter(|e| e.from == index && !assigned[e.to]) {
                indegree[edge.to] = indegree[edge.to].saturating_sub(1);
                cards[edge.to].rank = cards[edge.to].rank.max(cards[index].rank + 1);
            }
        }
        let ranks = cards.iter().map(|c| c.rank + 1).max().unwrap_or(1);
        let mut heights = vec![0.; ranks];
        for card in &mut cards {
            card.top = heights[card.rank];
            heights[card.rank] += card.height() + 24.;
        }
        let max = heights.iter().copied().fold(0f32, f32::max);
        for card in &mut cards {
            card.top += TOP + ((max - heights[card.rank]) * 0.5).round();
        }
        Self { cards, wires, ranks, height: max + TOP, local }
    }
}

#[derive(Clone, Copy)]
struct Layout {
    left: f32,
    top: f32,
    card: f32,
    width: f32,
    height: f32,
}

impl Layout {
    fn fit(graph: &Graph, width: f32, height: f32) -> Self {
        let ranks = graph.ranks as f32;
        let available = width - 2. * PAD - 2. * olo_kit::widgets::SCROLL_BAR;
        let card = ((available - (ranks - 1.) * GAP) / ranks).floor().clamp(164., 275.);
        let used = card * ranks + (ranks - 1.) * GAP;
        let width = (used + PAD * 2.).max(available + PAD * 2.);
        let height = graph.height.max(height - 8.);
        Self { left: ((width - used) * 0.5).round(), top: ((height - graph.height) * 0.5).round(), card, width, height }
    }

    fn x(self, card: &Card) -> f32 {
        self.left + card.rank as f32 * (self.card + GAP)
    }
    fn y(self, card: &Card) -> f32 {
        card.top + self.top
    }
    fn port(self, card: &Card, row: usize) -> f32 {
        self.y(card) + HEADER + (row as f32 + 0.5) * ROW
    }

    fn hit(self, graph: &Graph, x: f32, y: f32, selected: usize) -> Option<usize> {
        let card = graph.cards.iter().find(|c| {
            let (left, top) = (self.x(c), self.y(c));
            (left..left + self.card).contains(&x) && (top..top + c.height()).contains(&y)
        })?;
        let offset = y - self.y(card) - HEADER;
        let links = if offset >= 0. { card.keys.get((offset / ROW) as usize).map(|k| k.links.as_slice()).unwrap_or_default() } else { &[] };
        if !links.is_empty() {
            let i = links.iter().position(|n| *n == selected).map_or(0, |pos| (pos + 1) % links.len());
            return Some(links[i]);
        }
        card.keys.iter().flat_map(|k| k.links.iter()).find(|&&i| i != selected).copied()
    }
}

fn line(g: &mut Painter, bounds: Bounds<Pixels>, a: (f32, f32), b: (f32, f32), ink: Hsla, weight: Pixels) {
    let start = point(bounds.left() + px(a.0.min(b.0)), bounds.top() + px(a.1.min(b.1)));
    let end = point(bounds.left() + px(a.0.max(b.0)) + weight, bounds.top() + px(a.1.max(b.1)) + weight);
    style::fill_rect(g, Bounds::from_corners(start, end), ink);
}

fn draw(g: &mut Painter, b: Bounds<Pixels>, layout: Layout, graph: &Graph, selected: usize) {
    let p = theme::palette();
    let accent = style::c(p.keyboard_navigation);
    let ink = style::c(p.document_text);
    let border = style::secondary_on(&p, p.document_background);
    let thin = style::hairline(g);
    for active in [false, true] {
        let color = if active { accent } else { border };
        let weight = if active { px(2.) } else { thin };
        for e in graph.wires.iter().filter(|e| (e.link == selected) == active) {
            let from = &graph.cards[e.from];
            let to = &graph.cards[e.to];
            let left = layout.x(from) + layout.card;
            let y1 = layout.port(from, e.from_key);
            let right = layout.x(to);
            let y2 = layout.port(to, e.to_key);
            let lane = (e.link % 5) as f32 * 5.;
            if from.rank + 1 == to.rank {
                let middle = left + 21. + lane;
                line(g, b, (left, y1), (middle, y1), color, weight);
                line(g, b, (middle, y1), (middle, y2), color, weight);
                line(g, b, (middle, y2), (right - 8., y2), color, weight);
            } else {
                let top = 3. + lane;
                let exit = left + 8. + lane * 0.2;
                let entry = right - 12. - lane * 0.1;
                line(g, b, (left, y1), (exit, y1), color, weight);
                line(g, b, (exit, y1), (exit, top), color, weight);
                line(g, b, (exit, top), (entry, top), color, weight);
                line(g, b, (entry, top), (entry, y2), color, weight);
                line(g, b, (entry, y2), (right - 8., y2), color, weight);
            }
            for i in 0..7 {
                let x = right - 8. + i as f32;
                let radius = (6 - i) as f32 * 0.72;
                line(g, b, (x, y2 - radius), (x, y2 + radius), color, px(1.));
            }
        }
    }
    for card in &graph.cards {
        let x = b.left() + px(layout.x(card));
        let top = b.top() + px(layout.y(card));
        let right = x + px(layout.card);
        let outer = Bounds::from_corners(point(x, top), point(right, top + px(card.height())));
        let selected_card = card.keys.iter().any(|k| k.links.contains(&selected));
        let header = Bounds::from_corners(point(x, top), point(right, top + px(HEADER)));
        style::fill_rect(g, outer, style::c(p.document_background));
        style::fill_rect(g, header, style::c(if selected_card { p.list_selected_background } else { p.panel_background }));
        let title = if selected_card { p.list_selected_item_text } else { p.panel_text };
        style::label_fit(
            g,
            x + px(9.),
            top + px(HEADER / 2.),
            style::Align::Left,
            style::one_line(&card.table).into_owned(),
            style::PLAIN_SIZE,
            style::ui_font(FontWeight::BOLD),
            style::c(title),
            px(layout.card - 18.),
        );
        for (i, key) in card.keys.iter().enumerate() {
            let y = b.top() + px(layout.port(card, i));
            let label = match (key.primary, key.foreign) {
                (true, true) => "PK/FK",
                (true, false) => "PK",
                (false, true) => "FK",
                _ => "UQ",
            };
            let on = key.links.contains(&selected);
            style::label(g, x + px(9.), y, style::Align::Left, label, style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL), style::secondary_on(&p, p.document_background));
            style::label_fit(
                g,
                x + px(51.),
                y,
                style::Align::Left,
                style::one_line(&key.name).into_owned(),
                style::PLAIN_SIZE,
                style::ui_font(if on { FontWeight::BOLD } else { FontWeight::NORMAL }),
                ink,
                px(layout.card - 58.),
            );
        }
        style::frame_rect(g, outer, if selected_card { accent } else { border });
    }
}

pub(super) fn panel(d: &Diagram, width: f32, height: f32, cx: &Cx<Workspace>) -> Element {
    let selected = d.selection.selected_row().unwrap_or(0);
    let graph = d.graph.clone();
    let layout = Layout::fit(&graph, width, height);
    let origin = Rc::new(Cell::new(point(px(0.), px(0.))));
    let corner = origin.clone();
    let drawing = canvas(move |g, b| {
        corner.set(b.origin);
        draw(g, b, layout, &graph, selected);
    })
    .size_full();
    let area = div().w(px(layout.width)).h(px(layout.height)).flex_shrink_0().child(drawing).on_mouse_down(
        MouseButton::Left,
        cx.listener(move |v, e: &MouseDownEvent, cx| {
            let Some(d) = &mut v.tools.diagram else { return };
            let at = e.position - origin.get();
            if let Some(i) = layout.hit(&d.graph, f32::from(at.x), f32::from(at.y), selected) {
                d.selection.select_row(i);
                d.selection.reveal(cx, i);
                d.selection.focus(cx);
                d.select(cx);
            }
        }),
    );
    div()
        .h(px(height))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .child(ScrollView::new(&d.scroll).horizontal(layout.width > width - 2. * olo_kit::widgets::SCROLL_BAR + 0.5).auto_hide(true).background(theme::palette().document_background).child(area))
}
