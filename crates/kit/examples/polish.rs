//! The kit's controls and data widgets in their states, for looking at
//! them closely (`tsession` at every scale and look): `polish controls`
//! (buttons default, held and dimmed, check boxes, text buttons, lights, status
//! bars filled and busy, an inline error, search fields, a field's well,
//! the close ×), `polish data` (tab views with marks and dimmed, facts
//! beside and stacked, months, a count graph and a sparkline), and
//! `polish tall` (a window that fits what it shows, taller than the
//! screen: its menu bar stays over what scrolls), and `polish wide` (a
//! fixed panel 1,200 points wide: beside Deskbar on the smallest screen
//! it's scrolled across, with Deskbar folded away it fits whole),
//! `polish steps` (a job's line of steps whole and folded, its header over
//! one line and two, and a row for each way a step can stand), and
//! `polish go` (Back and Forward: the mouse's buttons, or a touchpad's
//! swipe of three fingers, go along five places).

use std::{collections::VecDeque, rc::Rc};

use olo_kit::{
    Child, Corner, Cx, Element, InteractiveElement as _, IntoElement as _, Menu, ParentElement as _, Styled as _, View, WindowOptions, div,
    menu::{self, MenuBar},
    metrics as m,
    palette::Hue,
    px,
    search::{SearchField, search_field},
    style,
    widgets::{
        BBox, Button, CheckBox, Glyph, GlyphButton, Graph, LIGHT, Light, RadioButton, Series, StatusBar, StatusHeader, StepState, Steps, StringView, TabView, TextButton, TextControl, TextField,
        busy_of,
        dashboard::Facts,
        inline_error, light,
        month::{Day, MonthGrid},
        step_row, text_field,
    },
};

struct Polish {
    page: String,
    /// `polish go`'s places, and where it is.
    went: olo_kit::history::History<u32>,
    search: Child<SearchField>,
    off: Child<SearchField>,
    name: Child<TextField>,
}

fn controls(v: &Polish, cx: &mut Cx<Polish>) -> Element {
    let row = || div().flex().flex_row().items_center().gap(px(m::SPACING));
    let lit = |l: Element, said: &'static str| div().flex().flex_row().items_center().gap(px(m::TIGHT)).child(l).child(StringView::new(said));
    // (The error under the field it's about, its words from the field's
    // left, the field ringed in its red: Opus's look, 2026-11-28.)
    let name = div()
        .flex()
        .flex_col()
        .gap(px(m::TIGHT))
        .child(TextControl::new(cx, &v.name).label("Name:").error(true))
        .child(div().pl(px(TextControl::label_room("Name:"))).child(inline_error("That name is taken: choose another for the copy.")));
    // (Two boxes of marks side by side, each in every state.)
    let boxes = div()
        .flex()
        .flex_row()
        .gap(px(m::SPACING))
        .child(
            div().flex_1().min_w_0().child(
                BBox::new("Options")
                    .child(CheckBox::new("Wrap lines", true))
                    .child(CheckBox::new("Play sounds", false))
                    .child(CheckBox::new("Can’t change, on", true).enabled(false))
                    .child(CheckBox::new("Can’t change, off", false).enabled(false)),
            ),
        )
        .child(
            div().flex_1().min_w_0().child(
                BBox::new("Set the Time")
                    .child(RadioButton::new("Automatically", true))
                    .child(RadioButton::new("By hand", false))
                    .child(RadioButton::new("Can’t change, on", true).enabled(false))
                    .child(RadioButton::new("Can’t change, off", false).enabled(false)),
            ),
        );
    // (One right edge for everything as wide as the window: the boxes'.)
    div()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .p(px(m::WINDOW_INSET))
        .child(
            row()
                .child(Button::new("Cancel"))
                .child(Button::new("Disabled").enabled(false))
                .child(Button::new("New").menu().on_click(|_, cx| {
                    let at = cx.listener_bounds();
                    menu::popup(cx, Menu::new("New").item("Folder", "folder").item("Text File", "text"), at, Corner::BottomLeft, |_, _| {});
                }))
                .child(Button::new("Save").default(true)),
        )
        .child(
            row()
                .mt(px(m::SECTION - m::SPACING))
                .child(Button::new("Off Default").default(true).enabled(false))
                .child(Button::new("Small").small().height(m::CONTROL_HEIGHT).beside(style::PLAIN_SIZE))
                .child(Button::new("Open…")),
        )
        .child(boxes)
        .child(row().child(TextButton::new("Reset")).child(TextButton::new("Select None").enabled(false)))
        .child(
            row()
                .child(lit(light(Light::On), "Running"))
                .child(lit(light(Light::Waiting), "Waiting"))
                .child(lit(light(Light::Down), "Failed"))
                .child(lit(light(Light::Off), "Off"))
                .child(lit(busy_of(LIGHT), "Checking")),
        )
        .child(StatusBar::new(0.42).label("Copying files…").trailing("3 of 7"))
        .child(StatusBar::busy(0.3).label("Asking how Rex is set up there"))
        .child(row().child(div().flex_1().min_w_0().child(&v.search)).child(div().w(px(130.0)).flex_shrink_0().child(&v.off)))
        .child(name)
        .child(row().child(GlyphButton::new("Close", Glyph::Close).flush()).child(GlyphButton::new("Add", Glyph::Plus)).child(GlyphButton::new("Split Right", Glyph::SplitRight)))
        .into_element()
}

