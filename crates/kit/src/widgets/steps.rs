//! A job that takes a few steps, some the person's and some not: a line of
//! its steps under the window's menu bar ([`Steps`]), a header that says
//! how it stands now and what comes next ([`StatusHeader`]), and rows for
//! what has been done so far ([`step_row`]). OTalk's Ask for a Change has
//! them: the person describes a change, Claude Code writes a draft and the
//! person reviews it.
//!
//! BeOS said how a task stood in one place: Tracker's status window named
//! what it was doing, how far it was and how to stop it. The header is that
//! place here, so a window with one needs no status line of its own.
//! Every mark has its own shape, so a line of steps reads without color.

use olo_interface::{Bounds, Element, FontWeight, IntoElement, Painter, ParentElement as _, Pixels, Point, SharedString, Styled as _, agent, canvas, div, point, px, size};
use olo_kit_base::metrics as m;

use super::{
    alert::ALERT_ICON,
    light::{self, LIGHT, Light, paint_check, paint_turning},
    views::StringView,
};
use crate::{icons, style, theme, tr};

/// How a step stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepState {
    /// Finished: a check in the secondary ink. It asks for nothing, so it is
    /// quieter than the step under way, and green stays with the lights.
    Done,
    /// The person's turn: a dot in the neutral slate.
    Yours,
    /// Somebody else is at it: the kit's turning ring.
    Working,
    /// It waits for the person's answer: the waiting light.
    Asking,
    /// It ended before it was finished: the down light.
    Stopped,
    /// Not begun: a gray ring.
    Later,
}

impl StepState {
    /// Its mark in a word, for agents.
    fn word(self) -> &'static str {
        match self {
            StepState::Done => tr!("Done"),
            StepState::Yours => tr!("Your turn"),
            StepState::Working => tr!("Working"),
            StepState::Asking => tr!("Waiting for you"),
            StepState::Stopped => tr!("Stopped"),
            StepState::Later => tr!("To do"),
        }
    }
}

/// How far across a finished step's check is, and its line. It is a point
/// wider than a light, because it is drawn and not filled.
const CHECK: f32 = 9.0;
const CHECK_LINE: f32 = 1.5;

fn paint_mark(g: &mut Painter, center: Point<Pixels>, state: StepState) {
    let p = theme::palette();
    match state {
        StepState::Done => paint_check(g, center, CHECK, CHECK_LINE, style::secondary_text(&p)),
        StepState::Yours => style::dot(g, center, LIGHT, style::neutral_bar(&p)),
        StepState::Working => paint_turning(g, center, m::MARK_SIZE),
        StepState::Asking => light::paint(g, center, LIGHT, Light::Waiting),
        StepState::Stopped => light::paint(g, center, LIGHT, Light::Down),
        StepState::Later => style::ring(g, center, LIGHT, Light::Off.color(&p)),
    }
}

/// A step's mark alone, in a box `metrics::MARK_SIZE` square. Only the
/// turning ring is drawn again while it shows, and it alone.
pub fn step_mark(state: StepState) -> Element {
    canvas(move |g, b| paint_mark(g, b.center(), state)).paint_key(style::key(("step-mark", state))).w(px(m::MARK_SIZE)).h(px(m::MARK_SIZE)).flex_shrink_0()
}

