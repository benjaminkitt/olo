//! The sidebar's shell: its head row with Back, Forward and the location
//! field, the project's pages as the kit's sidebar rows, and the Helm's
//! own rows. Each destination keeps its own key even when the sidebar
//! folds.
use super::*;
use olo_kit::widgets::sidebar;
use olo_kit::words::tr;

pub const ROW: f32 = 28.;
pub const HEADER: f32 = 44.;
pub fn header_height(available: f32) -> f32 {
    if available < 330. { 32. } else { HEADER }
}

pub fn picker_gap(header: f32) -> f32 {
    (m::TIGHT - (header - m::CONTROL_HEIGHT) / 2.).max(0.)
}

pub const FOOTER: f32 = m::CONTROL_HEIGHT + 2. * m::WINDOW_INSET;

const ICON_X: f32 = 22.;
pub const LABEL_X: f32 = 40.;
pub const INSET: f32 = 14.;

/// The sidebar's ground and the line down its right edge: the kit's, so
/// the pages, the agents under them and the Helm's rows stand on one.
pub fn ground() -> Hsla {
    sidebar::ground(&theme::palette())
}

fn edge() -> Hsla {
    sidebar::edge(&theme::palette())
}

/// The line from a tree row to the agent it is under.
pub fn tree_guide(p: &olo_theme::Palette) -> Hsla {
    style::c(olo_theme::mix(sidebar::row_behind(p, false, false), p.panel_text, 0.22))
}

/// Behind the sidebar: its head row on the window's own ground with a
/// line under it, as the page's head row beside it, and its edge.
pub fn backdrop(height: f32) -> Element {
    canvas(move |g, b| {
        // The sidebar and the page beside it lay out their rows independently.
        olo_kit::review::holding_box(g, b);
        let y = b.top() + px(height);
        style::fill_rect(g, Bounds::from_corners(b.origin, point(b.right(), y)), style::c(theme::palette().panel_background));
        style::hline(g, b.left(), b.right(), y, edge());
        style::vline_left_of(g, b.right(), b.top(), b.bottom(), edge());
    })
    .paint_key(style::key(height.to_bits()))
    .absolute()
    .inset_0()
    .into_element()
}

pub fn separator() -> Element {
    let p = theme::palette();
    div().h(px(1.)).w_full().flex_shrink_0().bg(style::c(olo_theme::mix(p.panel_background, p.panel_text, 0.12))).into_element()
}

