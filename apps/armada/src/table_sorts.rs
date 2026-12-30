//! The window's tables, sorted by a click on a column's title (request 99).

use super::*;
use crate::projects::test_host::{WAIT, ask};
use olo_kit::{MouseButton, point, px};
use olo_kit_base::commands::UiNode;

/// A table of the window's as the test drives it: the tab it is on, the title clicked
/// (the `nth` of that title down the tab, from 0), the row chosen (by its first cell's
/// words), and its rows' first cells once the title is clicked, and twice.
struct Table {
    tab: MainTab,
    title: &'static str,
    nth: usize,
    chosen: &'static str,
    once: &'static [&'static str],
    twice: &'static [&'static str],
}

/// Each table a person sorts in the window, by a column whose order means something of
/// its own: names, a state by how much it wants the person, a time, an owner's handle
/// with numbers in it (none last either way), numbers in a pin's table.
const TABLES: [Table; 5] = [
    Table { tab: MainTab::TokenPool, title: "Program", nth: 0, chosen: "Antigravity", once: &["Antigravity", "Claude Code", "Codex", "Pi"], twice: &["Pi", "Codex", "Claude Code", "Antigravity"] },
    // (Signed out first, out of quota, ready, paused last.)
    Table { tab: MainTab::TokenPool, title: "Status", nth: 1, chosen: "Work", once: &["Home", "Lab", "Work", "Spare"], twice: &["Spare", "Work", "Lab", "Home"] },
    Table { tab: MainTab::Vault, title: "Added", nth: 0, chosen: "GitHub", once: &["build server", "Mail", "GitHub"], twice: &["GitHub", "Mail", "build server"] },
    Table {
        tab: MainTab::Board,
        title: "Owner",
        nth: 0,
        chosen: "Review the docs",
        once: &["Review the docs", "Fix the hook", "Write the release notes", "Decide the name"],
        twice: &["Write the release notes", "Fix the hook", "Review the docs", "Decide the name"],
    },
    // (-3, 1.25, 1.5: as numbers, where words would have 1.5 before 1.25.)
    Table { tab: MainTab::Pins, title: "Load", nth: 0, chosen: "web-9", once: &["web-9", "db", "web-10"], twice: &["web-10", "db", "web-9"] },
];

/// The window as it was left (`saved`), showing made-up programs, pool accounts, Vault
/// items, Status entries and a pin with a table.
fn open(saved: Option<SavedWindowState>, width: f32) -> olo_kit::WindowHandle<ArmadaApp> {
    olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", width, 800.0), move |cx| {
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(saved, config, cx);
        // (With no host, marked as connecting: its tabs are shown, not the alert that nothing is.)
        app.connecting = true;
        app.active_tree = Some("t".into());
        app.providers = crate::providers::PROGRAMS
            .iter()
            .map(|cli| {
                serde_json::from_value(serde_json::json!({
                    "cli": cli, "display_name": cli.display_name(), "supports_pool": false, "use_token_pool": false,
                    "cli_available": true, "direct_signed_in": true, "direct_email": "dana@example.com", "skills": "current",
                }))
                .unwrap()
            })
            .collect();
        let account = |id: &str, status: &str| {
            serde_json::from_value(serde_json::json!({ "id": id, "provider": "claude", "label": id, "enabled": true, "priority": 0, "status": status, "requests_hour": 3, "tokens_today": 41_000 }))
                .unwrap()
        };
        app.pool = PoolStatus { running: true, accounts: vec![account("Work", "healthy"), account("Home", "signed out"), account("Lab", "limited"), account("Spare", "paused")], ..Default::default() };
        let item =
            |title: &str, added: i64| serde_json::json!({ "item_id": title, "tree_id": "t", "title": title, "category": "login", "created_by": "dana", "created_at": added, "updated_at": added });
        app.vault = serde_json::from_value(
            serde_json::json!({ "tree_id": "t", "owner_handle": "dana", "items": [item("GitHub", 3_000), item("build server", 1_000), item("Mail", 2_000)], "shared_with_project": true }),
        )
        .unwrap();
        app.vault_changed();
        let entry = |text: &str, section: BoardSection, owner: Option<&str>, at: i64| BoardEntry {
            id: text.into(),
            tree_id: "t".into(),
            section,
            text: text.into(),
            owner: owner.map(Into::into),
            updated_by: "dana".into(),
            updated_at: at,
            updated_by_person: None,
            updated_by_known: None,
        };
        app.board = vec![
            entry("Write the release notes", BoardSection::Doing, Some("c-2"), 5),
            entry("Fix the hook", BoardSection::Next, Some("b-10"), 4),
            entry("Review the docs", BoardSection::BlockedOn, Some("b-9"), 3),
            entry("Decide the name", BoardSection::DecisionsForOwner, None, 2),
        ];
        app.pins_came(vec![loads()], cx);
        app
    })
}

