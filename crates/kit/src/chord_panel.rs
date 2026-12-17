//! The desktop and local menu shortcuts use the same hint panel.

use crate::{
    Cx, Element, FontWeight, LayerKeyboard, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, canvas, div, metrics as m, px,
    style::{self, c},
    theme,
};
use olo_protocol::ChordInfo;

/// The panel.
pub struct Panel {
    info: ChordInfo,
    disabled: Vec<bool>,
    columns: Vec<Column>,
    width: f32,
}

/// The least and the most a panel is wide: a short group isn't a strip,
/// and a long title is cut short before the panel is a banner.
const WIDTH_LEAST: f32 = 220.0;
const WIDTH_MOST: f32 = 420.0;
const PAD: f32 = 14.0;
/// Above the heading and under the foot: less than at the sides, whose
/// words start at the pad itself (the heading's and the foot's sit
/// inside their rows), so the room round the words is the same all
/// round.
const PAD_V: f32 = 10.0;
const HEAD: f32 = 24.0;
const ROW: f32 = m::CONTROL_HEIGHT;
/// A key's cap: as the kit's key hints' (a check box's row), and the
/// room between it and what its key does.
const CAP: f32 = m::MARK_ROW;
const CAP_GAP: f32 = 8.0;
const FOOT: f32 = 24.0;
/// How far the heading's rule is from the rows, and the foot's: the
/// same above the first cap as under the last.
const RULE: f32 = 5.0;
/// The room round the panel for its shadow, and how far it stands off
/// the display's foot.
const SHADOW: f32 = 8.0;
const LIFT: i32 = 56;
const FOOT_SAYS: &str = "Esc cancels";
/// The room a checked row keeps at its right for its mark.
const CHECK: f32 = 18.0;

/// What app_server said of a group or a shortcut (their names are the
/// protocol's, in English, and come over the socket as text) in the
/// person's language.
fn said(text: &str) -> crate::SharedString {
    crate::words::lookup(text).map_or_else(|| text.to_owned().into(), Into::into)
}

fn height(options: usize) -> f32 {
    2.0 * PAD_V + HEAD + options as f32 * ROW + FOOT
}

#[derive(Clone, Copy)]
struct Column {
    count: usize,
    cap: f32,
    width: f32,
}

const MAX_ROWS: usize = 14;
const GUTTER: f32 = 2.0 * CAP_GAP;

impl Panel {
    pub fn new(info: ChordInfo) -> Self {
        let (plain, bold) = (style::ui_font(FontWeight::NORMAL), style::ui_font(FontWeight::BOLD));
        let w = |t: crate::SharedString, size: f32, font: &crate::Font| f32::from(style::text_width(t, size, font.clone()));
        let n = info.options.len();
        let cols = n.div_ceil(MAX_ROWS).max(1);
        let mut columns = Vec::with_capacity(cols);
        let mut rest = info.options.as_slice();
        let mut rows = (cols - 1) as f32 * GUTTER;
        for i in 0..cols {
            let count = n / cols + usize::from(i < n % cols);
            let (items, tail) = rest.split_at(count);
            rest = tail;
            let cap = items.iter().map(|o| w(o.label.clone().into(), style::SMALL_SIZE, &bold) + 2.0 * m::TEXT_INSET).fold(CAP, f32::max);
            let cap = (cap / 2.0).ceil() * 2.0;
            let text = items.iter().map(|o| w(said(&o.title), style::PLAIN_SIZE, &plain) + if o.current { CHECK } else { 0.0 }).fold(0.0, f32::max);
            let width = (cap + CAP_GAP + text).ceil().min(WIDTH_MOST - 2.0 * PAD);
            columns.push(Column { count, cap, width });
            rows += width;
        }
        let head = info.name.as_ref().map_or(0.0, |n| w(said(n), style::PLAIN_SIZE, &bold) + 2.0 * m::SPACING) + style::key_combo_width(&info.label);
        let foot = w(crate::words::tr(FOOT_SAYS).into(), style::DETAIL_SIZE, &plain);
        let wide = rows.max(head).max(foot) + 2.0 * PAD;
        let wide = if cols == 1 { wide.clamp(WIDTH_LEAST, WIDTH_MOST) } else { wide };
        let width = (wide / 2.0).ceil() * 2.0;
        if cols == 1 {
            columns[0].width = width - 2.0 * PAD;
        }
        Self { info, width, columns, disabled: Vec::new() }
    }

