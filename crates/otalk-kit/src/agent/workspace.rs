//! New App in one window, with Claude Code on one side and the app that it
//! makes on the other. A narrow window shows one side at a time.

use std::{cell::Cell, rc::Rc, time::Duration};

use olo_kit::{
    Bounds, ClickEvent, Cx, Element, InteractiveElement as _, ParentElement as _, Pixels, ScrollHandle, Styled as _, View, div, en, metrics as m, px, size, style, tr,
    widgets::{Button, Segment, SegmentedControl, SidePane, StepState, StringView, side_divider_within, step_mark},
};

use super::{Job, Limit, Notice, Pressed, Progress, Reason, Request, Session, State, memory::Files, pressed, rex_label, terminal::Message};
use crate::working::{self, Act};

const BOTH: f32 = 724.;
const MIN_TERMINAL: f32 = 400.;
const MIN_DETAIL: f32 = 280.;
const GUTTER: f32 = 20.;
const DEFAULT_SHARE: f32 = 0.58;
/// A window lower than this has one line for a sentence.
const LOW: f32 = 420.;

struct Layout {
    width: Cell<f32>,
    /// None until the person’s choice is read.
    share: Cell<Option<f32>>,
    resized: Cell<u64>,
    detail: Cell<bool>,
    split: SidePane,
    files: Files,
}

impl Layout {
    fn new(width: f32, files: Files) -> Rc<Self> {
        Rc::new(Self { width: Cell::new(width), share: Cell::new(None), resized: Cell::new(0), detail: Cell::new(false), split: SidePane::new(460., MIN_TERMINAL), files })
    }

    fn widths(&self, window: f32) -> (f32, f32) {
        let total = (window - 2. * m::SPACING).max(1.);
        if window < BOTH {
            return (total, total);
        }
        let space = total - GUTTER;
        let max = (space - MIN_DETAIL).max(MIN_TERMINAL);
        let share = self.share.get().unwrap_or(DEFAULT_SHARE);
        let left = if self.split.dragging() { self.split.width() } else { space * share }.round().clamp(MIN_TERMINAL, max);
        (left, space - left)
    }
}

/// What New App knows about its draft.
pub struct Draft<'a> {
    /// The name of the app, and what the person asked for.
    pub app: &'a str,
    pub words: &'a str,
    /// Whether a checked app is there to review. None until that is known.
    pub sent: Option<bool>,
}

/// One side of the window.
pub struct Side {
    /// The row over it, as tall as a button.
    pub top: Element,
    /// How it stands. None where the rest says that.
    pub said: Option<String>,
    pub body: Element,
}

impl Side {
    /// The sentence has the same room whether or not it needs all of it, so
    /// what is under it stays where it is.
    fn head<V: View>(top: Element, said: Option<String>, cx: &Cx<V>) -> Element {
        let lines = if f32::from(cx.viewport_size().height) < LOW { 1 } else { 2 };
        let room = (lines as f32 * style::PLAIN_SIZE * style::LINE_HEIGHT).ceil();
        let said = said.map(|said| div().w_full().h(px(room)).child(StringView::new(said).lines(lines)));
        div().w_full().flex().flex_col().flex_shrink_0().child(top).children(said)
    }

    /// The only side there is to see.
    pub fn alone<V: View>(self, cx: &Cx<V>) -> Element {
        let head = Self::head(self.top, self.said, cx);
        div().flex().flex_col().flex_1().min_h_0().min_w_0().gap(px(m::TIGHT)).child(head).child(self.body)
    }
}

/// Its terminal is in this window.
fn here(state: &State) -> bool {
    state.tab && !state.elsewhere && state.progress != Progress::Stopped(Reason::Lost)
}

fn asks(state: &State) -> bool {
    here(state) && matches!(state.progress, Progress::Asking { .. } | Progress::SigningIn)
}

/// How the draft stands. Claude Code’s screen says only that it is done, and
/// New App knows whether a checked app came of it. None until both are known.
fn stands(state: &State, sent: Option<bool>) -> Option<State> {
    let over = matches!(state.progress, Progress::Stopped(Reason::NoDraft | Reason::Exited));
    match sent {
        Some(true) if over || state.progress == Progress::Saved => Some(State { progress: Progress::Drafted, ..state.clone() }),
        None if over => None,
        _ => Some(state.clone()),
    }
}

/// What the person can do for a draft where it stands.
fn help(state: &State) -> Option<Act> {
    match state.progress {
        Progress::Saved => Some(Act::Ask),
        Progress::Stopped(Reason::NotInstalled) => Some(Act::Install),
        Progress::Stopped(Reason::SignedOut) => Some(Act::SignIn),
        Progress::Stopped(Reason::Lost) => Some(Act::ShowTerminal),
        // Claude Code shows its own ways to go on, or goes on by itself.
        Progress::Stopped(Reason::Limit(Limit::Menu | Limit::Continues)) => None,
        Progress::Stopped(_) => Some(Act::AskAgain),
        Progress::Drafted if !state.tab => Some(Act::AskAgain),
        _ => state.elsewhere.then_some(Act::ShowTerminal),
    }
}