/// Project "t"'s pin "loads": a table of hosts and their loads, Load as narrow as its agent
/// gave it (as a burndown's "Points" is).
fn loads() -> olo_armada_proto::PinInfo {
    let view = serde_json::json!({ "type": "table", "columns": ["Host", { "title": "Load", "width": 44, "align": "right" }], "rows": [["web-10", "1.5"], ["web-9", "-3"], ["db", "1.25"]] });
    serde_json::from_value(
        serde_json::json!({ "tree_id": "t", "name": "loads", "title": "Loads", "owner": "b-x", "view": view, "data": null, "created_at": 1, "updated_at": 1, "data_updated_at": 1, "wide": true }),
    )
    .unwrap()
}

/// The window's agent nodes, once it has drawn what it was last told.
fn nodes(window: &olo_kit::WindowHandle<ArmadaApp>) -> Vec<UiNode> {
    ask(window, |_, _| ());
    olo_kit::lint::nodes(window)
}

fn middle(n: &UiNode) -> olo_kit::Point<olo_kit::Pixels> {
    point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0))
}

/// The title of `table` clicked, and its table's rows top to bottom (under the title, above
/// the next table's, across its column): each its first cell's words and its node.
fn rows(nodes: &[UiNode], table: &Table) -> (UiNode, Vec<(String, UiNode)>) {
    let mut titles: Vec<&UiNode> = nodes.iter().filter(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some(table.title)).collect();
    titles.sort_by(|a, b| a.y.total_cmp(&b.y));
    let title = (*titles.get(table.nth).unwrap_or_else(|| panic!("no title {} among {titles:?}", table.title))).clone();
    let top = title.y + title.height;
    let next = nodes.iter().filter(|n| n.role == "ColumnHeader" && n.y > top).map(|n| n.y).fold(f32::INFINITY, f32::min);
    let mut rows: Vec<(String, UiNode)> = nodes
        .iter()
        .filter(|n| n.role == "Row" && n.y >= top - 0.5 && n.y < next && n.x <= title.x && title.x < n.x + n.width)
        .map(|n| (n.name.clone().unwrap_or_default().split("  ").next().unwrap_or_default().to_owned(), n.clone()))
        .collect();
    rows.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
    (title, rows)
}

/// A press and release of the left button at `at`, as a person's click.
fn click(window: &olo_kit::WindowHandle<ArmadaApp>, at: olo_kit::Point<olo_kit::Pixels>) {
    let queued = |rx: std::sync::mpsc::Receiver<()>| rx.recv_timeout(WAIT).expect("the display thread takes it");
    queued(ask(window, move |_, cx| cx.headless_move(at, None, Default::default())));
    queued(ask(window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)));
    queued(ask(window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)));
}

/// A table's rows by their first cells, the one selected, and how its title says it is
/// sorted ("ascending", "descending"; none where it isn't sorted by it).
fn shown(window: &olo_kit::WindowHandle<ArmadaApp>, table: &Table) -> (Vec<String>, Option<String>, Option<String>) {
    let (title, rows) = rows(&nodes(window), table);
    let chosen = rows.iter().find(|(_, n)| n.selected == Some(true)).map(|(name, _)| name.clone());
    (rows.into_iter().map(|(name, _)| name).collect(), chosen, title.value.filter(|_| title.selected == Some(true)))
}

