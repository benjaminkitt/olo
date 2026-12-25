//! A sidebar of two lists that read as one, to picture and to try: pages
//! in a `Sidebar` (counts in discs, a quiet value, headings with a value
//! at their right, the app's own grey symbols) over a bare
//! `ColumnListView` of agents on the same ground. They share one
//! selection, a row of either is lit under the pointer the same way, and
//! ↑ and ↓ go from one into the other (Agent Armada's pages over its
//! agents). `SIDEBAR_AGENTS=N` makes the list N rows long (3 fit without
//! a scroll bar).

use olo_kit::{
    Cx, Element, FontWeight, IntoElement as _, ParentElement as _, SharedString, Styled as _, View, WindowOptions, canvas, div, icons, metrics as m, point, px, style, theme,
    widgets::{
        Column, ColumnListView, ListModel, Sidebar, StringView, WARNING_AMBER, heading,
        sidebar::{self, Row},
    },
};

/// An agent: its name, the program it runs, what it is doing, and whether
/// it is running.
const AGENTS: [(&str, &str, &str, bool); 9] = [
    ("olo-lead", "claude", "Waiting for builder-3 and 2 more", true),
    ("builder-1", "codex", "Checking the kit's tests", true),
    ("builder-2", "codex", "Idle. Its work has landed.", false),
    ("builder-3", "codex", "Building the release", true),
    ("design-1", "claude", "Drawing the sidebar", true),
    ("pr-agent-1", "codex", "Idle. Nothing queued.", false),
    ("pr-agent-2", "codex", "Stopped", false),
    ("qa-1", "claude", "Stopped", false),
    ("qa-2", "claude", "Stopped", false),
];

const WIDE: f32 = 232.0;

struct Demo {
    /// The page shown; none while an agent of the list under the pages is.
    page: Option<usize>,
    agents: ListModel,
    /// How many agents the list has.
    count: usize,
}

#[derive(Clone)]
enum Msg {
    Page(usize),
    Agent,
    /// ↑ (false) or ↓ pressed past an end of the pages, and of the agents.
    PastPages(bool),
    PastAgents(bool),
}

fn pages() -> Vec<Row> {
    // (What is new to the person: a neutral, no status's colour.)
    let slate = style::neutral_bar_rgba(&theme::palette());
    vec![
        Row::new("presentation", "Status").count("2", WARNING_AMBER).tip("2 agents need you"),
        Row::new("idea", "Agent Pins").count("3", slate).tip("3 pins changed since you last looked"),
        Row::new("activity", "Activity").value("1,428"),
        Row::new("vault", "Vault"),
        Row::new("integrations", "MCPs & Skills"),
        Row::heading("Host").value("harbor"),
        Row::new("token-pool", "Providers").count("18", WARNING_AMBER).tip("18 accounts can’t serve"),
        Row::new("agent-screens", "Agent Screens"),
        Row::heading("Agents").value("4 of 9 running"),
    ]
}

impl View for Demo {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Page(row) => {
                self.page = Some(row);
                self.agents.state_mut().selected.clear();
            }
            // (An agent chosen: no page is.)
            Msg::Agent => {
                if self.agents.state().single().is_some() {
                    self.page = None;
                }
            }
            // ↓ on the last page goes to the first agent.
            Msg::PastPages(down) => {
                if down && self.count > 0 {
                    self.page = None;
                    self.agents.state_mut().select(0);
                    self.agents.focus(cx);
                }
            }
            // ↑ on the first agent goes back to the last page.
            Msg::PastAgents(down) => {
                if !down {
                    self.page = pages().iter().rposition(|row| !row.heading);
                    self.agents.state_mut().selected.clear();
                    sidebar::focus(cx, "pages");
                }
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let rows = pages();
        let shown: SharedString = match (self.page, self.agents.state().single()) {
            (Some(row), _) => rows[row].label.clone(),
            (None, Some(agent)) => AGENTS[agent % AGENTS.len()].0.into(),
            (None, None) => "Nothing chosen".into(),
        };
        let tall = sidebar::height(&rows);
        // One Tab stop between the two: the list with the chosen row.
        let agent = self.agents.state().single().is_some();
        let pages = Sidebar::new("pages", rows, 0)
            .chosen(self.page)
            .bare()
            .tab_stop(!agent)
            .symbols(|g, icon, name, _| {
                icons::paint_grey(g, icon, name);
            })
            .on_choose(cx.msg_with(|row: &usize| Msg::Page(*row)))
            .on_past_end(cx.msg_with(|down: &bool| Msg::PastPages(*down)))
            .build(cx);
        // (Its one column is given the least it needs: a list's last column
        // takes the rest of its width, beside its scroll bar or without one.)
        let agents = ColumnListView::new(cx, "agents", &self.agents, [Column::new("Agent", 120.0)], self.count, |_: &Self, cell, g| {
            let (name, program, line, running) = AGENTS[cell.row % AGENTS.len()];
            let p = theme::palette();
            let b = cell.bounds;
            let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
            // A light where a page has its icon, then the name over its line.
            let (first, second) = style::two_line_centres(b);
            let light = if running { p.success } else { olo_theme::mix(p.panel_text, p.panel_background, 0.55) };
            style::dot(g, point(b.left() + px(m::WINDOW_INSET + 8.0), first), 8.0, style::c(light));
            let left = b.left() + px(m::WINDOW_INSET + 16.0 + m::TIGHT);
            let right = b.right() - px(m::WINDOW_INSET);
            let at = style::label_on_baseline(g, right, style::baseline_at(g, first, style::PLAIN_SIZE), style::Align::Right, program, style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), quiet);
            style::label_fit(g, left, first, style::Align::Left, name, style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), cell.text_color, at.left() - px(m::TIGHT) - left);
            style::label_fit(g, left, second, style::Align::Left, line, style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), quiet, right - left);
            cell.say(format!("{name}  {program}  {line}"));
        })
        .no_header()
        .bare()
        .tab_stop(agent)
        .row_height(sidebar::TWO_LINE_ROW)
        .row_key(|_, row| row as u64)
        .type_select(|_, row| AGENTS[row % AGENTS.len()].0.into())
        .on_select(cx.msg(Msg::Agent))
        .on_past_end(cx.msg_with(|down: &bool| Msg::PastAgents(*down)));
        // The two lists on one ground, with the sidebar's edge down its
        // right: the list keeps clear of that line, as the pages do.
        let ground = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, sidebar::ground(&p));
            style::vline_left_of(g, b.right(), b.top(), b.bottom(), sidebar::edge(&p));
        })
        .paint_key(0)
        .absolute()
        .inset_0();
        let line = 1.0 / cx.scale_factor();
        let side = div()
            .relative()
            .w(px(WIDE))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .child(ground)
            .child(div().h(px(tall)).flex_shrink_0().child(pages))
            .child(div().flex_1().min_h_0().mr(px(line)).child(agents));
        let page = div().flex_1().min_w_0().flex().flex_col().gap(px(m::STACK)).p(px(m::WINDOW_INSET)).child(heading(shown)).child(StringView::new("↑ and ↓ go down the pages and on into the agents.").dim(true));
        div().size_full().flex().flex_row().child(side).child(page).into_element()
    }
}

fn main() {
    let count = std::env::var("SIDEBAR_AGENTS").ok().and_then(|n| n.parse().ok()).unwrap_or(3);
    olo_kit::run("olo.sidebar-example", move |_| {
        olo_kit::open_window(WindowOptions::new("Sidebar", 560.0, 380.0), move |_| Demo { page: Some(0), agents: ListModel::new(false), count });
    });
}