/// Claude Code’s side and its companion. Switching between them in a narrow
/// window keeps the same terminal and the same connection.
pub struct Workspace {
    session: Session,
    layout: Rc<Layout>,
    companion: &'static str,
    /// A press on Ask Claude Code that came before the first look.
    press: Cell<Option<Pressed>>,
    asks: Cell<bool>,
    scroll: ScrollHandle,
}

impl Workspace {
    /// Call [`Self::changed`] for each `Notice::Changed` that `hear` gets.
    pub fn new<V: View>(request: Request, companion: &'static str, hear: impl Fn(&mut V, Notice, &mut Cx<V>) + 'static, cx: &mut Cx<V>) -> Self {
        let viewport = cx.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        if width == 480. && (height == 320. || height == 432.) {
            cx.resize_window(size(px(840.), px(560.)));
        }
        let files = Files::new(&request.profile, &request.id);
        Self::beside(Session::new(request, hear, cx), Layout::new(width, files), companion)
    }

    fn beside(session: Session, layout: Rc<Layout>, companion: &'static str) -> Self {
        Self { session, layout, companion, press: Cell::new(None), asks: Cell::new(false), scroll: ScrollHandle::new() }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Ask Claude Code, unless it runs for the draft already. The press only
    /// shows it then.
    pub fn ask<V: View>(&self, press: Pressed, cx: &mut Cx<V>) {
        self.press.set(Some(press));
        self.changed(cx);
    }

    /// The draft stands differently. A question brings its side up in a
    /// narrow window. It gets the keyboard unless the person is trying the
    /// app.
    pub fn changed<V: View>(&self, cx: &mut Cx<V>) {
        cx.invalidate();
        if !self.session.ready(cx) {
            return;
        }
        if let Some(press) = self.press.take() {
            let state = self.session.state(cx);
            if !state.tab && help(&state).is_some() {
                self.session.ask(press, cx);
            }
        }
        let asks = asks(&self.session.state(cx));
        if !self.asks.replace(asks) && asks {
            self.layout.detail.set(false);
            if !self.session.has_focus(cx) {
                self.session.revealed(cx);
                self.session.pane.focus_if_none(cx);
            }
        }
    }

    fn widths<V: View>(&self, cx: &Cx<V>) -> (f32, f32) {
        if self.layout.share.get().is_none() {
            self.layout.share.set(self.session.pane.read(cx).share);
        }
        self.layout.widths(f32::from(cx.viewport_size().width))
    }

    pub fn companion_visible<V: View>(&self, cx: &Cx<V>) -> bool {
        f32::from(cx.viewport_size().width) >= BOTH || self.layout.detail.get()
    }

    pub fn companion_width<V: View>(&self, cx: &Cx<V>) -> f32 {
        self.widths(cx).1
    }

    /// How Claude Code stands, in a row `height` tall with what helps there,
    /// and its terminal. Without one this repeats what the person asked for.
    fn own<V: View>(&self, draft: &Draft<'_>, width: f32, height: f32, cx: &mut Cx<V>) -> Side {
        let (state, ready) = (self.session.state(cx), self.session.ready(cx));
        let known = if ready { stands(&state, draft.sent) } else { None };
        let (mark, (title, said)) = match &known {
            // The app is there to try. A change still has its check ahead.
            Some(state) if state.progress == Progress::Drafted => (StepState::Done, state.words(Job::App, draft.app)),
            Some(state) => (working::mark(state.progress), state.words(Job::App, draft.app)),
            None => (StepState::Working, ("Claude Code".to_owned(), if ready { tr!("Checking…") } else { tr!("Connecting…") }.to_owned())),
        };
        let act = known.as_ref().and_then(help);
        let button = known.filter(|state| act.is_some() || here(state)).map(|_| {
            let pane = self.session.pane.downgrade();
            Button::new(act.map_or_else(rex_label, Act::label)).height(height).on_click(cx.listener(move |_: &mut V, _: &ClickEvent, cx| {
                if act == Some(Act::Install) {
                    working::install();
                } else if pressed(cx).is_some() {
                    pane.update(cx, move |pane, cx| match act {
                        Some(Act::ShowTerminal) => pane.take_back(),
                        Some(Act::SignIn) => pane.sign_in(cx),
                        Some(_) => pane.ask(cx),
                        None => pane.show_tab(),
                    });
                }
            }))
        });
        let room = width - m::MARK_SIZE - m::MARK_GAP - button.as_ref().map_or(0., |button| button.natural_width() + m::SPACING);
        let title = StringView::new(title).bold(true);
        // One line stands level with the title of the other side.
        let title = if title.lines_at(room) == 1 { title.height(height) } else { title.wrap(true) };
        let name = div().flex().flex_1().items_center().min_w_0().gap(px(m::MARK_GAP)).child(step_mark(mark)).child(div().flex_1().min_w_0().child(title));
        let top = div().w_full().flex().items_center().min_h(px(height)).gap(px(m::SPACING)).child(name).children(button);
        let main = if here(&state) { self.session.terminal() } else { working::well(&self.scroll, [working::titled(en!("Your request"), StringView::new(draft.words.to_owned()).wrap(true))]) };
        // Claude Code draws its first page for the room that it will have.
        let pane = self.session.pane.downgrade();
        let body = div().flex_1().min_h_0().min_w_0().child(main).on_bounds_changed(move |b: &Bounds<Pixels>, cx| pane.send(cx, Message::Layout(*b)));
        Side { top, said: Some(said), body }
    }

    /// Both sides of a draft, with buttons `height` tall.
    pub fn body<V: View>(&self, draft: Draft<'_>, height: f32, companion: Side, cx: &mut Cx<V>) -> Element {
        let window = f32::from(cx.viewport_size().width);
        self.layout.width.set(window);
        let (left, right) = self.widths(cx);
        let page = div().flex().flex_col().flex_1().min_h_0().min_w_0().gap(px(m::TIGHT));
        if window < BOTH {
            let layout = self.layout.clone();
            let pane = self.session.pane.downgrade();
            let (detail, terminal) = (layout.detail.get(), here(&self.session.state(cx)));
            let tabs = SegmentedControl::new("otalk-sides", [Segment::new("Claude Code"), Segment::new(self.companion)], usize::from(detail)).on_choose(cx.listener(
                move |_: &mut V, selected: &usize, cx| {
                    layout.detail.set(*selected == 1);
                    cx.blur();
                    if *selected == 0 && terminal {
                        pane.send(cx, Message::Focus);
                    }
                    cx.invalidate();
                },
            ));
            let side = if detail { companion } else { self.own(&draft, left, height, cx) };
            return page.child(tabs).child(side.alone(cx));
        }
        let own = self.own(&draft, left, height, cx);
        let layout = self.layout.clone();
        // SidePane measures a drag from the shown pane width. Centre
        // the grip with a margin so the gutter never adds to the drag.
        if !layout.split.dragging() && layout.split.width() != left {
            layout.split.clone().restored(Some(left), false);
        }
        let divider = side_divider_within(
            &layout.split,
            left,
            tr!("Terminal width"),
            cx.listener({
                let layout = layout.clone();
                move |_: &mut V, _, cx| {
                    let share = if layout.split.collapsed() {
                        layout.split.set_collapsed(false);
                        DEFAULT_SHARE
                    } else {
                        let (left, right) = layout.widths(layout.width.get());
                        left / (left + right)
                    };
                    layout.share.set(Some(share));
                    let serial = layout.resized.get().wrapping_add(1);
                    layout.resized.set(serial);
                    let later = layout.clone();
                    cx.after_do(Duration::from_millis(300), move |_, _| {
                        if later.resized.get() == serial {
                            let files = later.files.clone();
                            olo_kit::app_kit::pool::run(move || files.keep_share(share)).detach();
                        }
                    });
                    cx.invalidate();
                }
            }),
        )
        .ml(px((GUTTER - olo_kit::widgets::side_pane::GRIP) * 0.5));
        // Both wells begin under the taller head.
        let head = |width: f32, top, said| div().w(px(width)).flex_shrink_0().child(Side::head(top, said, cx));
        let heads = div().flex().flex_shrink_0().gap(px(GUTTER)).child(head(left, own.top, own.said)).child(head(right, companion.top, companion.said));
        // The terminal and its companion lay out their rows independently.
        let column = |width: f32| olo_kit::canvas(olo_kit::review::own_grid).paint_key(0).flex().flex_col().min_h_0().min_w_0().w(px(width)).overflow_hidden();
        let sides = div().relative().flex().flex_row().flex_1().min_h_0().min_w_0().gap(px(GUTTER));
        page.child(heads).child(sides.child(column(left).child(own.body)).child(column(right).child(companion.body)).child(divider))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{
        IntoElement as _, WindowHandle,
        lint::{self, Lint},
    };
    use std::path::Path;

    fn layout(width: f32) -> Rc<Layout> {
        Layout::new(width, Files::new(Path::new(""), "new/hours"))
    }

    #[test]
    fn a_narrow_window_keeps_the_ratio_for_when_both_sides_fit() {
        let layout = layout(840.);
        layout.share.set(Some(0.61));
        let original = layout.widths(900.);
        for width in [360., 480., 723.] {
            let (left, right) = layout.widths(width);
            assert_eq!(left, right);
            assert_eq!(left, width - 2. * m::SPACING);
        }
        for width in [724., 840., 1280.] {
            let (left, right) = layout.widths(width);
            assert!(left >= MIN_TERMINAL && right >= MIN_DETAIL);
            assert_eq!(left + right + GUTTER + 2. * m::SPACING, width);
        }
        assert_eq!(layout.widths(900.), original);
    }

    /// New App with a session that says what the test tells it.
    struct Desk {
        workspace: Workspace,
        sent: Option<bool>,
    }

    impl View for Desk {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let preview = Side { top: StringView::new("Preview").into_element(), said: None, body: StringView::new("The sample").into_element() };
            let draft = Draft { app: "Hours", words: "Add my hours.", sent: self.sent };
            div().size_full().flex().flex_col().p(px(m::SPACING)).child(self.workspace.body(draft, 28., preview, cx))
        }
    }

    /// A state with a tab to show, and one without.
    fn runs(progress: Progress) -> State {
        State { progress, tab: true, ..State::saved() }
    }

    fn over(progress: Progress) -> State {
        State { progress, ..State::saved() }
    }

    fn desk(width: f32, state: State) -> (WindowHandle<Desk>, Lint) {
        let lint = Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("New App", width, 560.), move |cx| Desk {
            workspace: Workspace::beside(Session::shows(state, cx), layout(width), "Preview"),
            sent: Some(false),
        });
        (window, lint)
    }

