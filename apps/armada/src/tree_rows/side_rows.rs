//! The sidebar's pages and its agents read and work as one list: one selection and one
//! band, the arrow keys through both, and one Tab stop.
use super::*;
use crate::projects::test_host::{press_key, project};
use olo_kit::widgets::sidebar;
use olo_kit_base::commands::UiNode;
use olo_kit_base::layout_review::{Fill, pos2};

/// A window on a host with project `t` in front and its two agents, `lead` shown.
fn two_agents() -> WindowHandle<ArmadaApp> {
    let window = files_window();
    // (Agent Screens, one of the pages the arrow keys pass, asks the host's account whether
    // screens are set up there: not yet, this one answers.)
    let sock = crate::test_dir::nowhere();
    crate::transport::test_roads::shell_answers(&sock, |_| (true, "none\n".into()));
    connect_files(&window, "side-rows", sock, false);
    ask(&window, |app, cx| {
        app.active_tree = Some("t".into());
        app.trees = vec![project("t", "Shop", 2)];
        app.agents = vec![agent("lead", AgentState::Working), agent("builder", AgentState::Idle)];
        app.message(Msg::ShowAgent("lead".into()), cx);
    });
    window
}

/// The sidebar's row agents read as `name`: a page (a "ListItem") or an agent (a "Row", by
/// its handle).
fn side_row(window: &WindowHandle<ArmadaApp>, name: &str) -> UiNode {
    ask(window, |_, _| ());
    let nodes = olo_kit::lint::nodes(window);
    let found = nodes.iter().find(|n| match n.role.as_str() {
        "ListItem" => n.name.as_deref() == Some(name),
        "Row" => n.name.as_deref().and_then(|said| said.split(' ').next()) == Some(name),
        _ => false,
    });
    found.cloned().unwrap_or_else(|| panic!("no row {name}: {:?}", nodes.iter().filter(|n| matches!(n.role.as_str(), "ListItem" | "Row")).map(|n| n.name.clone()).collect::<Vec<_>>()))
}

#[test]
fn a_missing_transcript_and_a_different_conversation_have_distinct_warnings() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("resume");
    let store = olo_armada_core::conversations::Store::of(&dir, "/studio", &Default::default(), &dir.join("reads"));
    let missing = olo_armada_core::harness::verify_resume_wrote(CliKind::Claude, &store, "/studio", "original", 0).unwrap_err();
    let window = two_agents();
    ask(&window, move |app, cx| {
        let mut lead = agent("lead", missing);
        lead.lineage.conversation_id = Some("original".into());
        let mut builder = agent("builder", AgentState::ResumeMismatch { expected: "previous".into(), actual: "current".into() });
        builder.lineage.conversation_id = Some("current".into());
        app.agents = vec![lead, builder];
        cx.invalidate();
    });
    let uncertain = side_row(&window, "lead").name.unwrap();
    let changed = side_row(&window, "builder").name.unwrap();
    window.close();
    assert!(uncertain.contains(olo_kit::words::tr("Its conversation may have changed")), "{uncertain}");
    assert!(changed.contains(olo_kit::words::tr("Resumed another conversation")), "{changed}");
}

/// A press on the sidebar's row `name`, as a person makes it.
fn press_row(window: &WindowHandle<ArmadaApp>, name: &str) {
    press_node(window, &side_row(window, name));
}

/// A press in the middle of what agents read as `row`.
fn press_node(window: &WindowHandle<ArmadaApp>, row: &UiNode) {
    let at = point(px(row.x + row.width / 2.), px(row.y + row.height / 2.));
    ask(window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).expect("the display thread takes the move");
    for down in [true, false] {
        ask(window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).expect("the display thread takes the button");
    }
    ask(window, |_, _| ());
}

/// The page shown, the agent whose row the tree has selected, and whether the tree has the
/// keyboard.
fn here(window: &WindowHandle<ArmadaApp>) -> (MainTab, Option<String>, bool) {
    ask(window, |_, _| ());
    ask(window, |app, cx| {
        let agent = app.agent_list.state().single().and_then(|i| app.side_rows.get(i)).and_then(|r| r.key.as_agent().map(str::to_owned));
        (app.tab, agent, app.agent_list.is_focused(cx))
    })
}

/// The agents in the order the tree lists them.
fn listed(window: &WindowHandle<ArmadaApp>) -> Vec<String> {
    ask(window, |_, _| ());
    ask(window, |app, _| app.side_rows.iter().filter_map(|r| r.key.as_agent().map(str::to_owned)).collect())
}