pub fn symbol(g: &mut Painter, b: Bounds<Pixels>, icon: &str, ink: Hsla) {
    let c = b.center();
    let at = |x, y| point(c.x + px(x), c.y + px(y));
    let mut path = PathBuilder::stroke(px(1.5));
    let mut line = |points: &[(f32, f32)]| {
        path.move_to(at(points[0].0, points[0].1));
        for &(x, y) in &points[1..] {
            path.line_to(at(x, y));
        }
    };
    match icon {
        "helm" => {
            style::ring_of_width(g, c, 11., 1.5, ink);
            for (x, y) in [(7.5, 0.), (5.25, 5.25), (0., 7.5), (-5.25, 5.25)] {
                line(&[(-x, -y), (x, y)]);
            }
        }
        "requests" => {
            line(&[(-7., 5.5), (0., -6.5), (7., 5.5), (-7., 5.5)]);
            line(&[(0., -2.5), (0., 1.)]);
            style::dot(g, at(0., 3.), 1.8, ink);
        }
        "history" => {
            style::ring_of_width(g, c, 14., 1.5, ink);
            line(&[(0., -4.), (0., 0.), (3., 2.)]);
        }
        "hosts" => {
            for y in [-6., 1.5] {
                line(&[(-6., y), (6., y), (6., y + 4.5), (-6., y + 4.5), (-6., y)]);
                style::dot(g, at(-3.5, y + 2.25), 1.5, ink);
            }
        }
        "new-project" => return style::plus_mark(g, c, 12., 1.6, ink),
        "insert-table" => {
            line(&[(-6., -5.5), (6., -5.5), (6., 5.5), (-6., 5.5), (-6., -5.5)]);
            line(&[(-6., -2.), (6., -2.)]);
            line(&[(-1.5, -2.), (-1.5, 5.5)]);
        }
        "document" => {
            line(&[(-4., -6.), (4., -6.), (3., -5.), (3., -1.), (5., 2.), (-5., 2.), (-3., -1.), (-3., -5.), (-4., -6.)]);
            line(&[(0., 2.), (0., 7.)]);
        }
        "activity" => line(&[(-7., 0.), (-4., 0.), (-1., -6.), (2., 6.), (4., 0.), (7., 0.)]),
        "terminal" => {
            line(&[(-7., -5.5), (7., -5.5), (7., 5.5), (-7., 5.5), (-7., -5.5)]);
            line(&[(-4., -2.5), (-1.5, 0.), (-4., 2.5)]);
            line(&[(0., 2.5), (4., 2.5)]);
        }
        "tracker" => line(&[(-7., -5.), (-2., -5.), (0., -3.), (7., -3.), (7., 5.), (-7., 5.), (-7., -5.)]),
        "vault" => {
            line(&[(-6., -6.), (6., -6.), (6., 6.), (-6., 6.), (-6., -6.)]);
            style::ring_of_width(g, at(1.5, 0.), 5., 1.5, ink);
            line(&[(-3., -2.), (-3., 2.)]);
        }
        "integrations" => {
            line(&[(-3., -7.), (-3., -3.)]);
            line(&[(3., -7.), (3., -3.)]);
            line(&[(-5., -3.), (5., -3.), (5., 1.), (2., 4.), (-2., 4.), (-5., 1.), (-5., -3.)]);
            line(&[(0., 4.), (0., 7.)]);
        }
        "key" => {
            style::ring_of_width(g, at(-3., -3.), 7., 1.5, ink);
            line(&[(-1., -1.), (6., 6.)]);
            line(&[(5., 5.), (7., 3.)]);
            line(&[(2., 2.), (4., 0.)]);
        }
        "agent-screens" => {
            line(&[(-7., -6.), (7., -6.), (7., 3.), (-7., 3.), (-7., -6.)]);
            line(&[(0., 3.), (0., 6.)]);
            line(&[(-4., 6.), (4., 6.)]);
        }
        _ => {
            icons::paint_grey(g, b, icon);
            return;
        }
    }
    if let Ok(path) = path.build() {
        g.paint_path(path, ink);
    }
}

pub fn rule() -> Element {
    div().h(px(1.)).w_full().flex_shrink_0().bg(edge()).into_element()
}

pub fn amber(n: usize) -> badges::Badge {
    (n > 0).then(|| (n.to_string().into(), WARNING_AMBER))
}

pub struct Destination {
    pub title: &'static str,
    pub icon: &'static str,
    pub badge: badges::Badge,
    pub tip: Option<SharedString>,
    pub selected: Option<bool>,
    pub action: Msg,
}

impl Destination {
    pub fn row(self, width: f32, cx: &Cx<ArmadaApp>) -> Element {
        let Self { title, icon, badge, tip, selected, action } = self;
        let text = tr(title);
        let hint = tip.clone();
        // Give the whole row the same hit area as its selection band.
        let edge = style::line_pixels(cx.scale_factor()) / cx.scale_factor();
        let look = (
            title,
            icon,
            badge.as_ref().map(|(n, c)| (n.clone(), *c)),
            tip.clone(),
            selected,
            width.to_bits(),
            edge.to_bits(),
        );
        let button = olo_kit::widgets::control(title, width + 2. * m::SPACING - edge, ROW, move |g, b, s| {
            let p = theme::palette();
            // (On the sidebar's ground, in the bands of the kit's own rows.)
            let chosen = selected == Some(true);
            if let Some(band) = sidebar::row_ground(&p, chosen, true, s.hovered || s.pressed) {
                style::fill_rect(g, b, band);
            }
            let ink = sidebar::row_text(&p, chosen, true);
            let y = b.center().y;
            let mut end = b.right() - px(INSET - edge);
            if let Some((count, fill)) = &badge {
                end -= px(style::count_width(count));
                let caps = style::baseline_at(g, y, style::PLAIN_SIZE) - px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.);
                style::count(g, end, caps, count, style::c(*fill), style::ink_on(*fill), (b.top(), b.bottom()));
                end -= px(m::TIGHT);
            }
            let r = style::snap_centred(g, point(b.left() + px(ICON_X), y), 16., 16.);
            symbol(g, r, icon, if chosen { ink } else { style::secondary_text(&p) });
            let x = b.left() + px(LABEL_X);
            style::label_fit(g, x, y, style::Align::Left, text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, (end - x).max(px(0.)));
            if s.focused {
                style::frame_rect(g, style::snap(g, b), style::c(p.navigation_base));
            }
            g.agent(olo_kit::agent::Node {
                focused: s.focused,
                role: if selected.is_some() { "Tab" } else { "Button" },
                name: Some(text.into()),
                value: tip.clone().or_else(|| badge.as_ref().map(|(n, _)| n.clone())),
                bounds: b,
                enabled: true,
                clickable: true,
                selected,
                ..Default::default()
            });
        })
        .look(look)
        .focusable()
        .on_click(cx.msg(action));
        // label_fit already shows the full title when a row is too narrow.
        let button = if let Some(hint) = hint { button.tip(hint) } else { button };
        div().relative().w_full().h(px(ROW)).flex_shrink_0().child(div().absolute().left(-px(m::SPACING)).child(button)).into_element()
    }
}

