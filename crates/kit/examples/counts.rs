//! Every place the kit draws a count, in one window, so their discs can
//! be compared: beside a name, in a tab view, in a segmented control, in
//! a menu field and on an icon's corner. Under them the lock button,
//! beside regular buttons and beside small ones. To picture in every look
//! and at every scale.

use olo_kit::{
    Cx, Element, FontWeight, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions, canvas, div, icons, metrics as m, px, style, theme,
    widgets::{Button, MenuField, Segment, SegmentedControl, StringView, TabView, WARNING_AMBER, heading, lock_button, separator, small_lock_button},
};

/// The counts shown: a figure that stands left of its advance's middle,
/// one that stands right of it, a round one, two figures, and the most a
/// count says.
const COUNTS: [(&str, &str); 5] = [("Status", "1"), ("Vault", "7"), ("Activity", "9"), ("Agent Pins", "12"), ("Providers", "99+")];

struct Counts {
    tab: usize,
    segment: usize,
}

#[derive(Clone)]
enum Msg {
    Tab(usize),
    Segment(usize),
}

/// A name with its count after it, as a row of a list has them.
fn named(name: &'static str, figures: &'static str) -> Element {
    let font = style::ui_font(FontWeight::NORMAL);
    let wide = f32::from(style::text_width(name, style::PLAIN_SIZE, font.clone())).ceil() + m::TIGHT + style::count_width(figures);
    canvas(move |g, b| {
        let p = theme::palette();
        let at = style::label(g, b.left(), b.center().y, style::Align::Left, name, style::PLAIN_SIZE, font.clone(), style::c(p.panel_text));
        let caps = style::baseline_at(g, b.center().y, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0);
        style::count(g, at.right() + px(m::TIGHT), caps, figures, style::c(WARNING_AMBER), style::ink_on(WARNING_AMBER), (b.top(), b.bottom()));
    })
    .paint_key(style::key(("named-count", name, figures)))
    .w(px(wide))
    .h(px(m::CONTROL_HEIGHT))
    .flex_shrink_0()
    .into_element()
}

/// An icon with a count on its corner, as Deskbar's tray has them.
fn cornered(icon: &'static str, figures: &'static str) -> Element {
    canvas(move |g, b| {
        let p = theme::palette();
        let at = style::snap_centred(g, b.center(), 16.0, 16.0);
        icons::paint_grey(g, at, icon);
        style::corner_count(g, at.right() + px(3.0), at.top() - px(1.5), figures, style::c(p.notice), style::ink_on(p.notice), style::c(p.panel_background));
    })
    .paint_key(style::key(("corner-count", icon, figures)))
    .w(px(36.0))
    .h(px(m::CONTROL_HEIGHT))
    .flex_shrink_0()
    .into_element()
}

impl View for Counts {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Tab(i) => self.tab = i,
            Msg::Segment(i) => self.segment = i,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let row = |label: &'static str, what: Element| div().flex().items_center().gap(px(m::SPACING)).child(div().w(px(120.0)).flex_shrink_0().child(StringView::new(label).dim(true))).child(what);
        let amber = |n: &str| Some((n.to_owned().into(), WARNING_AMBER));
        let tabs = TabView::new("tabs", COUNTS.map(|(name, _)| name.into()).to_vec(), self.tab)
            .badges(COUNTS.map(|(_, n)| amber(n)).to_vec())
            .on_select(cx.msg_with(|i: &usize| Msg::Tab(*i)))
            .child(StringView::new(COUNTS[self.tab].0));
        let segments = SegmentedControl::new("segments", [Segment::new("Messages").count(1), Segment::new("Calls").count(7), Segment::new("Voicemail").count(12)], self.segment)
            .on_choose(cx.msg_with(|i: &usize| Msg::Segment(*i)));
        let field = MenuField::new("project", vec!["olo".into(), "notes".into()], 0).width(160.0).mark("9", WARNING_AMBER, "9 requests in other projects");
        let locks = div()
            .flex()
            .items_center()
            .gap(px(m::SPACING))
            .child(lock_button("lock", true).agent_value("Button", "Unlock Terminal…", "Locked"))
            .child(lock_button("unlock", false).agent_value("Button", "Lock Terminal", "Unlocked"))
            .child(div().flex().gap(px(m::TIGHT)).child(Button::new("Settings").menu()).child(Button::new("Actions").menu()));
        let small_locks = div()
            .flex()
            .items_center()
            .gap(px(m::TIGHT))
            .child(small_lock_button("small-lock", true).agent_value("Button", "Unlock Terminal…", "Locked"))
            .child(small_lock_button("small-unlock", false).agent_value("Button", "Lock Terminal", "Unlocked"))
            .child(Button::new("Agent").menu().small().beside(style::PLAIN_SIZE));
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .child(heading("Counts"))
            .child(row("Beside a name", div().flex().gap(px(m::WINDOW_INSET)).children(COUNTS.map(|(name, n)| named(name, n))).into_element()))
            .child(row("In a segment", segments.into_element()))
            .child(row("In a menu field", field.into_element()))
            .child(row(
                "On an icon",
                div().flex().children([("logs", "1"), ("todo", "7"), ("software-update", "9"), ("agent-armada", "12"), ("logs", "99+")].map(|(icon, n)| cornered(icon, n))).into_element(),
            ))
            .child(div().h(px(84.0)).flex_shrink_0().child(tabs))
            .child(separator())
            .child(heading("Lock button"))
            .child(row("Beside buttons", locks.into_element()))
            .child(row("Beside small ones", small_locks.into_element()))
    }
}

fn main() {
    olo_kit::run("olo.counts-example", |_| {
        olo_kit::open_window(WindowOptions::new("Counts", 620.0, 406.0), |_| Counts { tab: 0, segment: 0 });
    });
}