/// The data window's two columns, and the gutter between them.
const COLUMN: f32 = 300.0;

fn data() -> Element {
    let p = olo_kit::theme::palette();
    let rows: Rc<[(olo_kit::SharedString, olo_kit::SharedString)]> =
        Rc::from(vec![("Download".into(), "912.4 Mb/s".into()), ("Latency".into(), "4.5 ms least, 9.7 ms most, 6.1 ms usual".into()), ("Server".into(), "speed.example.net".into())]);
    let today = Day::new(2026, 11, 18);
    let chosen = Day::new(2026, 11, 12);
    // (A mark on every kind of day: one dim either side of the month, plain
    // ones, today's in its outline and the chosen day's on its fill, so
    // each dot's ink is seen.)
    let marked: Rc<[Day]> = Rc::from(vec![Day::new(2026, 10, 30), Day::new(2026, 11, 11), Day::new(2026, 11, 12), Day::new(2026, 11, 18), Day::new(2026, 11, 20), Day::new(2026, 12, 2)]);
    let counts = Rc::new((0..=120).map(|i| (i as f64 * 0.5, ((i as f64 * 0.13).sin() * 5.0 + 6.0 + (i % 7) as f64).round())).collect::<VecDeque<_>>());
    let spark = Rc::new((0..=120).map(|i| (i as f64 * 0.5, (i as f64 * 0.21).sin().abs() * 5.5)).collect::<VecDeque<_>>());
    // (Beside each other in the left pane, their values short enough;
    // stacked in the right one, where Latency's value and its label don't
    // fit side by side: each value wrapped at the pane's width, not a
    // narrower box's, so it wraps only where it must: Opus's look,
    // 2026-11-29.)
    let short: Rc<[(olo_kit::SharedString, olo_kit::SharedString)]> =
        Rc::from(vec![("Download".into(), "912.4 Mb/s".into()), ("Latency".into(), "6.1 ms usual".into()), ("Server".into(), "speed.example.net".into())]);
    let tabs: Rc<[olo_kit::SharedString]> = Rc::from(vec!["General".into(), "Files".into(), "Updates".into()]);
    // (One accent for both charts: Opus's look, 2026-11-28.)
    let blue = style::c(p.hue(Hue::Blue));
    // Every row two columns, `COLUMN` wide, a gutter apart: everything
    // on one of their two left edges (Opus's look, 2026-11-28: five).
    // (Each column as tall as its row, so the two tab views' panes end
    // on one line: under the shorter, blank panel stood beside the taller,
    // Opus's look, 2026-11-28.)
    let column = |e: Element| div().w(px(COLUMN)).flex_shrink_0().flex().flex_col().child(e);
    let columns = |left: Element, right: Element| div().flex().flex_row().gap(px(m::SPACING)).child(column(left)).child(column(right));
    let page = |words: &'static str| StringView::new(words).into_element();
    let marks = TabView::new("marks", tabs.clone(), 0)
        .lights(Rc::from(vec![None, Some(Light::Down), Some(Light::Waiting)]))
        .light_room()
        .pages([Facts::new(short).into_element(), page("The files"), page("The updates")])
        .grows()
        .into_element();
    // (Its page greyed as its tabs and frame are: a tab view turned off
    // over a page at full strength read as a fault: Opus's look,
    // 2026-11-29.)
    let grey = style::disabled_text(&p);
    let off =
        TabView::new("off", tabs, 1).enabled(false).pages([page("In general"), Facts::new(rows).stack_when_narrow().colors(grey, grey).into_element(), page("The updates")]).grows().into_element();
    div()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .p(px(m::WINDOW_INSET))
        .child(columns(marks, off))
        .child(columns(
            MonthGrid::new("regular", 2026, 11, today).marked(marked.clone()).chosen(chosen, chosen).into_element(),
            MonthGrid::new("compact", 2026, 11, today).marked(marked).chosen(chosen, chosen).compact(true).into_element(),
        ))
        .child(columns(
            div()
                .w(px(COLUMN))
                .h(px(120.0))
                .child(Graph::new("counts", [Series::new("Requests", blue, counts)], 60.0).span(60.0).grid(15.0).y_labels(true).x_labels(|t| format!("−{:.0} s", 60.0 - t)).counts())
                .into_element(),
            div().w(px(200.0)).h(px(40.0)).child(Graph::new("spark", [Series::new("Load", blue, spark).fill(true)], 60.0).span(60.0)).into_element(),
        ))
        .into_element()
}