/// The kit sidebar that lists the project's pages, by its id: what
/// `sidebar::focus` gives the keyboard.
pub const PAGES: &str = "project-pages";

impl ArmadaApp {
    /// The sidebar's head row: Back and Forward, then the location field
    /// in the room they leave, and Hide Sidebar where the sidebar is the
    /// only pane showing.
    pub(super) fn mode_header(&self, width: f32, height: f32, alone: bool, cx: &Cx<Self>) -> Element {
        let hide = if alone { m::CONTROL_HEIGHT + m::TIGHT } else { 0. };
        let room = (width - 2. * m::SPACING - 2. * m::CONTROL_HEIGHT - m::TIGHT - hide).max(60.);
        div().flex().items_center().w_full().h(px(height)).flex_shrink_0()
            .child(self.arrows(cx))
            .child(div().pl(px(m::TIGHT)).child(self.location_field(room, cx)))
            .child(div().flex_1())
            .children(alone.then(|| ArrowButton::on("Hide Sidebar").on_click(cx.msg(Msg::Helm(helm::Message::Sidebar(false))))))
            .into_element()
    }

    /// The project's pages as the kit sidebar's rows, each with the page
    /// it shows (none for a heading): the project's own first, then what
    /// is the host's under its name, and with `agents` the heading the
    /// agents' list stands under, with how many of the project's run.
    pub(super) fn page_rows(&self, agents: bool) -> (Vec<sidebar::Row>, Vec<Option<MainTab>>) {
        use sidebar::Row;
        let (badges, tips) = self.tab_badges();
        let page = |tab: MainTab, icon: &'static str| {
            let i = tab.index();
            let mut row = Row::new(icon, LONG_TABS[i]);
            if let Some((figures, fill)) = &badges[i] {
                row = row.count(figures.clone(), *fill);
            }
            if let Some(tip) = &tips[i] {
                row = row.tip(tip.clone());
            }
            (row, Some(tab))
        };
        let host = self.config.active_host_id.as_deref().and_then(|id| self.config.hosts.iter().find(|h| h.id == id)).map(|h| h.shown_label()).unwrap_or_default();
        let mut rows = vec![
            page(MainTab::Board, "insert-table"),
            page(MainTab::Pins, "document"),
            page(MainTab::Activity, "activity"),
            page(MainTab::Vault, "vault"),
            page(MainTab::Integrations, "integrations"),
            (Row::heading("Host").identifier(host), None),
            page(MainTab::TokenPool, "key"),
            page(MainTab::Screens, "agent-screens"),
        ];
        if agents {
            let heading = Row::heading("Agents");
            rows.push((self.shown_project().map_or(heading.clone(), |tree| heading.value(projects::running_said(tree))), None));
        }
        rows.into_iter().unzip()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::test_host::{ask, drawn_sized, project};