/// Each of the window's tables a person sorts (Providers' programs and the pool's
/// accounts, the Vault, Status's list, a pin's table) is sorted by the column whose title
/// is clicked, as a person means it, the arrow on that title; turned by a second click;
/// the row chosen is still chosen, wherever it is now; and the window opened again (as
/// after an upgrade or an in-place reload) shows each as it was left. (Fault: every one of them
/// took the click, drew its arrow and left its rows as they were. Ben, 2026-12-10:
/// "sorting doesn't work in the providers tab table list either".)
#[test]
fn ui_lint_each_table_sorts_by_the_title_clicked_and_is_kept_so() {
    let _lint = olo_kit::lint::Lint::new();
    let window = open(None, 1200.0);
    for table in &TABLES {
        let tab = table.tab;
        ask(&window, move |app, cx| {
            app.tab = tab;
            cx.invalidate();
        });
        let (title, rows) = rows(&nodes(&window), table);
        assert!(title.clickable, "{}'s title takes no click", table.title);
        let row = rows.iter().find(|(name, _)| name == table.chosen).unwrap_or_else(|| panic!("no row {} under {}: {rows:?}", table.chosen, table.title));
        click(&window, middle(&row.1));
        let chosen = Some(table.chosen.to_owned());
        let said = |names: &[&str], way: &str| (names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(), chosen.clone(), Some(way.to_owned()));
        click(&window, middle(&title));
        assert_eq!(shown(&window, table), said(table.once, "ascending"), "{} clicked", table.title);
        click(&window, middle(&title));
        assert_eq!(shown(&window, table), said(table.twice, "descending"), "{} clicked twice", table.title);
        // On a page with two tables the command belongs to the one we clicked.
        ask(&window, |app, cx| app.command("page.sort", cx));
        let (header, _) = self::rows(&nodes(&window), table);
        assert!(header.focused, "Sort by Column missed {}", table.title);
        ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(WAIT).unwrap();
        assert_eq!(shown(&window, table), said(table.twice, "descending"), "{} after Escape", table.title);
    }
    let saved: SavedWindowState = serde_json::from_str(&ask(&window, |app, cx| app.save_state(cx)).unwrap()).unwrap();
    window.close();

    let window = open(Some(saved), 1200.0);
    for table in &TABLES {
        let tab = table.tab;
        ask(&window, move |app, cx| {
            app.tab = tab;
            cx.invalidate();
        });
        let (names, _, way) = shown(&window, table);
        assert_eq!((names, way), (table.twice.iter().map(|n| (*n).to_owned()).collect(), Some("descending".to_owned())), "{} as it was left", table.title);
    }
    window.close();
}

/// Where [`ui_lint_each_tables_titles_stand_whole_sorted_by_them`] is run again in a language.
const IN_LANGUAGE: &str = "OLO_ARMADA_TEST_TITLES_IN_LANGUAGE";

/// Each title of the window's tables that sorts (Providers' programs and the pool's
/// accounts, the Vault, Status's list, a pin's table), its list sorted by it, is drawn
/// whole, bold with the arrow beside it, in each of Olo's languages, in a wide window and a
/// narrow one. Each language in a run of this test of its own: the language is the whole
/// program's, and the tests beside it read English meanwhile. (Fault: sorted by them, the
/// pool's "Req/hr" read "Req…" and a pin's "Points", 56 points wide, "Poi…": request 99.)
#[test]
fn ui_lint_each_tables_titles_stand_whole_sorted_by_them() {
    const TEST: &str = "table_sorts::ui_lint_each_tables_titles_stand_whole_sorted_by_them";
    let invocation = crate::test_invocation::Invocation { marker: "OLO_ARMADA_TEST_TITLES_PARENT", test: TEST, args: &["--exact", TEST, "--nocapture", "--test-threads=1"] };
    if invocation.is_child() {
        return titles_whole_in(&std::env::var(IN_LANGUAGE).unwrap());
    }
    let me = std::env::current_exe().expect("the test's own program");
    let failed: Vec<String> = olo_kit::words::LANGUAGES
        .iter()
        .filter_map(|language| {
            let run = invocation
                .prepare(&mut std::process::Command::new(&me))
                .env(IN_LANGUAGE, language.code)
                // (Else the kit takes the settings' language as a window opens.)
                .env("OLO_LANGUAGE", language.code)
                .output()
                .expect("the test run again");
            let said = String::from_utf8_lossy(&run.stderr).into_owned();
            if !run.status.success() {
                let failure = said.lines().skip_while(|l| !l.contains("panicked")).skip(1).take(2).collect::<Vec<_>>().join(" ");
                return Some(format!("{}: {}", language.code, failure.chars().take(600).collect::<String>()));
            }
            // (Its proof that it drew: a run that matched no test ran nothing and passed.)
            let drew = said.lines().any(|l| l.starts_with(&format!("NOTICE {}:", language.code)));
            (!drew).then(|| format!("{}: drew nothing (no test ran by the name it was asked for)", language.code))
        })
        .collect();
    assert!(failed.is_empty(), "{} of {} languages:\n{}", failed.len(), olo_kit::words::LANGUAGES.len(), failed.join("\n"));
}