    pub(crate) fn disabled(mut self, rows: impl Iterator<Item = bool>) -> Self {
        self.disabled = rows.collect();
        self
    }

    fn size(&self) -> (f32, f32) {
        (self.width + 2.0 * SHADOW, height(self.columns[0].count) + 2.0 * SHADOW)
    }

    pub(crate) fn inline(&self, room: crate::Size<crate::Pixels>, top: f32) -> Option<Element> {
        let (w, h) = self.size();
        let top = top.max(m::WINDOW_INSET);
        let left = (f32::from(room.width) - w) / 2.0;
        if left < m::WINDOW_INSET || top + h + m::WINDOW_INSET > f32::from(room.height) {
            return None;
        }
        Some(div().absolute().top(px(top)).left(px(left.floor())).w(px(w)).h(px(h)).child(self.element()))
    }

    pub(crate) fn options(&self, output: Option<String>) -> WindowOptions {
        let (w, h) = self.size();
        WindowOptions::new("Shortcuts".to_owned(), w, h).no_panel().layer("chord", crate::LayerShellLayer::Overlay, (false, true, false, false)).layer_options(move |l| {
            l.output = output;
            l.margin = (0, 0, LIFT, 0);
            l.keyboard = LayerKeyboard::None;
        })
    }

    pub fn open(self, output: Option<String>) -> WindowHandle<Panel> {
        let output = output.filter(|o| crate::display_names().iter().any(|d| d.as_deref() == Some(o.as_str())));
        crate::open_window(self.options(output), move |_| self)
    }