    #[test]
    fn the_project_picker_lines_up_with_page_headings_and_the_activity_search() {
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::sidebar_with_a_host();
        ask(&window, |app, cx| {
            app.trees = vec![project("t", "Cedar Market", 1)];
            app.active_tree = Some("t".into());
            cx.invalidate();
        });
        drawn_sized(&window, 1060.0, 680.0, |_| true);
        let mut offsets = Vec::new();
        for (page, label) in [(MainTab::Pins, "Agent Pins"), (MainTab::Activity, "Search: words, kind:, by:"), (MainTab::Vault, "Vault"), (MainTab::TokenPool, "Agent Programs")] {
            ask(&window, move |app, cx| {
                app.tab = page;
                cx.invalidate();
            });
            let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
            let baseline = |name: &str| lines.iter().filter(|line| line.label == name).map(|line| line.baseline).min_by(f32::total_cmp).unwrap_or_else(|| panic!("missing {name} in {lines:?}"));
            let (project, title) = (baseline("Cedar Market"), baseline(tr(label)));
            if project != title {
                offsets.push((label, project, title));
            }
        }
        window.close();
        assert!(offsets.is_empty(), "uneven first lines beside the project field: {offsets:?}");
    }

    #[test]
    fn a_short_helm_keeps_space_below_the_project_switcher() {
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::sidebar_with_a_host();
        ask(&window, |app, cx| app.command("helm", cx));
        ask(&window, |_, cx| cx.resize_window(olo_kit::size(px(1254.0), px(223.0))));
        olo_kit::lint::until_drawn(&window, "the horizontal third", |_, cx| !cx.resize_pending() && f32::from(cx.viewport_size().height) == 223.0);
        let nodes = olo_kit::lint::nodes(&window);
        let section = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Section"))).expect("Helm's section menu");
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_fills);
        let rule = lines
            .iter()
            .map(|fill| fill.rect)
            .filter(|r| r.min.x <= section.x && r.max.x >= section.x + section.width && r.max.y <= section.y && r.height() <= 1.0)
            .max_by(|a, b| a.max.y.total_cmp(&b.max.y))
            .expect("line below the project switcher");
        assert!(section.y - rule.max.y >= m::TIGHT, "only {} points before the menu", section.y - rule.max.y);
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            ask(&window, move |_, cx| cx.set_headless_scale(scale));
            olo_kit::lint::until_drawn(&window, "the Helm scale", move |_, cx| !cx.resize_pending() && cx.scale_factor() == scale);
            let text = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
            let baseline = |name: &'static str| {
                let line = text.iter().find(|l| l.label == tr(name)).unwrap_or_else(|| panic!("{scale}× missing {name} in {text:?}"));
                (line.baseline * scale).round() as i32
            };
            let nodes = olo_kit::lint::nodes(&window);
            let active = nodes.iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some(tr("Active projects only"))).expect("active filter");
            let requests = nodes.iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some(tr("With open requests"))).expect("request filter");
            let hosts = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Host"))).expect("host menu");
            let search = nodes.iter().find(|n| n.role == "TextInput" && n.x < hosts.x).expect("project search beside the host menu");
            assert!(hosts.x - search.x - search.width >= m::TIGHT - 0.5, "the host menu crowds search at {scale}×: {search:?} {hosts:?}");
            let centers = (hosts.y + hosts.height / 2.) - (search.y + search.height / 2.);
            assert!((centers * scale).abs() <= 1., "search is off the host row at {scale}×: {search:?} {hosts:?}");
            assert!(active.y - search.y - search.height >= m::TIGHT - 0.5, "the filter crowds search at {scale}×: {search:?} {active:?}");
            let gap = active.y - hosts.y - hosts.height;
            assert!(gap >= m::TIGHT - 0.5, "the filter crowds the host menu at {scale}×: {gap} points");
            for name in ["New Project…", "Hosts…"] {
                let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr(name))).expect("sidebar button");
                assert!(button.y - requests.y - requests.height >= m::TIGHT - 0.5, "the filter crowds {name} at {scale}×");
                assert!(button.y + button.height <= 223. - m::WINDOW_INSET, "{name} at {scale}×: {button:?}");
                assert_eq!(baseline(name), baseline("Open Project"), "{name} at {scale}×");
            }
        }
        window.close();
    }
}