/// A chosen page and a chosen agent are banded alike: from the same edge to the same edge
/// in the same colour, with the keyboard and without it, each band as tall as its row, and
/// one of them at a time. (The agents were a list in a well of its own under the pages,
/// inset from them, whose selection stayed lit on every page beside the page's own.)
#[test]
fn a_chosen_page_and_a_chosen_agent_are_banded_alike() {
    let _lint = olo_kit::lint::Lint::new();
    let window = two_agents();
    // (The band behind row `name`, the keyboard in its list or nowhere: the fill as tall
    // as the row that holds its middle.)
    let band = |name: &str, keys: bool| -> Option<Fill> {
        let row = side_row(&window, name);
        let page = row.role == "ListItem";
        ask(&window, move |app, cx| {
            match (keys, page) {
                (false, _) => cx.blur(),
                (true, true) => sidebar::focus(cx, shell::PAGES),
                (true, false) => app.agent_list.focus(cx),
            }
            cx.invalidate();
        });
        let middle = pos2(row.x + row.width / 2., row.y + row.height / 2.);
        let fills = olo_kit::lint::drawn(&window, olo_kit::review::drawn_fills);
        fills.into_iter().find(|f| f.rect.contains(middle) && (f.rect.height() - row.height).abs() < 0.6 && f.rect.width() > row.width / 2.)
    };
    let selected = |name: &str| side_row(&window, name).selected;
    for scale in [1.0f32, 2.0] {
        let began = std::time::Instant::now();
        while !ask(&window, move |_, cx| {
            cx.set_headless_scale(scale);
            cx.invalidate();
            cx.scale_factor() == scale
        }) {
            assert!(began.elapsed() < WAIT, "{scale}×: never taken");
        }
        press_row(&window, "lead");
        assert_eq!((selected("lead"), selected("Status")), (Some(true), Some(false)), "{scale}×: an agent chosen");
        let agent = [false, true].map(|keys| band("lead", keys).unwrap_or_else(|| panic!("{scale}×: the chosen agent has no band")));
        assert!(band("Status", false).is_none(), "{scale}×: a page is banded with an agent chosen");
        press_row(&window, "Status");
        assert_eq!((selected("lead"), selected("Status")), (Some(false), Some(true)), "{scale}×: a page chosen");
        let page = [false, true].map(|keys| band("Status", keys).unwrap_or_else(|| panic!("{scale}×: the chosen page has no band")));
        assert!(band("lead", false).is_none(), "{scale}×: an agent is banded with a page chosen");
        for (keys, (page, agent)) in page.iter().zip(&agent).enumerate() {
            let said = format!("{scale}×, keyboard {keys}: the page's band is {page:?}, the agent's {agent:?}");
            assert!((page.rect.left() - agent.rect.left()).abs() < 0.01 && (page.rect.right() - agent.rect.right()).abs() < 0.01, "{said}");
            assert_eq!(page.color, agent.color, "{said}");
            assert!((page.rect.height() - sidebar::ROW).abs() < 0.01 && (agent.rect.height() - sidebar::TWO_LINE_ROW).abs() < 0.01, "{said}");
        }
        assert_ne!(page[0].color, page[1].color, "{scale}×: the band says nothing of the keyboard");
    }
    window.close();
}

/// The arrow keys go down the pages and on into the agents, and back up, with no stop
/// between them: each press shows the next row's page or agent, and the keyboard is in the
/// list that has the selection. (They were two lists with a Tab stop each: ↓ on the last
/// page went nowhere.)
#[test]
fn the_arrow_keys_cross_between_the_pages_and_the_agents() {
    use MainTab::*;
    let _lint = olo_kit::lint::Lint::new();
    let window = two_agents();
    let agents = listed(&window);
    assert_eq!(agents.len(), 2, "{agents:?}");
    press_row(&window, "Status");
    ask(&window, |_, cx| sidebar::focus(cx, shell::PAGES));
    let page = |tab: MainTab| (tab, None, false);
    let on = |i: usize| (Agent, Some(agents[i].clone()), true);
    let mut seen = Vec::new();
    for key in ["down"; 9].into_iter().chain(["up"; 9]) {
        press_key(&window, key);
        seen.push(here(&window));
    }
    let down = [page(Pins), page(Activity), page(Vault), page(Integrations), page(TokenPool), page(Screens), on(0), on(1), on(1)];
    let up = [on(0), page(Screens), page(TokenPool), page(Integrations), page(Vault), page(Activity), page(Pins), page(Board), page(Board)];
    assert_eq!(seen, [down, up].concat());
    window.close();
}

/// Tab stops once at the sidebar's rows, in the list that has the selection. (Tab from the
/// chosen page went into the agents' list, where nothing was chosen: the page lost its
/// keyboard colour and nothing showed where the keyboard was.)
#[test]
fn tab_stops_once_at_the_sidebars_rows() {
    let _lint = olo_kit::lint::Lint::new();
    let window = two_agents();
    press_row(&window, "Status");
    ask(&window, |_, cx| sidebar::focus(cx, shell::PAGES));
    press_key(&window, "tab");
    assert_eq!(here(&window), (MainTab::Board, None, false), "Tab from the chosen page stopped in the agents");
    // From the stop before the rows, with an agent shown: straight to its row.
    ask(&window, |_, cx| sidebar::focus(cx, shell::PAGES));
    press_key(&window, "shift-tab");
    ask(&window, |app, cx| {
        app.choose_agent("lead".into());
        app.tab = MainTab::Agent;
        cx.invalidate();
    });
    press_key(&window, "tab");
    assert_eq!(here(&window), (MainTab::Agent, Some("lead".into()), true), "Tab passed the row of the agent shown");
    window.close();
}