fn steps(room: f32) -> Element {
    use StepState::{Asking, Done, Later, Stopped, Working, Yours};
    let line = |states: [StepState; 3], now: usize, room: f32| Steps::new(["Describe the change", "Claude Code writes a draft", "Review the draft"].into_iter().zip(states), now, room);
    let inset = || div().px(px(m::WINDOW_INSET));
    let rows = [
        (Done, "Wrote a draft", "6:04 PM"),
        (Working, "Checking the draft", "6:05 PM"),
        (Asking, "Claude Code asked a question", "6:05 PM"),
        (Stopped, "Claude Code stopped", "6:06 PM"),
        (Yours, "Your turn", ""),
        (Later, "To do", ""),
    ];
    div()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .pb(px(m::WINDOW_INSET))
        .child(line([Done, Working, Later], 1, room))
        .child(line([Done, Done, Yours], 2, room))
        // (Each folded as in a window 320 points wide.)
        .children([(Yours, 0), (Asking, 1), (Stopped, 1)].map(|(state, now)| {
            let mut states = [Done, Later, Later];
            states[now] = state;
            line(states, now, 320.0)
        }))
        .child(inset().child(StatusHeader::new("terminal", "Claude Code is working on your change", "You can close this window.")))
        .child(inset().w(px(320.0)).child(StatusHeader::new("warning", "Claude Code stopped without a draft", "Read its last message below. You can answer it there or ask again.")))
        .child(inset().flex().flex_col().children(rows.map(|(state, said, when)| step_row(state, said, when))))
        .into_element()
}

fn wide() -> Element {
    div()
        .flex()
        .flex_row()
        .gap(px(m::SPACING))
        .p(px(m::WINDOW_INSET))
        .children((1..=6).map(|i| div().w(px(186.0)).child(BBox::new(format!("Column {i}")).child(StringView::new("A column of a wide panel")))))
        .into_element()
}

fn tall() -> Element {
    // (Lines on a 20-point pitch, as a list's rows: Opus's look,
    // 2026-11-28.)
    div()
        .flex()
        .flex_col()
        .p(px(m::WINDOW_INSET))
        .children((1..=48).map(|i| div().h(px(20.0)).flex().items_center().child(StringView::new(format!("Line {i} of what this window shows")))))
        .into_element()
}

impl View for Polish {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let bar = MenuBar::of(self, cx, |_: &mut Polish, _| vec![Menu::new("File").app_items(Some("sound")).close_quit(), Menu::new("Edit").item("Copy", "copy").key("c")]);
        let page = match self.page.as_str() {
            "data" => data(),
            "tall" => tall(),
            "wide" => wide(),
            "steps" => steps(f32::from(cx.viewport_size().width)),
            "go" => {
                let here = *self.went.here();
                return div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .on_mouse_down(
                        olo_kit::MouseButton::Navigate(olo_kit::NavigationDirection::Back),
                        cx.listener(|v: &mut Polish, _: &olo_kit::MouseDownEvent, cx| {
                            v.went.back();
                            cx.invalidate();
                        }),
                    )
                    .on_mouse_down(
                        olo_kit::MouseButton::Navigate(olo_kit::NavigationDirection::Forward),
                        cx.listener(|v: &mut Polish, _: &olo_kit::MouseDownEvent, cx| {
                            v.went.forward();
                            cx.invalidate();
                        }),
                    )
                    .child(bar)
                    .child(div().p(px(m::WINDOW_INSET)).child(StringView::new(format!("Place {here} of 5"))))
                    .into_element();
            }
            _ => controls(self, cx),
        };
        div().size_full().flex().flex_col().child(bar).child(page).into_element()
    }
}

fn main() {
    let page = std::env::args().nth(1).unwrap_or_else(|| "controls".into());
    olo_kit::run("olo.polish-example", move |_| {
        // (As tall as what each shows, which sets their height: asked
        // for more, a window the person sizes keeps the more, and the
        // controls had 35 points of panel under them: Opus's look,
        // 2026-11-28. The data window as wide as its two columns.)
        let (w, h) = match page.as_str() {
            "data" => (2.0 * m::WINDOW_INSET + 2.0 * COLUMN + m::SPACING, 200.0),
            "tall" => (360.0, 400.0),
            "wide" => (1200.0, 160.0),
            "go" => (320.0, 160.0),
            "steps" => (560.0, 200.0),
            _ => (440.0, 200.0),
        };
        // (A title of its own, `polish PAGE NAME`: a window not put back
        // where one of the same title was.)
        let title = std::env::args().nth(2).unwrap_or_else(|| format!("Polish {page}"));
        let options = WindowOptions::new(title, w, h).fits_content();
        // (The wide one a panel of its own width.)
        let options = WindowOptions { fixed: page == "wide", ..options };
        olo_kit::open_window(options, move |cx| {
            let search = search_field(cx, "Search");
            search.update(cx, |s, cx| s.set_text("pdf", cx));
            let off = search_field(cx, "Search");
            off.update(cx, |s, cx| s.set_enabled(false, cx));
            let name = text_field(cx, |f| f.name("Name").with_text("Olo"));
            // (`polish go` at its third of five places: one back, two on.)
            let mut went = olo_kit::history::History::new(1);
            for place in 2..=5 {
                went.visit(place);
            }
            went.go(-2);
            Polish { page: page.clone(), went, search, off, name }
        });
    });
}
