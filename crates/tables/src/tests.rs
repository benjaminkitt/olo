use std::{fs, sync::atomic::AtomicBool};

use olo_kit::{TextInputEvent, WindowOptions, lint, open_window};

use super::*;

fn at(name: &str) -> Cell {
    formula::address(name).unwrap()
}

fn evaluate(sheet: &Sheet, names: &[&str]) -> Vec<String> {
    let answers = formula::calculate(sheet, &AtomicBool::new(false), |_| {});
    names
        .iter()
        .map(|name| match &answers[&at(name)] {
            Ok(value) => value.display(),
            Err(error) => error.to_string(),
        })
        .collect()
}

#[test]
fn dependent_totals_follow_a_pasted_range_through_undo_and_redo() {
    let mut doc = Document::default();
    let mut sheet = doc.sheet.clone();
    let selection = sheet.paste(at("Z2"), "2\t5\n4\t3\n=SUM(Z2:AA3)\t=ROUND(AVERAGE(Z2:AA3)*$Z$4,1)", None, &mut |_| Ok(())).unwrap();
    doc.changed(sheet, selection, "Paste");
    doc.saved();
    let names = ["Z4", "AA4"];
    assert_eq!(evaluate(&doc.sheet, &names), ["14", "49"]);
    let mut changed = doc.sheet.clone();
    changed.edit(at("Z2"), "6").unwrap();
    doc.changed(changed, selection, "Edit Cell");
    assert_eq!(evaluate(&doc.sheet, &names), ["18", "81"]);
    assert!(doc.dirty());
    doc.undo(selection, false).unwrap();
    assert_eq!(evaluate(&doc.sheet, &names), ["14", "49"]);
    assert!(!doc.dirty());
    doc.undo(selection, true).unwrap();
    assert_eq!(evaluate(&doc.sheet, &names), ["18", "81"]);
    assert!(doc.dirty());
}

#[test]
fn filling_and_copying_adjust_relative_references_without_rewriting_text_or_fixed_addresses() {
    let mut sheet = Sheet::default();
    let mut tick = |_| Ok(());
    sheet.paste(at("A1"), "2\t=IF(A1>0,$A1*A$1,\"A1\")\n5", None, &mut tick).unwrap();
    sheet.fill(Selection { anchor: at("B1"), cursor: at("B2") }, true, &mut tick).unwrap();
    assert_eq!(sheet.text(at("B2")), "=IF(A2>0,$A2*A$1,\"A1\")");
    assert_eq!(evaluate(&sheet, &["B1", "B2"]), ["4", "10"]);
    let text = sheet.copy(Selection::single(at("B2")), &mut tick).unwrap();
    sheet.paste(at("C2"), &text, Some(at("B2")), &mut tick).unwrap();
    assert_eq!(sheet.text(at("C2")), "=IF(B2>0,$A2*B$1,\"A1\")");
    assert_eq!(evaluate(&sheet, &["C2"]), ["20"]);
}

#[test]
fn errors_propagate_to_their_dependents_and_unused_if_branches_are_lazy() {
    let mut sheet = Sheet::default();
    sheet.paste(at("A1"), "=1/0\t=SUM(A1:A2)\t=D1\t=SUM(C1:C2)\t=IF(A2=3,2^3^2,-A1)\n3\t=1+\t=A0\t=SQRT(-1)\t=BAD(2)", None, &mut |_| Ok(())).unwrap();
    let cells = ["A1", "B1", "C1", "D1", "E1", "B2", "C2", "D2", "E2"];
    assert_eq!(evaluate(&sheet, &cells), ["#DIV/0!", "#DIV/0!", "#CYCLE!", "#CYCLE!", "512", "#ERROR!", "#REF!", "#NUM!", "#NAME?"]);
    sheet.edit(at("C1"), "5").unwrap();
    assert_eq!(evaluate(&sheet, &["D1"]), ["#REF!"]);
    sheet.edit(at("C2"), "3").unwrap();
    assert_eq!(evaluate(&sheet, &["D1"]), ["8"]);
}