    fn element(&self) -> Element {
        let name: String = self.info.name.clone().unwrap_or_default();
        let first = self.info.label.clone();
        let rows = self.columns[0].count;
        // (As a menu's separator: a line cut into the ground.)
        fn etched(g: &mut crate::Painter, b: crate::Bounds<crate::Pixels>, y: crate::Pixels) {
            let p = theme::palette();
            style::rule(g, b.left(), b.right(), y, style::Rule::Etched, style::shade(&p, p.panel_background, 1.16), &p);
        }
        let heading = canvas(move |g, b| {
            let p = theme::palette();
            // (As far over its rule as the first cap is under it.)
            let y = b.top() + px(HEAD / 2.0 - 4.0);
            let keys_w = style::key_combo_width(&first);
            if !name.is_empty() {
                let said = said(&name);
                let r =
                    style::label_fit(g, b.left(), y, style::Align::Left, said.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), c(p.panel_text), b.size.width - px(keys_w + m::SPACING));
                g.agent(crate::agent::Node { role: "Heading", name: Some(said), bounds: r, enabled: true, ..Default::default() });
            }
            // The chord that began it, at the right as a menu's keys are.
            let r = style::key_combo(g, crate::point(b.right(), y), &first, style::secondary_text(&p));
            g.agent(crate::agent::Node::label(first.clone(), r));
            etched(g, b, b.bottom() - px(RULE));
        })
        .paint_key(style::key((&self.info.name, &self.info.label)))
        .w_full()
        .h(px(HEAD))
        .flex_shrink_0();
        // Each second key on a cap (as the kit's key hints draw theirs),
        // the caps one column, as wide as the widest, so what they do
        // reads down one edge.
        let options: Vec<_> = self.info.options.iter().enumerate().map(|(i, o)| {
            let dim = o.current || self.disabled.get(i).copied().unwrap_or(false);
            (crate::SharedString::from(o.label.clone()), said(&o.title), o.current, dim)
        }).collect();
        let bold = style::ui_font(FontWeight::BOLD);
        let columns = self.columns.clone();
        let key = style::key((&options, self.width.to_bits()));
        let list = canvas(move |g, b| {
            let p = theme::palette();
            let plain = style::ui_font(FontWeight::NORMAL);
            let mut left = b.left();
            let mut options = options.iter();
            for col in &columns {
                let cap_w = col.cap;
                for (i, (key, title, current, dim)) in options.by_ref().take(col.count).enumerate() {
                    // (What's so already steps back, as its menu's item is
                    // checked and dimmed: the workspace the window is on.)
                    let (ink, cap_ink) = if *dim { (style::disabled_text(&p), style::disabled_text(&p)) } else { (c(p.panel_text), c(p.control_text)) };
                    let cy = b.top() + px(i as f32 * ROW + ROW / 2.0);
                    let baseline = style::baseline_at(g, cy, style::PLAIN_SIZE);
                    let cap = style::snap(g, crate::Bounds::new(crate::point(left, cy - px(CAP / 2.0)), crate::size(px(cap_w), px(CAP))));
                    style::fill_rect(g, cap, c(p.control_background));
                    style::raised(g, cap, &p);
                    // (In the middle of its cap, not on the words' baseline:
                    // smaller than they are, it sat low in the cap.)
                    style::label(g, cap.center().x, cap.center().y, style::Align::Center, key.clone(), style::SMALL_SIZE, bold.clone(), cap_ink);
                    let r = style::label_on_baseline_fit(
                        g,
                        left + px(cap_w + CAP_GAP),
                        baseline,
                        style::Align::Left,
                        title.clone(),
                        style::PLAIN_SIZE,
                        plain.clone(),
                        ink,
                        px(col.width) - px(cap_w + CAP_GAP + if *current { CHECK } else { 0.0 }),
                    );
                    // (And is checked, as the menu's is: stepped back alone
                    // read as something that can't be done.)
                    if *current {
                        let mark = style::snap(g, crate::Bounds::new(crate::point(left + px(col.width - 10.0), cy - px(4.5)), crate::size(px(9.0), px(9.0))));
                        style::check_mark(g, mark, ink);
                    }
                    let row = crate::Bounds::from_corners(crate::point(cap.left(), cap.top().min(r.top())), crate::point(r.right(), cap.bottom().max(r.bottom())));
                    g.agent(crate::agent::Node { enabled: !*dim, ..crate::agent::Node::label(format!("{key}: {title}"), row) });
                }
                left += px(col.width + GUTTER);
            }
        })
        .paint_key(key)
        .w_full()
        .h(px(rows as f32 * ROW))
        .flex_shrink_0();
        // The way out, under a rule as far from the last cap as the
        // heading's is from the first.
        let foot = canvas(move |g, b| {
            let p = theme::palette();
            etched(g, b, b.top() + px(RULE));
            let said = crate::words::tr(FOOT_SAYS);
            let r = style::label(g, b.left(), b.top() + px(RULE + 12.0), style::Align::Left, said, style::DETAIL_SIZE, style::ui_font(FontWeight::NORMAL), style::secondary_text(&p));
            g.agent(crate::agent::Node::label(said, r));
        })
        .paint_key(0)
        .w_full()
        .h(px(FOOT))
        .flex_shrink_0();
        let panel = canvas(move |g, b| {
            let p = theme::palette();
            let panel = style::snap(g, style::inset(g, b, SHADOW));
            style::soft_shadow(g, panel, &p);
            style::fill_rect(g, panel, c(p.panel_background));
            style::frame_rect(g, panel, style::tint(p.panel_background, 1.6));
            style::raised(g, style::inset(g, panel, 1.0), &p);
        })
        .paint_key(style::key((rows, self.width.to_bits())))
        .absolute()
        .inset_0();
        div().size_full().relative().child(panel).child(div().absolute().inset_0().px(px(SHADOW + PAD)).py(px(SHADOW + PAD_V)).flex().flex_col().child(heading).child(list).child(foot))
    }
}

impl View for Panel {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (w, h) = self.size();
        if cx.display_bounds().is_some_and(|b| b.size.width < px(w) || b.size.height < px(h + LIFT as f32)) {
            return div();
        }
        self.element()
    }
}