/// What agents read over the whole of a step: its name and how it stands.
fn step_node(name: &SharedString, value: String) -> Element {
    let key = style::key(("step-node", name, &value));
    let (name, value) = (name.clone(), SharedString::from(value));
    canvas(move |g, b| {
        g.agent(agent::Node { role: "Status", name: Some(name.clone()), value: Some(value.clone()), bounds: b, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .absolute()
    .inset_0()
}

/// One step in a list of what has been done: its mark, what it was and,
/// at the right in the secondary ink, when. `metrics::LIST_ROW` tall.
/// Agents read it as one "Status".
pub fn step_row(state: StepState, said: impl Into<SharedString>, when: impl Into<SharedString>) -> Element {
    let (said, when): (SharedString, SharedString) = (crate::words::of(said), when.into());
    let value = if when.is_empty() { state.word().to_owned() } else { format!("{} · {when}", state.word()) };
    let node = step_node(&said, value);
    div()
        .relative()
        .w_full()
        .h(px(m::LIST_ROW))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(m::MARK_GAP))
        .child(node)
        .child(step_mark(state))
        .child(div().flex_1().min_w_0().child(StringView::new(said).cut_words(true).height(m::LIST_ROW).unlabelled()))
        .child(StringView::new(when).size(style::DETAIL_SIZE).dim(true).beside(style::PLAIN_SIZE).height(m::LIST_ROW).unlabelled())
}

/// How tall a line of steps is, with the rule under it: as the menu bar
/// over it, so the two read as one head of the window.
pub const STEPS_HEIGHT: f32 = m::MENU_BAR_HEIGHT;

/// What stands between two steps.
const ON: &str = "›";

/// A job's steps on one line, the one it is at in bold, in a band as wide
/// as the window with a rule under it, as a tool bar has. Where they don't
/// all fit, in a narrow window or in a language with longer words, only
/// the step the job is at shows, with "Step 2 of 3" at the right. No
/// step's words are cut to make room for another's.
pub struct Steps {
    steps: Vec<(SharedString, StepState)>,
    now: usize,
    room: f32,
}

impl Steps {
    /// `now` is the step the job is at. `room` is the band's width.
    pub fn new<T: Into<SharedString>>(steps: impl IntoIterator<Item = (T, StepState)>, now: usize, room: f32) -> Steps {
        let steps: Vec<_> = steps.into_iter().map(|(name, state)| (crate::words::of(name), state)).collect();
        Steps { now: now.min(steps.len().saturating_sub(1)), steps, room }
    }

    /// How wide the band is with every step on it.
    fn whole(&self) -> f32 {
        let wide = |text: &SharedString, bold: bool| {
            let weight = if bold { FontWeight::BOLD } else { FontWeight::NORMAL };
            style::rounded_label_width(f32::from(style::text_width(text.clone(), style::PLAIN_SIZE, style::ui_font(weight))))
        };
        let between = wide(&SharedString::from(ON), false) + 2.0 * m::TIGHT;
        let steps: f32 = self.steps.iter().enumerate().map(|(i, (name, _))| m::MARK_SIZE + m::MARK_GAP + wide(name, i == self.now)).sum();
        2.0 * m::WINDOW_INSET + steps + between * self.steps.len().saturating_sub(1) as f32
    }
}

impl IntoElement for Steps {
    fn into_element(self) -> Element {
        let ground = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline_above(g, b.left(), b.right(), b.bottom(), style::shade(&p, p.panel_background, 1.3));
            // The steps stand where their own widths put them, not on a
            // column of what is below them.
            crate::review::own_grid(g, b);
        })
        .paint_key(style::key("steps"))
        .absolute()
        .inset_0();
        let band = div().relative().w_full().h(px(STEPS_HEIGHT)).flex_shrink_0().flex().items_center().px(px(m::WINDOW_INSET)).child(ground);
        let step = |name: &SharedString, state: StepState, value: String| div().relative().h_full().flex().items_center().gap(px(m::MARK_GAP)).child(step_node(name, value)).child(step_mark(state));
        let words = |name: SharedString| StringView::new(name).height(STEPS_HEIGHT).unlabelled();
        if self.whole() > self.room {
            let count = self.steps.len();
            let Some((name, state)) = self.steps.into_iter().nth(self.now) else { return band };
            let at = tr!("Step {} of {}", self.now + 1, count);
            let value = format!("{} · {at}", state.word());
            return band
                .gap(px(m::SPACING))
                .child(step(&name, state, value).flex_1().min_w_0().child(div().flex_1().min_w_0().child(words(name).bold(true).cut_words(true))))
                .child(words(at.into()).size(style::DETAIL_SIZE).dim(true).beside(style::PLAIN_SIZE));
        }
        let now = self.now;
        band.children(self.steps.into_iter().enumerate().flat_map(|(i, (name, state))| {
            let on = (i > 0).then(|| div().h_full().px(px(m::TIGHT)).child(words(ON.into()).dim(true)));
            on.into_iter().chain([step(&name, state, state.word().to_owned()).child(words(name).bold(i == now))])
        }))
    }
}

/// The top of a job's page: an icon, a bold title that says how the job
/// stands, and a sentence that says what comes next or what the person can
/// do. Both wrap, and the header is as tall as its words. The icon's
/// picture starts level with the title's capitals however many lines there
/// are, as an alert's does. Give it the "warning" icon where the job
/// stopped, and the page reads as an alert.
///
/// Agents read all of it as one "Status": the title is its name and the
/// sentence its value.
pub struct StatusHeader {
    icon: SharedString,
    title: SharedString,
    said: SharedString,
}

impl StatusHeader {
    pub fn new(icon: impl Into<SharedString>, title: impl Into<SharedString>, said: impl Into<SharedString>) -> StatusHeader {
        StatusHeader { icon: icon.into(), title: crate::words::of(title), said: crate::words::of(said) }
    }
}

impl IntoElement for StatusHeader {
    fn into_element(self) -> Element {
        let icon = self.icon.clone();
        let picture = canvas(move |g, b| {
            // The title is a paragraph, so its first line has a paragraph's
            // baseline.
            let baseline = style::paragraph_baseline(g, b.top(), style::PLAIN_SIZE * style::LINE_HEIGHT, style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD));
            let capitals = baseline - px(style::PLAIN_SIZE * style::CAP_HEIGHT);
            let s = g.scale_factor();
            let Some(rows) = icons::paint_headroom(g, &icon, (ALERT_ICON * s).round() as u32) else { return };
            let top = style::snap_coord(g, capitals - px(rows as f32 / s));
            icons::paint(g, Bounds { origin: point(b.left(), top), size: size(px(ALERT_ICON), px(ALERT_ICON)) }, &icon);
        })
        .paint_key(style::key(("status-icon", &self.icon)))
        .w(px(ALERT_ICON))
        .h(px(ALERT_ICON))
        .flex_shrink_0();
        let node = step_node(&self.title, self.said.to_string());
        let words = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(TITLE_GAP))
            .child(StringView::new(self.title).bold(true).wrap(true).unlabelled())
            .child(StringView::new(self.said).wrap(true).unlabelled());
        div().relative().w_full().flex_shrink_0().flex().items_start().gap(px(m::SPACING)).child(node).child(picture).child(words)
    }
}