/// [`ui_lint_each_tables_titles_stand_whole_sorted_by_them`] in `code`'s words.
fn titles_whole_in(code: &str) {
    let _lint = olo_kit::lint::Lint::new();
    olo_kit::words::set(code);
    assert_eq!(olo_kit::words::current().code, code, "not drawn in {code}");
    let (mut sorted, mut cut) = (0, Vec::new());
    for width in [1200.0, 640.0] {
        let window = open(None, width);
        for tab in [MainTab::TokenPool, MainTab::Vault, MainTab::Board, MainTab::Pins] {
            ask(&window, move |app, cx| {
                app.tab = tab;
                cx.invalidate();
            });
            for title in nodes(&window).into_iter().filter(|n| n.role == "ColumnHeader" && n.clickable) {
                click(&window, middle(&title));
                // (Drawn sorted by it, then asked what it cut.)
                ask(&window, |_, _| ());
                let name = title.name.clone().unwrap_or_default();
                if ask(&window, |_, cx| cx.cut_texts()).iter().any(|(_, whole)| whole.as_ref() == name) {
                    cut.push(format!("{name:?} at {width}"));
                }
                sorted += 1;
            }
        }
        window.close();
    }
    eprintln!("NOTICE {code}: sorted by {sorted} titles");
    assert!(sorted >= 20, "{code}: sorted by only {sorted} titles");
    assert!(cut.is_empty(), "{code}: cut, sorted by them: {}", cut.join(", "));
}

/// A pin's table's sort goes with the pin: once the project's pins come without it, the
/// window keeps nothing of it, and a new pin of the same name shows its rows as its agent
/// gave them. Another project's pin's sort, which the window can't see gone, is kept.
/// (Request 99: a removed pin's sort stayed for good, the saved state growing by one for
/// each pin table ever sorted, and a new pin of its name came sorted by a column nobody
/// clicked for it.)
#[test]
fn ui_lint_a_pin_gone_takes_its_tables_sort_with_it() {
    let _lint = olo_kit::lint::Lint::new();
    let mut saved = SavedWindowState::default();
    saved.table_sorts.insert("pin/u/loads/table-1".into(), ("Load".into(), true));
    let window = open(Some(saved), 1200.0);
    ask(&window, |app, cx| {
        app.tab = MainTab::Pins;
        cx.invalidate();
    });
    let load = &TABLES[4];
    let (title, _) = rows(&nodes(&window), load);
    click(&window, middle(&title));
    let kept = || {
        let saved: SavedWindowState = serde_json::from_str(&ask(&window, |app, cx| app.save_state(cx)).unwrap()).unwrap();
        saved.table_sorts.into_keys().filter(|id| id.starts_with("pin/")).map(|id| id.split('\0').next().unwrap().to_owned()).collect::<Vec<_>>()
    };
    assert_eq!(kept(), ["pin/t/loads/table-1", "pin/u/loads/table-1"], "sorted, beside another project's");
    // (Each as the host's pins come: drawn again after, as `PinsUpdated` has them.)
    let came = |pins: Vec<olo_armada_proto::PinInfo>| {
        ask(&window, move |app, cx| {
            app.pins_came(pins, cx);
            cx.invalidate();
        })
    };
    ask(&window, |app, cx| {
        app.pins_replaced(Vec::new(), cx);
        cx.invalidate();
    });
    came(vec![loads()]);
    assert_eq!(kept(), ["pin/t/loads/table-1", "pin/u/loads/table-1"], "a refused listing dropped the current table's sort");
    came(Vec::new());
    assert_eq!(kept(), ["pin/u/loads/table-1"], "the pin gone, its sort gone; the other project's kept");
    came(vec![loads()]);
    let (names, _, way) = shown(&window, load);
    assert_eq!((names, way), (vec!["web-10".to_owned(), "web-9".into(), "db".into()], None), "a new pin of its name, as its agent gave it");
    let (title, _) = rows(&nodes(&window), load);
    click(&window, middle(&title));
    let mut changed = loads();
    changed.updated_at += 1;
    came(vec![changed.clone()]);
    assert_eq!(shown(&window, load).2.as_deref(), Some("ascending"), "an ordinary update dropped the sort");
    changed.created_at = changed.updated_at;
    came(vec![changed]);
    assert_eq!(shown(&window, load).2, None, "one listing replaced the pin but kept its sort");
    window.close();

    // Before pins carried their creation time in the saved sort, the
    // table was identified by project, pin name and position alone.
    let mut older = SavedWindowState::default();
    older.table_sorts.insert("pin/t/loads/table-1".into(), ("Load".into(), false));
    let window = open(Some(older), 1200.0);
    ask(&window, |app, cx| {
        app.tab = MainTab::Pins;
        cx.invalidate();
    });
    assert_eq!(shown(&window, load).2.as_deref(), Some("descending"));
    window.close();
}