/// When the sidebar and page share the window one at a time, pressing the already chosen
/// page's row switches back to that page. (The chosen row's press gave the keyboard to the
/// page and left the sidebar over it.)
#[test]
fn a_press_on_the_chosen_page_shows_it_where_the_sidebar_stands_alone() {
    let _lint = olo_kit::lint::Lint::new();
    let window = two_agents();
    press_row(&window, "Status");
    let narrow = olo_kit::size(px(407.), px(750.));
    ask(&window, move |_, cx| cx.resize_window(narrow));
    let began = std::time::Instant::now();
    while !ask(&window, move |_, cx| cx.viewport_size() == narrow && !cx.resize_pending()) {
        assert!(began.elapsed() < WAIT, "the window never came to 407 points wide");
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    ask(&window, |_, _| ());
    assert!(ask(&window, |app, _| app.side_pane.alone() && !app.side_pane.showing()), "at 407 points the page doesn't show alone");
    let back = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Show Agents")).expect("the page has no way back to the sidebar");
    press_node(&window, &back);
    assert!(ask(&window, |app, _| app.side_pane.showing()), "Show Agents left the page in front");
    assert_eq!(side_row(&window, "Status").selected, Some(true), "the page shown isn't the row chosen");
    press_row(&window, "Status");
    assert!(ask(&window, |app, _| app.tab == MainTab::Board && !app.side_pane.showing()), "a press on the chosen page left the sidebar over it");
    window.close();
}

/// ↓ from the last page shows the first agent's row wherever the agents' list was
/// scrolled to. (The row was chosen and its agent shown with the row out of sight above.)
#[test]
fn down_from_the_last_page_shows_the_first_agents_row() {
    let _lint = olo_kit::lint::Lint::new();
    let window = two_agents();
    ask(&window, |app, cx| {
        app.agents = (0..40).map(|i| agent(&format!("agent-{i:02}"), AgentState::Idle)).collect();
        cx.invalidate();
    });
    let first = listed(&window)[0].clone();
    press_row(&window, "Status");
    ask(&window, |app, cx| {
        app.agent_list.scroll_to_end(cx);
        sidebar::focus(cx, shell::PAGES);
        cx.invalidate();
    });
    // (A list draws, and agents read, only the rows near what it shows.)
    let in_sight = |name: &str| {
        ask(&window, |_, _| ());
        let rows = ask(&window, |app, _| app.agent_list.rows_bounds());
        let row = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Row" && n.name.as_deref().and_then(|said| said.split(' ').next()) == Some(name));
        row.is_some_and(|row| !row.offscreen && px(row.y) >= rows.top() && px(row.y + row.height) <= rows.bottom())
    };
    assert!(!in_sight(&first), "40 agents fit the list: nothing to scroll back to");
    press_key(&window, "end");
    assert_eq!(here(&window), (MainTab::Screens, None, false), "End in the pages");
    press_key(&window, "down");
    assert_eq!(here(&window), (MainTab::Agent, Some(first.clone()), true), "↓ from the last page");
    assert!(in_sight(&first), "the first agent's row is chosen out of sight");
    window.close();
}

/// The eighth place brings back the row of the agents' list shown last, a file manager as
/// an agent: by its command and by Focus Agent Tree, Files is in front again with its row
/// chosen. (The book said the agent came back, which would put the file manager away.)
#[test]
fn the_file_manager_shown_last_comes_back_from_status() {
    use crate::sidebar_filter::RowKey;
    let _lint = olo_kit::lint::Lint::new();
    let window = two_agents();
    ask(&window, |app, cx| app.message(Msg::NewFileManager, cx));
    // (The page in front, whether a file manager is what the Agent page shows, and whether
    // its row is the tree's chosen one.)
    let front = |window: &WindowHandle<ArmadaApp>| {
        ask(window, |_, _| ());
        ask(window, |app, _| {
            let row = app.agent_list.state().single().and_then(|i| app.side_rows.get(i)).is_some_and(|r| matches!(r.key, RowKey::Files(_)));
            (app.tab, app.shown_file_manager().is_some(), row)
        })
    };
    assert_eq!(front(&window), (MainTab::Agent, true, true), "a new file manager isn't shown");
    for command in ["tab.agent", "focus.tree"] {
        press_row(&window, "Status");
        assert_eq!(front(&window), (MainTab::Board, true, false), "on Status the file manager is kept, with no row of the tree chosen");
        assert!(ask(&window, move |app, cx| app.command(command, cx)), "{command} isn't a command");
        assert_eq!(front(&window), (MainTab::Agent, true, true), "{command} did not bring the file manager back");
    }
    window.close();
}