/// Between a header's title and its sentence. With it, one line of each is
/// as tall as the icon beside them.
const TITLE_GAP: f32 = 2.0;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::{Lint, drawn, nodes, until_drawn};
    use olo_interface::{Cx, View};

    struct Job;
    impl View for Job {
        type Message = ();
        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let steps = [("Describe the change", StepState::Done), ("Claude Code writes a draft", StepState::Working), ("Review the draft", StepState::Later)];
            let header = StatusHeader::new("warning", "Claude Code stopped without a draft", "Read its last message below. You can answer it there or ask again.");
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(Steps::new(steps, 1, f32::from(cx.viewport_size().width)))
                .child(div().p(px(m::WINDOW_INSET)).child(header))
                .child(div().px(px(m::WINDOW_INSET)).child(step_row(StepState::Done, "Checked the draft", "6:05 PM")))
        }
    }

    /// A narrow window still says which step the job is at, in whole words,
    /// and a wide one says all of them. What an agent reads of each step is
    /// its name and how it stands.
    #[test]
    fn a_narrow_window_says_only_the_step_the_job_is_at() {
        let _lint = Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Job", 640., 200.), |_| Job);
        for (width, steps) in [
            (640., &[("Describe the change", "Done"), ("Claude Code writes a draft", "Working"), ("Review the draft", "To do")][..]),
            (400., &[("Claude Code writes a draft", "Working · Step 2 of 3")][..]),
        ] {
            drawn(&window, move |cx| cx.resize_window(size(px(width), px(200.))));
            until_drawn(&window, "the window's width", move |_, cx| cx.viewport_size().width == px(width) && !cx.resize_pending() && !cx.commit_held());
            let all = nodes(&window);
            let band: Vec<_> = all.iter().filter(|n| n.role == "Status" && n.y < STEPS_HEIGHT).collect();
            let said: Vec<_> = band.iter().map(|n| (n.name.as_deref().unwrap_or_default(), n.value.as_deref().unwrap_or_default())).collect();
            assert_eq!(said, steps, "at {width}");
            assert!(band.iter().all(|n| n.x >= m::WINDOW_INSET && n.x + n.width <= width - m::WINDOW_INSET), "at {width}: {band:?}");
            // The header and a row below it each read as one thing too.
            for (name, value) in [("Claude Code stopped without a draft", "Read its last message below. You can answer it there or ask again."), ("Checked the draft", "Done · 6:05 PM")] {
                let found: Vec<_> = all.iter().filter(|n| n.name.as_deref() == Some(name)).collect();
                assert_eq!(found.iter().map(|n| n.value.as_deref()).collect::<Vec<_>>(), [Some(value)], "“{name}” at {width}");
            }
        }
        window.close();
    }
}