    fn on<T: Send + 'static>(window: &WindowHandle<Desk>, f: impl FnOnce(&mut Desk, &mut Cx<Desk>) -> T + Send + 'static) -> T {
        lint::drawn(window, move |cx| cx.update_main_view(f).unwrap())
    }

    fn says(window: &WindowHandle<Desk>, words: &str) -> bool {
        // (`lint::nodes` can still read the frame from before the last change.)
        lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes).iter().any(|node| !node.offscreen && node.name.as_deref() == Some(words))
    }

    /// The form has the same button while Claude Code works on its draft.
    #[test]
    fn asking_for_a_draft_that_is_under_way_never_starts_it_again() {
        for (state, starts) in [
            (runs(Progress::Working), false),
            (runs(Progress::Asking { listed: true }), false),
            (runs(Progress::Stopped(Reason::NoDraft)), false),
            (runs(Progress::Stopped(Reason::Lost)), false),
            (over(Progress::Saved), true),
            (over(Progress::Stopped(Reason::Exited)), true),
            (over(Progress::Stopped(Reason::SignedOut)), true),
        ] {
            let before = state.progress;
            let (window, _lint) = desk(840., state);
            let now = on(&window, |desk, cx| {
                desk.workspace.ask(Pressed(()), cx);
                desk.workspace.session().state(cx).progress
            });
            assert_eq!(now, if starts { Progress::Starting } else { before });
            window.close();
        }
    }

    #[test]
    fn a_question_comes_up_in_a_narrow_window_that_shows_the_preview() {
        let (window, _lint) = desk(480., runs(Progress::Working));
        let turn = |desk: &mut Desk, cx: &mut Cx<Desk>| {
            desk.workspace.layout.detail.set(true);
            desk.workspace.changed(cx);
        };
        on(&window, turn);
        assert!(says(&window, "The sample") && !says(&window, "Claude Code is working on your app"));
        on(&window, |desk, cx| {
            desk.workspace.session().tell(runs(Progress::Asking { listed: true }), cx);
            desk.workspace.changed(cx);
        });
        assert!(says(&window, "Claude Code needs your answer") && !says(&window, "The sample"));
        // The person can go back to the app and answer later.
        on(&window, turn);
        assert!(says(&window, "The sample"));
        window.close();
    }

    /// Claude Code is back at its prompt in both cases. Only New App can
    /// tell a finished app from none.
    #[test]
    fn a_checked_app_is_no_stop_without_a_draft() {
        let (window, _lint) = desk(840., runs(Progress::Stopped(Reason::NoDraft)));
        let (stopped, ready) = ("Claude Code stopped without a draft", "Your draft is ready");
        for (sent, title) in [(Some(false), Some(stopped)), (None, None), (Some(true), Some(ready))] {
            on(&window, move |desk, cx| {
                desk.sent = sent;
                cx.invalidate();
            });
            for words in [stopped, ready] {
                assert_eq!(says(&window, words), title == Some(words), "{words} with {sent:?}");
            }
        }
        window.close();
    }
}