#[test]
fn csv_save_preserves_blank_rows_multiline_text_and_formulas_and_refuses_a_changed_file() {
    let base = std::env::var_os("TMPDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/var/tmp"));
    let dir = base.join(format!("olo-tables-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("Sales.csv");
    let mut tick = |_| Ok(());
    let sheet = Sheet::from_csv("\u{feff}Name,Value,\r\n\"A, B\",3\r\n\r\n\"Two\n\"\"lines\"\"\",=SUM(B2:B3)\r\n", &mut tick).unwrap();
    storage::save(&path, None, &sheet, &mut tick).unwrap();
    let (mut read, stamp) = storage::open(&path, &mut tick).unwrap();
    assert_eq!(read.text(at("A2")), "A, B");
    assert_eq!(read.text(at("A4")), "Two\n\"lines\"");
    assert_eq!(read.text(at("B4")), "=SUM(B2:B3)");
    assert_eq!(evaluate(&read, &["B4"]), ["3"]);
    assert!(read.csv().starts_with("Name,Value,\n"));
    read.edit(at("B3"), "40").unwrap();
    let stamp = storage::save(&path, Some(stamp), &read, &mut tick).unwrap();
    let (saved, _) = storage::open(&path, &mut tick).unwrap();
    assert_eq!(evaluate(&saved, &["B4"]), ["43"]);
    fs::write(&path, "New data\n").unwrap();
    assert!(storage::save(&path, Some(stamp), &sheet, &mut tick).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "New data\n");
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn typing_in_the_grid_commits_on_tab_and_return_and_escape_keeps_the_original_cell() {
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 480., 260.), Workspace::new);
    let type_text = |text: &'static str| lint::drawn(&window, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    let key = |name: &'static str| lint::drawn(&window, move |cx| cx.headless_key(name)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    let blocked = || lint::drawn(&window, |cx| cx.update_main_view(|view: &mut Workspace, cx| view.session_blocked(cx)).unwrap());
    assert!(!blocked());
    type_text("draft");
    assert!(blocked());
    key("escape");
    assert!(!blocked());
    type_text("21");
    key("tab");
    assert!(blocked());
    type_text("=A1*2");
    key("enter");
    key("up");
    type_text("1");
    key("escape");
    lint::until_drawn(&window, "the formula result", |view, _| view.calculating.is_none());
    let cells = lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    window.close();
    let cell = |name: &str| cells.iter().find(|n| n.role == "Cell" && n.name.as_deref() == Some(name)).unwrap();
    assert_eq!(cell("A1").value.as_deref(), Some("21"));
    assert_eq!(cell("B1").value.as_deref(), Some("42"));
    assert_eq!(cell("B1").selected, Some(true));
}

#[test]
fn grid_and_scrollbars_touch_the_frame_after_live_scale_changes() {
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 481., 261.), Workspace::new);
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the new sheet scale", move |_, cx| cx.scale_factor() == scale);
        let nodes = lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let grid = nodes.iter().find(|n| n.role == "Table").unwrap();
        let right = nodes.iter().find(|n| n.role == "ScrollBar" && n.height > n.width).unwrap();
        let bottom = nodes.iter().find(|n| n.role == "ScrollBar" && n.width > n.height).unwrap();
        let device = |x: f32| (x * scale).round() as i32;
        assert_eq!(device(grid.x + grid.width), device(right.x), "{scale}×");
        assert_eq!(device(grid.y + grid.height), device(bottom.y), "{scale}×");
        let fills = lint::drawn(&window, olo_kit::review::drawn_fills);
        let vertical = || fills.iter().map(|f| f.rect).filter(|r| r.width() <= 1.01 && r.height() > grid.height);
        let horizontal = || fills.iter().map(|f| f.rect).filter(|r| r.height() <= 1.01 && r.width() > grid.width);
        assert!(vertical().any(|r| device(r.right()) == device(grid.x)), "left edge at {scale}×");
        assert!(horizontal().any(|r| device(r.bottom()) == device(grid.y)), "top edge at {scale}×");
        assert!(vertical().any(|r| device(r.left()) == device(right.x + right.width)), "right edge at {scale}×");
        assert!(horizontal().any(|r| device(r.top()) == device(bottom.y + bottom.height)), "bottom edge at {scale}×");
    }
    window.close();
}
