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
    let mut sheet = doc.sheet().clone();
    let selection = sheet.paste(at("Z2"), "2\t5\n4\t3\n=SUM(Z2:AA3)\t=ROUND(AVERAGE(Z2:AA3)*$Z$4,1)", None, &mut |_| Ok(())).unwrap();
    doc.changed(sheet, selection, "Paste", selection);
    doc.saved();
    let names = ["Z4", "AA4"];
    assert_eq!(evaluate(doc.sheet(), &names), ["14", "49"]);
    let mut changed = doc.sheet().clone();
    changed.edit(at("Z2"), "6").unwrap();
    doc.changed(changed, selection, "Edit Cell", Selection::single(at("Z2")));
    assert_eq!(evaluate(doc.sheet(), &names), ["18", "81"]);
    assert!(doc.dirty());
    doc.undo(selection, false).unwrap();
    assert_eq!(evaluate(doc.sheet(), &names), ["14", "49"]);
    assert!(!doc.dirty());
    doc.undo(selection, true).unwrap();
    assert_eq!(evaluate(doc.sheet(), &names), ["18", "81"]);
    assert!(doc.dirty());
}

#[test]
fn filling_and_copying_adjust_relative_references_without_rewriting_text_or_fixed_addresses() {
    let mut sheet = Sheet::default();
    let mut tick = |_| Ok(());
    sheet.paste(at("A1"), "2\t=IF(A1>0,$A1*A$1,\"A1\")\n5", None, &mut tick).unwrap();
    data::fill(&mut sheet, &Results::new(), range("B1", "B2"), data::Fill::Down, &mut tick).unwrap();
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
    storage::save(&path, None, &Workbook::single(sheet), &mut tick).unwrap();
    let (mut book, stamp, _) = storage::open(&path, &mut tick).unwrap();
    let read = book.sheet_mut();
    assert_eq!(read.text(at("A2")), "A, B");
    assert_eq!(read.text(at("A4")), "Two\n\"lines\"");
    assert_eq!(read.text(at("B4")), "=SUM(B2:B3)");
    assert_eq!(evaluate(read, &["B4"]), ["3"]);
    assert!(read.csv().starts_with("Name,Value,\n"));
    read.edit(at("B3"), "40").unwrap();
    let stamp = storage::save(&path, Some(stamp), &book, &mut tick).unwrap();
    let (saved, _, _) = storage::open(&path, &mut tick).unwrap();
    assert_eq!(evaluate(saved.sheet(), &["B4"]), ["43"]);
    fs::write(&path, "New data\n").unwrap();
    assert!(storage::save(&path, Some(stamp), &saved, &mut tick).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "New data\n");
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn saving_a_tsv_from_tracker_keeps_tabs_formulas_and_blank_rows_in_the_original_file() {
    let _lint = lint::Lint::new();
    let base = std::env::var_os("TMPDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/var/tmp"));
    let dir = base.join(format!("olo-tables-tsv-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("Orders.TSV");
    fs::write(&path, "Name\tUnits\tTotal\t\r\nBay, north\t3\t=B2*2\r\n\r\n\"Bay\tsouth\"\t4\t=B4*2\r\n\"Two\n\"\"lines\"\"\"\t7\r\n").unwrap();
    let window = open_window(WindowOptions::new("Tables", 720., 440.), Workspace::new);
    let file = path.clone();
    window.update(move |v, cx| v.open_files(vec![file], cx));
    lint::until_drawn(&window, "the TSV file", |v, _| !v.locked() && v.calculating.is_none());
    for key in ["down", "right"] {
        lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
    }
    lint::drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("6".into())));
    assert!(lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command("save", cx)).unwrap()));
    lint::until_drawn(&window, "the TSV save", |v, _| v.job.is_none());
    assert!(!lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.session_blocked(cx)).unwrap()));
    window.close();

    let bytes = fs::read_to_string(&path).unwrap();
    assert!(bytes.starts_with("Name\tUnits\tTotal\t\n"));
    let mut tick = |_| Ok(());
    let (mut book, stamp, _) = storage::open(&path, &mut tick).unwrap();
    let sheet = book.sheet();
    assert_eq!(sheet.text(at("A2")), "Bay, north");
    assert_eq!(sheet.text(at("A4")), "Bay\tsouth");
    assert_eq!(sheet.text(at("A5")), "Two\n\"lines\"");
    assert_eq!(sheet.text(at("C2")), "=B2*2");
    assert_eq!(evaluate(sheet, &["C2", "C4"]), ["12", "8"]);

    book.add(Sheet::default(), "Other").unwrap();
    assert!(storage::save(&path, Some(stamp), &book, &mut tick).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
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
fn fill_down_respects_the_filter_after_committing_the_formula_bar() {
    use olo_kit::lint::drawn;
    let _lint = lint::Lint::new();
    let mut sheet = Sheet::from_csv("Keep,Units\n1,1\n=$B$2,99\n1,0\n", &mut |_| Ok(())).unwrap();
    sheet.layout.filter = Some(workbook::Filter { range: range("A2", "B4"), col: 0, expression: "=1".into() });
    let state = json!({"workbook": Workbook::single(sheet).encode().unwrap(), "selection": range("B4", "B2")});
    let window = open_window(WindowOptions::new("Tables", 720., 480.), Workspace::new);
    drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.restore(&state, cx)));
    lint::until_drawn(&window, "the initial filter", |v, _| !v.locked() && v.calculating.is_none());
    let nodes = || drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    let command = |name: &'static str| {
        assert!(drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command(name, cx)).unwrap()));
        lint::until_drawn(&window, name, |v, _| !v.locked() && v.calculating.is_none());
    };
    assert!(nodes().iter().any(|n| n.name.as_deref() == Some("B3") && n.value.as_deref() == Some("99")));
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("2".into())));
    command("fill-down");
    assert!(!nodes().iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some("B3")));
    command("clear-filter");
    let cells = nodes();
    window.close();
    let cell = |name: &str| cells.iter().find(|n| n.role == "Cell" && n.name.as_deref() == Some(name)).unwrap();
    assert_eq!(cell("B2").value.as_deref(), Some("2"));
    assert_eq!(cell("B3").value.as_deref(), Some("99"));
    assert_eq!(cell("B4").value.as_deref(), Some("2"));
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

fn range(a: &str, b: &str) -> Selection {
    Selection { anchor: at(a), cursor: at(b) }
}

#[test]
fn saved_workbook_preserves_cross_sheet_formulas_names_formats_and_print_settings() {
    use workbook::{Chart, ChartKind, Rule, RuleKind};
    let mut tick = |_| Ok(());
    let mut book = Workbook::default();
    book.rename("Sales Q1", &mut tick).unwrap();
    book.sheet_mut().paste(at("A1"), "Region\tAmount\nEast\t200\nWest\t75\nEast\t10", None, &mut tick).unwrap();
    book.name_range("Amounts", range("B2", "B4")).unwrap();
    book.sheet_mut().set_style(range("B2", "B4"), format::Style { number: "$#,##0.00".into(), bold: true, fill: Some([237, 240, 247]), ..Default::default() }).unwrap();
    book.sheet_mut().layout.widths.insert(1, 180);
    book.sheet_mut().layout.freeze.row = 1;
    book.sheet_mut().page.repeat_rows = 1;
    book.sheet_mut().rules.push(Rule { range: range("B2", "B4"), kind: RuleKind::Number { minimum: "0".into(), maximum: "250".into() } });
    book.sheet_mut().charts.push(Chart { title: "Revenue".into(), kind: ChartKind::Bar, range: range("A1", "B4"), headers: true });
    book.add(Sheet::default(), "Summary").unwrap();
    book.sheet_mut().edit(at("A1"), "=SUMIF('Sales Q1'!A2:A4,\"East\",Amounts)").unwrap();
    book.sheet_mut().edit(at("B1"), "=XLOOKUP(\"West\",'Sales Q1'!A2:A4,Amounts)").unwrap();
    let bytes = book.encode().unwrap();
    let mut opened = Workbook::decode(bytes.as_bytes(), &mut tick).unwrap();
    let results = formula::calculate_book(&opened, &AtomicBool::new(false), |_| {});
    assert_eq!(results[&at("A1")], Ok(Value::Number(210.)));
    assert_eq!(results[&at("B1")], Ok(Value::Number(75.)));
    let sheet = &mut opened.sheets[0];
    assert_eq!(sheet.style(at("B2")).display(&Value::Number(1024.5)), "$1,024.50");
    assert_eq!(sheet.page.repeat_rows, 1);
    assert_eq!(sheet.layout.width(1), 180);
    assert_eq!(sheet.charts[0].range, range("A1", "B4"));
    assert!(sheet.edit(at("B2"), "-10").is_err());
    assert_eq!(sheet.text(at("B2")), "200");
    let (pixels, w, h, metadata) = preview(bytes.as_bytes(), 240).unwrap();
    assert_eq!(pixels.len(), (w * h * 4) as usize);
    assert!(metadata.contains("Summary"));
}

#[test]
fn inserting_moving_and_deleting_rewrite_formulas_and_names_across_sheets() {
    use structure::{Axis, Change, Operation};
    let mut tick = |_| Ok(());
    let mut book = Workbook::default();
    book.sheet_mut().paste(at("A1"), "1\t=A1\n2\t=A2\n3\t=A3", None, &mut tick).unwrap();
    book.name_range("Prices", range("A1", "A3")).unwrap();
    book.add(Sheet::default(), "Sales").unwrap();
    book.sheet_mut().edit(at("A1"), "=Sheet1!$A$2+SUM(Prices)").unwrap();
    book.active = 0;
    book.restructure(Change::selected(Axis::Row, Selection::single(at("A2")), Operation::Insert), &mut tick).unwrap();
    assert_eq!(book.names["PRICES"].range, range("A1", "A4"));
    assert_eq!(book.sheets[1].text(at("A1")), "=Sheet1!$A$3+SUM(Prices)");
    book.restructure(Change::selected(Axis::Column, Selection::single(at("A1")), Operation::Move(1)), &mut tick).unwrap();
    assert_eq!(book.sheet().text(at("A3")), "=B3");
    book.rename("Price list", &mut tick).unwrap();
    assert_eq!(book.sheets[1].text(at("A1")), "='Price list'!$B$3+SUM(Prices)");
    book.sheets[1].edit(at("B1"), "='Price list'!B3").unwrap();
    let mut doc = Document::from_book(book, false);
    let selection = Selection::single(at("B3"));
    for title in ["Jo's prices", "2026", "２０２６年", "६जून", ".Revenue"] {
        let mut renamed = doc.book.clone();
        renamed.rename(title, &mut tick).unwrap();
        doc.record(renamed, selection, "Rename Sheet", None);
        let mut sales = doc.book.sheets[1].clone();
        let copied = sales.copy(Selection::single(at("B1")), &mut tick).unwrap();
        let pasted = sales.paste(at("B2"), &copied, Some(at("B1")), &mut tick).unwrap();
        doc.book.active = 1;
        doc.changed(sales, Selection::single(at("B1")), "Paste", pasted);
        let verify = |book: &Workbook| {
            assert_eq!(book.sheets[0].name, title);
            let values = formula::calculate_book(book, &AtomicBool::new(false), |_| {});
            for (cell, value) in [("A1", 8.), ("B1", 2.), ("B2", 3.)] {
                assert_eq!(values[&at(cell)], Ok(Value::Number(value)), "{title} {cell}");
            }
        };
        verify(&doc.book);
        for ods in [false, true] {
            let (bytes, _) = office::export(&doc.book, ods, &mut tick).unwrap();
            let (mut reopened, _) = office::import(&bytes, ods, &mut tick).unwrap();
            reopened.active = 1;
            verify(&reopened);
        }
        doc.undo(pasted, false).unwrap();
        assert!(doc.sheet().text(at("B2")).is_empty());
        doc.undo(selection, false).unwrap();
        assert_eq!(doc.sheet().name, "Price list");
        assert_eq!(doc.book.sheets[1].text(at("B1")), "='Price list'!B3");
    }
    let mut book = doc.book;
    book.restructure(Change::selected(Axis::Row, Selection::single(at("B3")), Operation::Delete), &mut tick).unwrap();
    book.active = 1;
    assert_eq!(formula::calculate_book(&book, &AtomicBool::new(false), |_| {})[&at("A1")], Err("#REF!"));
}

#[test]
fn imported_column_types_and_group_totals_survive_sorting_filtering_and_replacement() {
    use workbook::{Aggregate, Filter, Pivot};
    let mut tick = |_| Ok(());
    let mut src = import::Source::new(b"ID;Name;Cost;When;Extra\n001;Caf\xe9;12;2024-02-29;x\n002;Bar;4;2024-02-01;x\n003;Bar;17;2024-03-10;x\n".to_vec()).preview(&mut tick);
    assert_eq!(src.example[1][1], "Café");
    src.headers = true;
    src.types = vec![1, 1, 2, 3, 4];
    let mut sheet = src.read(&mut tick).unwrap();
    assert_eq!(sheet.last, at("D4"));
    assert_eq!(Value::plain(sheet.text(at("A2"))).display(), "001");
    assert_eq!(sheet.style(at("D2")).display(&Value::plain(sheet.text(at("D2")))), "2024-02-29");
    data::sort(&mut sheet, &Results::new(), range("A2", "D4"), 2, false, &mut tick).unwrap();
    assert_eq!(sheet.text(at("C2")), "4");
    assert_eq!(data::find(&sheet, at("A1"), "café", false, &mut tick).unwrap(), at("B3"));
    data::replace(&mut sheet, "Café", "Shop", None, &mut tick).unwrap();
    let hidden = data::filtered_rows(&sheet, &Results::new(), &Filter { range: range("A2", "D4"), col: 2, expression: ">10".into() }, &AtomicBool::new(false));
    assert_eq!(hidden.into_iter().collect::<Vec<_>>(), [1]);
    let pivot = data::pivot(&sheet, &Results::new(), Pivot { output: None, source: "Data".into(), range: range("A1", "D4"), group: 1, across: None, measure: 2, aggregate: Aggregate::Sum }, &mut tick)
        .unwrap();
    assert_eq!(pivot.text(at("A2")), "Bar");
    assert_eq!(pivot.text(at("B2")), "21");
    assert_eq!(pivot.text(at("B4")), "33");
}

#[test]
fn fill_handle_and_native_clipboard_transfer_series_formulas_formats_and_rules() {
    use workbook::{Rule, RuleKind};
    let mut tick = |_| Ok(());
    let mut sheet = Sheet::default();
    sheet.paste(at("A1"), "1\t=A1*2\n3\t=A2*2", None, &mut tick).unwrap();
    sheet.set_style(range("B1", "B2"), format::Style { number: "0.0%".into(), ..Default::default() }).unwrap();
    data::fill(&mut sheet, &Results::new(), range("A1", "B2"), data::Fill::Series(at("B5")), &mut tick).unwrap();
    assert_eq!(sheet.text(at("A5")), "9");
    assert_eq!(sheet.text(at("B5")), "=A5*2");
    sheet.rules.push(Rule { range: range("A4", "A5"), kind: RuleKind::Number { minimum: "0".into(), maximum: "10".into() } });
    let values = formula::calculate(&sheet, &AtomicBool::new(false), |_| {});
    let item = clip::copy(&mut sheet, &values, range("A4", "B5"), false, &mut tick).unwrap();
    assert_eq!(item.text().as_deref(), Some("7\t1400.0%\n9\t1800.0%"));
    let html = item
        .entries()
        .iter()
        .find_map(|entry| match entry {
            olo_kit::ClipboardEntry::Data(v) if v.mime == "text/html" => std::str::from_utf8(&v.bytes).ok(),
            _ => None,
        })
        .unwrap();
    assert!(html.contains("1800.0%") && !html.contains("=A5"));
    let payload = item
        .entries()
        .iter()
        .find_map(|entry| match entry {
            olo_kit::ClipboardEntry::Data(v) if v.mime == clip::MIME => Some(&v.bytes),
            _ => None,
        })
        .unwrap();
    let mut target = Sheet::default();
    clip::paste(&mut target, &Results::default(), at("C1"), clip::MIME, payload, &mut tick).unwrap();
    assert_eq!(target.text(at("D2")), "=C2*2");
    assert_eq!(target.style(at("D2")).number, "0.0%");
    assert!(target.edit(at("C1"), "11").is_err());
    assert_eq!(evaluate(&target, &["D2"]), ["18"]);
    clip::paste(&mut target, &Results::default(), at("C1"), clip::MIME, payload, &mut tick).unwrap();
    assert_eq!(target.rules.len(), 1);
    target.rules.push(Rule { range: range("A4", "D9"), kind: RuleKind::Checkbox });
    clip::copy(&mut target, &Results::default(), range("B5", "C8"), true, &mut tick).unwrap();
    for name in ["A6", "B4", "C9", "D7"] {
        assert!(target.edit(at(name), "moved").is_err());
    }
    target.edit(at("B7"), "moved").unwrap();
}

#[test]
fn a_database_can_paste_displayed_values_without_splitting_multiline_fields_or_exposing_formulas() {
    let mut tick = |_| Ok(());
    let mut sheet = Sheet::default();
    let note = "North\tPier\n\"Second edition\"";
    sheet.edit(at("A1"), note).unwrap();
    sheet.edit(at("B1"), "=3/4").unwrap();
    sheet.set_style(Selection::single(at("B1")), format::Style { number: "0.0%".into(), ..Default::default() }).unwrap();
    sheet.edit(at("A2"), "Stock").unwrap();
    sheet.edit(at("B2"), "ready").unwrap();
    let values = formula::calculate(&sheet, &AtomicBool::new(false), |_| {});
    let item = clip::copy(&mut sheet, &values, range("A1", "B2"), false, &mut tick).unwrap();
    let bytes = item
        .entries()
        .iter()
        .find_map(|entry| match entry {
            olo_kit::ClipboardEntry::Data(v) if v.mime == "text/tab-separated-values" => Some(&v.bytes),
            _ => None,
        })
        .unwrap();
    let mut rows = csv::ReaderBuilder::new().has_headers(false).delimiter(b'\t').from_reader(&bytes[..]);
    let records = rows.records().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(&records[0][0], note);
    assert_eq!(&records[0][1], "75.0%");
    assert_eq!(&records[1][0], "Stock");
    assert_eq!(&records[1][1], "ready");
}

fn filtered_orders() -> Sheet {
    let mut sheet =
        Sheet::from_csv("State,Units,Customer,Due\nactive,10,Blue,=B2*2\nhold,99,Private,=B3*2\nactive,20,Amber,=B4*2\nactive,88,Hidden,=B5*2\nactive,0,Red,=B6*2\nactive,5,Pink,=B7*2\n", &mut |_| {
            Ok(())
        })
        .unwrap();
    sheet.layout.filter = Some(workbook::Filter { range: range("A2", "D7"), col: 0, expression: "active".into() });
    sheet.layout.hidden_rows.insert(4);
    sheet.layout.hidden_cols.insert(2);
    sheet
}

#[test]
fn sorting_visible_orders_keeps_hidden_rows_in_place_and_customer_ids_with_their_records() {
    let mut sheet = filtered_orders();
    data::sort(&mut sheet, &Results::new(), range("A2", "D7"), 1, false, &mut |_| Ok(())).unwrap();
    sheet.layout = Default::default();
    assert_eq!(["C2", "C3", "C4", "C5", "C6", "C7"].map(|cell| sheet.text(at(cell))), ["Red", "Private", "Pink", "Hidden", "Blue", "Amber"]);
    assert_eq!(evaluate(&sheet, &["D2", "D3", "D4", "D5", "D6", "D7"]), ["0", "198", "10", "176", "20", "40"]);
}

#[test]
fn filling_visible_orders_skips_filtered_rows_and_hidden_columns() {
    let mut sheet = filtered_orders();
    data::fill(&mut sheet, &Results::new(), range("B2", "D7"), data::Fill::Down, &mut |_| Ok(())).unwrap();
    sheet.layout = Default::default();
    assert_eq!(["B3", "B5", "C6", "C7"].map(|cell| sheet.text(at(cell))), ["99", "88", "Red", "Pink"]);
    assert_eq!(sheet.text(at("D6")), "=B6*2");
    assert_eq!(evaluate(&sheet, &["D4", "D6", "D7"]), ["20", "20", "20"]);
}

#[test]
fn a_series_uses_only_visible_orders_for_its_step_and_destination() {
    let mut sheet = filtered_orders();
    data::fill(&mut sheet, &Results::new(), range("B2", "D4"), data::Fill::Series(at("D7")), &mut |_| Ok(())).unwrap();
    sheet.layout = Default::default();
    assert_eq!(["B5", "B6", "B7", "C6", "C7"].map(|cell| sheet.text(at(cell))), ["88", "30", "40", "Red", "Pink"]);
    assert_eq!(sheet.text(at("D7")), "=B7*2");
    assert_eq!(evaluate(&sheet, &["D5", "D6", "D7"]), ["176", "60", "80"]);
}

#[test]
fn pivot_labels_keep_imported_text_ids_distinct_in_rows_and_columns() {
    use workbook::{Aggregate, Pivot};
    let mut tick = |_| Ok(());
    let mut src = import::Source::new(b"Code;Site;Cost\n001;02;7\n1;2;11\n".to_vec()).preview(&mut tick);
    src.headers = true;
    src.types = vec![1, 1, 2];
    let sheet = src.read(&mut tick).unwrap();
    let spec = Pivot { output: None, source: "Orders".into(), range: range("A1", "C3"), group: 0, across: Some(1), measure: 2, aggregate: Aggregate::Sum };
    let table = data::pivot(&sheet, &Results::new(), spec, &mut tick).unwrap();
    assert_eq!(["A2", "A3", "B1", "C1"].map(|cell| Value::plain(table.text(at(cell))).display()), ["001", "1", "02", "2"]);
    assert_eq!(table.text(at("B2")), "7");
    assert_eq!(table.text(at("C3")), "11");

    let sheet = Sheet::from_csv("Group,Site,Cost\n0,-0,7\n-0,0,11\n", &mut tick).unwrap();
    let spec = Pivot { output: None, source: "Orders".into(), range: range("A1", "C3"), group: 0, across: Some(1), measure: 2, aggregate: Aggregate::Sum };
    let totals = data::pivot(&sheet, &Results::new(), spec, &mut tick).unwrap();
    assert_eq!(["A2", "B1", "B2", "B3"].map(|cell| totals.text(at(cell))), ["0", "0", "18", "18"]);
}

#[test]
fn filtered_clipboard_preserves_hidden_records_and_pastes_only_in_visible_cells() {
    use workbook::{Filter, Rule, RuleKind};
    let mut tick = |_| Ok(());
    let mut sheet = Sheet::from_csv("keep,private,Red,5,=D1*2\nskip,private,private,7,=D2*2\nkeep,private,private,8,=D3*2\nkeep,private,Blue,9,=D4*2\n", &mut tick).unwrap();
    sheet.layout.filter = Some(Filter { range: range("A1", "A4"), col: 0, expression: "keep".into() });
    sheet.layout.hidden_rows.insert(2);
    sheet.layout.hidden_cols.insert(1);
    sheet.set_style(range("D1", "D4"), format::Style { bold: true, ..Default::default() }).unwrap();
    sheet.rules.push(Rule { range: range("D1", "D4"), kind: RuleKind::Number { minimum: "0".into(), maximum: "99".into() } });
    let values = formula::calculate(&sheet, &AtomicBool::new(false), |_| {});
    let selection = range("B1", "E4");
    let item = clip::copy(&mut sheet, &values, selection, false, &mut tick).unwrap();
    assert_eq!(item.text().as_deref(), Some("Red\t5\t10\nBlue\t9\t18"));
    for entry in item.entries() {
        if let olo_kit::ClipboardEntry::Data(data) = entry {
            assert!(!String::from_utf8_lossy(&data.bytes).contains("private"));
        }
    }
    let native = item
        .entries()
        .iter()
        .find_map(|e| match e {
            olo_kit::ClipboardEntry::Data(data) if data.mime == clip::MIME => Some(&data.bytes),
            _ => None,
        })
        .unwrap();
    let mut unfiltered = Sheet::default();
    clip::paste(&mut unfiltered, &Results::default(), at("A1"), clip::MIME, native, &mut tick).unwrap();
    assert_eq!(unfiltered.text(at("C2")), "=B2*2");
    assert_eq!(evaluate(&unfiltered, &["C1", "C2"]), ["10", "18"]);
    let cut = clip::copy(&mut sheet, &values, selection, true, &mut tick).unwrap();
    assert_eq!(cut.text(), item.text());
    for cell in ["C1", "D1", "E1", "C4", "D4", "E4"] {
        assert!(sheet.text(at(cell)).is_empty());
    }
    for cell in ["B1", "B4", "C2", "C3"] {
        assert_eq!(sheet.text(at(cell)), "private");
    }
    assert!(sheet.style(at("D2")).bold && !sheet.style(at("D1")).bold);
    assert!(sheet.edit(at("D2"), "bad").is_err());
    sheet.edit(at("D1"), "ok").unwrap();
    clip::paste(&mut sheet, &values, at("B1"), clip::MIME, native, &mut tick).unwrap();
    assert_eq!(sheet.text(at("C4")), "Blue");
    assert_eq!(sheet.text(at("E4")), "=D4*2");
    assert!(sheet.edit(at("D4"), "bad").is_err());
    clip::paste(&mut sheet, &values, at("C1"), clip::PLAIN, b"first\nlast", &mut tick).unwrap();
    assert_eq!(sheet.text(at("C4")), "last");
    for cell in ["B1", "B4", "C2", "C3"] {
        assert_eq!(sheet.text(at(cell)), "private");
    }
}

#[test]
fn common_financial_date_text_and_lookup_formulas_share_the_same_ranges() {
    let mut sheet = Sheet::default();
    sheet.paste(at("A1"), "red\t10\nblue\t8\nred\t6", None, &mut |_| Ok(())).unwrap();
    for (cell, expression) in [
        ("C1", "=SUMIFS(B1:B3,A1:A3,\"red\",B1:B3,\">7\")"),
        ("C2", "=DAY(EOMONTH(DATE(2024,2,1),0))"),
        ("C3", "=ROUND(PMT(0,12,1200),2)"),
        ("C4", "=INDEX(B1:B3,MATCH(\"blue\",A1:A3,0))"),
        ("C5", "=UPPER(LEFT(A1,1))&MID(A1,2,2)"),
        ("C6", "=VLOOKUP(\"blue\",A1:B3,2,FALSE)"),
        ("C7", "=COUNTIF(B1:B3,\">=8\")"),
        ("C8", "=TEXT(0.125,\"0.0%\")"),
    ] {
        sheet.edit(at(cell), expression).unwrap();
    }
    assert_eq!(evaluate(&sheet, &["C1", "C2", "C3", "C4", "C5", "C6", "C7", "C8"]), ["10", "29", "-100", "8", "Red", "8", "2", "12.5%"]);
}

#[test]
fn pdf_repeats_the_heading_and_omits_hidden_rows_on_every_page() {
    let mut book = Workbook::default();
    let sheet = book.sheet_mut();
    sheet.edit(at("A1"), "Sales").unwrap();
    sheet.edit(at("A2"), "Private").unwrap();
    sheet.layout.hidden_rows.insert(1);
    sheet.edit(at("A80"), "End").unwrap();
    sheet.page.repeat_rows = 1;
    let stop = AtomicBool::new(false);
    let pages = printing::pages(&book, olo_print::PAPERS[0], &stop, &mut |_| Ok(())).unwrap();
    assert!(pages.len() > 1);
    for page in &pages {
        let text: Vec<_> = page
            .items
            .iter()
            .filter_map(|item| match item {
                olo_print::Item::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.contains(&"Sales") && !text.contains(&"Private"));
    }
    assert!(olo_print::pdf(&pages, "Sales").unwrap().starts_with(b"%PDF-"));
}

#[test]
fn agent_edits_reject_stale_versions_undo_together_and_recover_as_an_unbound_copy() {
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 720., 420.), Workspace::new);
    let request = |body: Json| lint::drawn(&window, move |cx| cx.update_main_view(|view: &mut Workspace, cx| view.agent_document(&body, cx)).unwrap());
    request(json!({"action":"edit","op":"set-range","cell":"A1","values":[["Month","Amount"],["May",12]]})).unwrap();
    let before = request(json!({"action":"inspect","range":"A1:B2"})).unwrap();
    lint::drawn(&window, |cx| cx.headless_key("left")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    assert!(request(json!({"action":"edit","revision":before["revision"],"op":"clear"})).is_err());
    assert_eq!(request(json!({"action":"inspect","range":"A1:B2"})).unwrap()["cells"], before["cells"]);
    let capture = lint::drawn(&window, |cx| cx.update_main_view(|view: &mut Workspace, cx| view.recovery(cx)).unwrap());
    let state = capture();
    request(json!({"action":"edit","op":"undo"})).unwrap();
    let result = request(json!({"action":"inspect","cell":"B2"})).unwrap();
    assert_eq!(result["cells"][0]["input"], "");
    assert!(lint::drawn(&window, move |cx| cx.update_main_view(|view: &mut Workspace, cx| view.recover(&state, cx)).unwrap()));
    lint::until_drawn(&window, "the recovered sheet", |v, _| !v.locked());
    let result = request(json!({"action":"inspect","cell":"B2"})).unwrap();
    assert_eq!(result["cells"][0]["input"], "12");
    assert_eq!(result["dirty"], true);
    assert!(lint::drawn(&window, |cx| cx.update_main_view(|view: &mut Workspace, _| view.document_paths().is_empty()).unwrap()));
    assert!(request(json!({"action":"edit","op":"set","cell":"B2"})).is_err());
    assert!(request(json!({"action":"edit","op":"format","cell":"B2","style":{"blod":true}})).is_err());
    request(json!({"action":"edit","op":"format","cell":"B2","style":{"number":"$0.00","fill":[12,34,56]}})).unwrap();
    request(json!({"action":"edit","op":"format","range":"A2:B2","style":{"bold":true}})).unwrap();
    let inspect = || request(json!({"action":"inspect","range":"A2:B2","formats":true,"details":true})).unwrap();
    let result = inspect();
    assert_eq!(result["details"]["rows"][0]["row"], 2);
    assert_eq!(result["details"]["columns"][1]["column"], "B");
    assert_eq!(result["cells"][0]["style"]["bold"], true);
    assert_eq!(result["cells"][0]["style"]["fill"], Json::Null);
    assert_eq!(result["cells"][1]["input"], "12");
    assert_eq!(result["cells"][1]["style"]["number"], "$0.00");
    assert_eq!(result["cells"][1]["style"]["bold"], true);
    assert_eq!(result["cells"][1]["style"]["fill"], json!([12, 34, 56]));
    request(json!({"action":"edit","op":"undo"})).unwrap();
    let result = inspect();
    assert_eq!(result["cells"][0]["style"]["bold"], false);
    assert_eq!(result["cells"][1]["style"]["bold"], false);
    assert_eq!(result["cells"][1]["style"]["number"], "$0.00");
    window.close();
}

#[test]
fn dragging_headers_and_the_fill_handle_tracks_the_displayed_cells_at_fractional_scale() {
    use olo_kit::{
        Modifiers, MouseButton,
        lint::{DRAWN_GUARD, drawn},
        point, px,
    };
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 820., 480.), Workspace::new);
    drawn(&window, |cx| cx.set_headless_scale(1.25));
    lint::until_drawn(&window, "the new scale", |_, cx| cx.scale_factor() == 1.25);
    let node = |role: &str, name: &str| drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap();
    let drag = |from, to| {
        drawn(&window, move |cx| cx.headless_button(from, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
        drawn(&window, move |cx| cx.headless_move(to, Some(MouseButton::Left), Modifiers::default())).recv_timeout(DRAWN_GUARD).unwrap();
        drawn(&window, move |cx| cx.headless_button(to, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
        lint::until_drawn(&window, "the drag result", |v, _| !v.locked() && v.calculating.is_none());
    };
    let header = node("ColumnHeader", "A");
    let start = point(px(header.x + header.width - 2.), px(header.y + header.height * 0.5));
    drag(start, point(start.x + px(40.), start.y));
    let width = node("Cell", "A1").width;
    assert!((width - header.width - 40.).abs() < 1.5);
    drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.agent_document(&json!({"action":"edit","op":"set-range","cell":"A1","values":[[1,"=A1*3"],[3,"=A2*3"]]}), cx).unwrap();
        })
    });
    lint::until_drawn(&window, "the seed formulas", |v, _| v.calculating.is_none());
    let a = node("Cell", "B2");
    let b = node("Cell", "B5");
    drag(point(px(a.x + a.width - 3.), px(a.y + a.height - 3.)), point(px(b.x + 5.), px(b.y + 6.)));
    assert_eq!(node("Cell", "A5").value.as_deref(), Some("9"));
    assert_eq!(node("Cell", "B5").value.as_deref(), Some("27"));
    drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command("undo", cx)));
    assert!(node("Cell", "A5").value.as_deref().is_none_or(str::is_empty));
    assert!((node("Cell", "A1").width - width).abs() < 1.);
    // The cursor is in column B. A height-only edit must keep the
    // wider column A even though the selection spans both columns.
    drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command("sheet-options", cx)));
    let height = node("TextInput", "Height");
    let mid = point(px(height.x + height.width * 0.5), px(height.y + height.height * 0.5));
    for down in [true, false] {
        drawn(&window, move |cx| cx.headless_button(mid, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command("select-all", cx)));
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("34".into())));
    drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command("resize-cells", cx)));
    lint::until_drawn(&window, "the changed row heights", |v, _| !v.locked());
    assert!((node("Cell", "A1").height - 34.).abs() < 1.);
    assert!((node("Cell", "B2").height - 34.).abs() < 1.);
    assert!((node("Cell", "A1").width - width).abs() < 1.);
    assert!((node("Cell", "B1").width - a.width).abs() < 1.);
    window.close();
}

#[test]
fn the_print_order_chart_labels_each_bar_when_the_names_fit() {
    use crate::workbook::{Chart, ChartKind};
    use olo_kit::lint::drawn;
    let _lint = lint::Lint::new();
    for input in ["Print,Sold\nFerry,8\nBay,5\nHill,3\n", "Print,Town,County\nFerry,8,\nBay,,5\nHill,,3\n"] {
        let mut sheet = Sheet::from_csv(input, &mut |_| Ok(())).unwrap();
        let range = Selection { anchor: at("A1"), cursor: sheet.last };
        sheet.charts.push(Chart { title: "Orders".into(), kind: ChartKind::Bar, range, headers: true });
        let state = json!({"workbook": Workbook::single(sheet).encode().unwrap()});
        let window = open_window(WindowOptions::new("Tables", 920., 640.), Workspace::new);
        drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.restore(&state, cx)));
        lint::until_drawn(&window, "the print order chart", |v, _| !v.locked() && v.calculating.is_none());
        drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command("charts", cx)));
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            drawn(&window, move |cx| cx.set_headless_scale(scale));
            lint::until_drawn(&window, "the chart scale", move |_, cx| cx.scale_factor() == scale);
            let plot = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.role == "Chart").unwrap();
            let painted = drawn(&window, olo_kit::review::drawn_text);
            let labels = ["Ferry", "Bay", "Hill"].map(|name| {
                painted
                    .iter()
                    .find(|text| {
                        text.label == name && text.rect.left() >= plot.x && text.rect.right() <= plot.x + plot.width && text.rect.top() >= plot.y && text.rect.bottom() <= plot.y + plot.height
                    })
                    .unwrap_or_else(|| panic!("The chart at {scale}× omitted {name}"))
            });
            assert!(labels.windows(2).all(|pair| pair[0].rect.right() < pair[1].rect.left()));
        }
        window.close();
    }
}

#[test]
fn tab_completes_a_formula_and_the_chart_inspector_tracks_its_values_after_a_sheet_change() {
    use olo_kit::lint::{DRAWN_GUARD, drawn};
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 920., 640.), Workspace::new);
    let input = |text: &'static str| drawn(&window, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    let key = |key: &'static str| drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(DRAWN_GUARD).unwrap();
    let command = |cmd: &'static str| {
        assert_eq!(drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command(cmd, cx))), Some(true));
        lint::until_drawn(&window, cmd, |v, _| !v.locked() && v.calculating.is_none());
    };
    input("5");
    key("enter");
    input("9");
    key("enter");
    input("=SU");
    key("tab");
    input("A1:A2)");
    key("enter");
    lint::until_drawn(&window, "SUM result", |v, _| v.calculating.is_none());
    assert!(drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some("A3") && n.value.as_deref() == Some("14")));
    command("select-all");
    command("charts");
    command("add-chart");
    let chart = || drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.role == "Chart").unwrap();
    assert!(chart().value.as_deref().unwrap().ends_with("(2)"));
    command("data");
    let filter = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("Filter")).unwrap();
    let center = olo_kit::point(olo_kit::px(filter.x + filter.width / 2.), olo_kit::px(filter.y + filter.height / 2.));
    for down in [true, false] {
        drawn(&window, move |cx| cx.headless_button(center, olo_kit::MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    input(">=10");
    command("filter");
    command("charts");
    assert!(chart().value.as_deref().unwrap().ends_with("(1)"));
    command("clear-filter");
    assert!(chart().value.as_deref().unwrap().ends_with("(2)"));
    command("add-sheet");
    assert!(!drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).iter().any(|n| n.role == "Chart"));
    command("undo");
    assert!(drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).iter().any(|n| n.role == "Chart"));
    window.close();
}

#[test]
fn resizing_keeps_the_active_cell_visible_beside_both_frozen_headers() {
    use olo_kit::{lint::drawn, px, size};
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 940., 620.), Workspace::new);
    drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.agent_document(&json!({"action":"edit","op":"set","cell":"B2","value":"1"}), cx).unwrap();
            assert!(v.command("freeze", cx));
        })
    });
    lint::until_drawn(&window, "the frozen sheet", |v, _| !v.locked());
    drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.agent_document(&json!({"action":"edit","op":"set","cell":"R70","value":"Active"}), cx).unwrap();
        })
    });
    let visible = |stage: &str| {
        // Commands update the model at the end of a flush. Read the frame
        // that draws the command and applies the requested scroll.
        let cells = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        for label in ["A1", "R1", "A70", "R70"] {
            assert!(cells.iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some(label) && n.height > 10.), "{label} should be visible {stage}");
        }
    };
    visible("before shrinking");
    drawn(&window, |cx| cx.resize_window(size(px(520.), px(320.))));
    lint::until_drawn(&window, "the smaller grid", |v, cx| !cx.resize_pending() && v.room.height <= px(320.) && v.grid_room.width < px(520.));
    visible("after shrinking");
    window.close();
}

#[test]
fn an_older_csv_handoff_resumes_its_uncommitted_formula_before_the_inspector() {
    use olo_kit::lint::{DRAWN_GUARD, drawn};
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 900., 540.), Workspace::new);
    let state = json!({"csv":"21,=A1*2\n","dirty":false,"editor":"=A1*3","editing":true,"selection":Selection::single(at("B1")),"formulas":false});
    drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.restore(&state, cx)));
    lint::until_drawn(&window, "the pending formula", |v, _| !v.locked() && v.calculating.is_none());
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    let bar = nodes.iter().find(|n| n.name.as_deref() == Some("Formula bar")).unwrap();
    assert_eq!(bar.value.as_deref(), Some("=A1*3"));
    assert!(bar.focused);
    drawn(&window, |cx| cx.headless_key("escape")).recv_timeout(DRAWN_GUARD).unwrap();
    let state = drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.snapshot(cx)).unwrap());
    assert_eq!(state["editor"], "=A1*2");
    assert_eq!(state["dirty"], false);
    assert!(drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).iter().any(|n| n.name.as_deref() == Some("B1") && n.value.as_deref() == Some("42")));
    window.close();
}

#[test]
fn a_fresh_window_retains_only_the_inspector_geometry_and_section() {
    use olo_kit::lint::drawn;
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 920., 540.), Workspace::new);
    let state = drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.agent_document(&json!({"action":"edit","op":"set","cell":"A1","value":"private heading"}), cx).unwrap();
            v.command("charts", cx);
            v.layout_preferences()
        })
        .unwrap()
    });
    window.close();
    assert!(!state.to_string().contains("private heading"));
    let fresh = open_window(WindowOptions::new("Tables", 920., 540.), Workspace::new);
    drawn(&fresh, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.restore_layout_preferences(&state, cx);
            v.configure("values", cx);
        })
    });
    let nodes = drawn(&fresh, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Add Chart")));
    assert!(nodes.iter().any(|n| n.role == "Cell" && n.name.as_deref() == Some("A1") && n.value.as_deref().is_none_or(str::is_empty)));
    fresh.close();
}

#[test]
fn the_first_row_stays_whole_when_the_toolbar_folds_out_of_a_short_tile() {
    use olo_kit::{lint::drawn, px, size};
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 600., 530.), Workspace::new);
    lint::until_drawn(&window, "the full sheet", |v, _| v.grid_room.height > px(200.));
    // This height gives the scroller no room until the toolbar folds.
    let target = drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, _| v.room.height - v.grid_room.height - px(1.)).unwrap());
    drawn(&window, move |cx| cx.resize_window(size(px(360.), target)));
    lint::until_drawn(&window, "the compact sheet", |v, cx| !cx.resize_pending() && v.room.width <= px(360.) && v.grid_room.height >= px(24.));
    let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    let row = nodes.iter().find(|n| n.role == "Cell" && n.name.as_deref() == Some("A1")).unwrap();
    assert_eq!(row.height, 24.);
    window.close();
}

#[test]
fn a_grid_only_layer_keeps_a_pending_formula_and_can_edit_the_next_cell() {
    use olo_kit::{
        lint::{DRAWN_GUARD, drawn},
        parts::Part,
    };
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 760., 460.), Workspace::new);
    let input = |text: &'static str| drawn(&window, move |cx| cx.headless_text_input(TextInputEvent::Insert(text.into())));
    let key = |key: &'static str| drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(DRAWN_GUARD).unwrap();
    let nodes = || drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    input("9");
    key("tab");
    input("=A1*3");
    drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            let grid = Part { kind: "SheetGrid".into(), ..Part::default() };
            let mut only = Part { kind: "DocumentModel".into(), children: vec![grid], ..Part::default() };
            only.props.insert("hasInspector".into(), json!(true));
            v.set_composition(Some(only.clone().into()), cx);
            assert!(v.menus(cx).iter().any(|m| m.find_action("charts").is_some()));
            only.props.insert("hasInspector".into(), json!(false));
            v.set_composition(Some(only.into()), cx);
            let menus = v.menus(cx);
            for action in ["sidebar", "charts", "format", "find", "rules", "history", "page-setup", "sheet-options"] {
                assert!(!menus.iter().any(|m| m.find_action(action).is_some()));
                assert!(!v.command(action, cx));
            }
            assert!(menus.iter().all(|m| !m.items.is_empty()));
            assert!(menus.iter().any(|m| m.find_action("show-formulas").is_some()));
            assert!(menus.iter().any(|m| m.find_action("bold").is_some()));
        })
    });
    let editing = nodes();
    assert!(editing.iter().any(|n| n.focused && n.name.as_deref() == Some("Formula bar") && n.value.as_deref() == Some("=A1*3")));
    assert!(!editing.iter().any(|n| n.name.as_deref() == Some("Go to cell")));
    key("tab");
    input("18");
    key("enter");
    input("Discard this");
    key("escape");
    lint::until_drawn(&window, "the formula result", |v, _| v.calculating.is_none());
    let cells = nodes();
    assert!(!cells.iter().any(|n| n.name.as_deref() == Some("Formula bar")));
    assert!(cells.iter().any(|n| n.name.as_deref() == Some("B1") && n.value.as_deref() == Some("27")));
    assert!(cells.iter().any(|n| n.name.as_deref() == Some("C1") && n.value.as_deref() == Some("18")));
    drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.set_composition(None, cx);
            v.command("undo", cx);
        })
    });
    lint::until_drawn(&window, "undo after removing the layer", |v, _| v.calculating.is_none());
    let cells = nodes();
    assert!(cells.iter().any(|n| n.name.as_deref() == Some("Go to cell")));
    assert!(cells.iter().any(|n| n.name.as_deref() == Some("C1") && n.value.as_deref().is_none_or(str::is_empty)));
    window.close();
}

#[test]
fn a_color_only_inspector_preserves_existing_mixed_formats_in_one_undo_step() {
    use olo_kit::{
        MouseButton,
        lint::{DRAWN_GUARD, drawn},
        parts::Part,
        point, px,
    };
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 880., 560.), Workspace::new);
    let request = |body: Json| drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&body, cx)).unwrap()).unwrap();
    request(json!({"action":"edit","op":"format","cell":"A1","style":{"number":"0.0%","bold":true}}));
    request(json!({"action":"edit","op":"format","cell":"B1","style":{"number":"0.00","align":"Center","size":14}}));
    request(json!({"action":"edit","op":"set-range","cell":"A1","values":[[0.5,64]]}));
    let inspect = || request(json!({"action":"inspect","range":"A1:B1","formats":true}))["cells"].clone();
    let before = inspect();
    drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            let group = |kind: &str, children: Vec<Part>| Part { kind: kind.into(), children, ..Part::default() };
            let mut apply = group("SheetCommand", vec![]);
            apply.props.insert("command".into(), json!("apply-format"));
            let colors = group("SheetInspector", vec![group("CellColors", vec![]), apply]);
            let split = group("SheetSplit", vec![group("SheetGrid", vec![]), colors]);
            v.set_composition(Some(group("DocumentModel", vec![split]).into()), cx);
            v.configure("format", cx);
        })
    });
    let click = |role: &str, name: &str| {
        let nodes = drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        assert!(!nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Font")));
        let node = nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).unwrap();
        let sheet = nodes.iter().find(|n| n.role == "Table").unwrap();
        let edge = nodes.iter().find(|n| n.role == "Splitter").unwrap();
        assert!(sheet.x < edge.x && edge.x < node.x, "the layer placed the inspector after the grid");
        let at = point(px(node.x + node.width * 0.75), px(node.y + node.height * 0.5));
        for pressed in [true, false] {
            drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, pressed)).recv_timeout(DRAWN_GUARD).unwrap();
        }
    };
    click("TextInput", "Cell color");
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("#ACDDE3".into())));
    click("Button", "Apply");
    lint::until_drawn(&window, "the color change", |v, _| !v.locked() && v.calculating.is_none());
    let mut expected = before.clone();
    for entry in expected.as_array_mut().unwrap() {
        entry["style"]["fill"] = json!([172, 221, 227]);
    }
    assert_eq!(inspect(), expected);
    request(json!({"action":"edit","op":"undo"}));
    assert_eq!(inspect(), before);
    window.close();
}

#[test]
fn applying_one_property_to_a_range_and_removing_one_checkbox_leave_the_other_properties_intact() {
    use olo_kit::{
        MouseButton,
        lint::{DRAWN_GUARD, drawn},
        point, px,
    };
    let _lint = lint::Lint::new();
    let window = open_window(WindowOptions::new("Tables", 880., 560.), Workspace::new);
    let request = |body: Json| drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&body, cx)).unwrap()).unwrap();
    let command = |name: &'static str| {
        assert!(drawn(&window, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command(name, cx)).unwrap()));
        lint::until_drawn(&window, name, |v, _| !v.locked());
    };
    let nodes = || drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    request(json!({"action":"edit","op":"format","cell":"A1","style":{"number":"0%","fill":[22,33,44]}}));
    request(json!({"action":"edit","op":"set-range","cell":"A1","values":[[1],[0],[0]]}));
    command("format");
    let field = nodes().into_iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("Size")).unwrap();
    let at = point(px(field.x + field.width * 0.5), px(field.y + field.height * 0.5));
    for down in [true, false] {
        drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    command("select-all");
    drawn(&window, |cx| cx.headless_text_input(TextInputEvent::Insert("15".into())));
    command("apply-format");
    let result = request(json!({"action":"inspect","range":"A1:A3","formats":true}));
    let cells = result["cells"].as_array().unwrap();
    assert!(cells.iter().all(|c| c["style"]["size"] == 15));
    assert_eq!(cells[0]["style"]["number"], "0%");
    assert_eq!(cells[0]["style"]["fill"], json!([22, 33, 44]));
    assert_eq!(cells[1]["style"]["fill"], Json::Null);
    drawn(&window, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.focus_document(cx)));
    command("rules");
    command("apply-rule");
    drawn(&window, |cx| cx.headless_key("up")).recv_timeout(DRAWN_GUARD).unwrap();
    command("remove-rule");
    let boxes = || {
        let current = nodes();
        ["A1", "A2", "A3"].map(|name| current.iter().find(|n| n.role == "Cell" && n.name.as_deref() == Some(name)).unwrap().checked)
    };
    assert_eq!(boxes(), [Some(true), None, Some(false)]);
    command("undo");
    assert_eq!(boxes(), [Some(true), Some(false), Some(false)]);
    window.close();
}

#[test]
fn sorting_visible_rows_keeps_notes_out_of_the_next_pivot_refresh() {
    use workbook::{Aggregate, Pivot};
    let mut tick = |_| Ok(());
    let source = Sheet::from_csv("Edition,Orders\nA,5\nB,4\n", &mut tick).unwrap();
    let spec = Pivot { source: "Sales".into(), range: range("A1", "B3"), group: 0, across: None, measure: 1, aggregate: Aggregate::Sum, output: None };
    let table = data::pivot(&source, &Results::new(), spec, &mut tick).unwrap();
    for has_extent in [true, false] {
        let mut sheet = table.clone();
        if !has_extent {
            sheet.pivot.as_mut().unwrap().output = None;
        }
        sheet.paste(at("A5"), "Next month\t6\n0\t0", None, &mut tick).unwrap();
        sheet.layout.hidden_rows.insert(at("A6").row);
        // Sorting 5, 4, 9, 6 would swap the first two rows, then move
        // the note into the total row. Reject the whole sort.
        let before = sheet.csv();
        assert!(data::sort(&mut sheet, &Results::new(), range("A2", "B6"), 1, false, &mut tick).is_err());
        assert_eq!(sheet.csv(), before);

        data::sort(&mut sheet, &Results::new(), range("A2", "B4"), 1, true, &mut tick).unwrap();
        assert_eq!(sheet.text(at("B2")), "9");
        sheet.paste(at("D2"), "9\n5\n4\n1", None, &mut tick).unwrap();
        data::sort(&mut sheet, &Results::new(), range("D2", "D5"), 3, false, &mut tick).unwrap();
        data::refresh_pivot(&mut sheet, table.clone(), &mut tick).unwrap();
        assert_eq!(["B4", "A5", "B5", "B6", "D2", "D5"].map(|cell| sheet.text(at(cell))), ["9", "Next month", "6", "0", "1", "9"]);
    }
}

#[test]
fn refreshing_a_saved_pivot_keeps_notes_and_refuses_to_expand_over_them() {
    use crate::workbook::{Aggregate, Pivot};
    let mut tick = |_| Ok(());
    let spec = Pivot { source: "Sales".into(), range: range("A1", "B4"), group: 0, across: None, measure: 1, aggregate: Aggregate::Sum, output: None };
    let mut sales = Sheet::from_csv("Edition,Orders\nA,2\nA,3\nB,4\n", &mut tick).unwrap();
    sales.name = "Sales".into();
    let summarize = |input: &Sheet| data::pivot(input, &Results::new(), spec.clone(), &mut |_| Ok(())).unwrap();
    let mut table = summarize(&sales);
    table.edit(at("D2"), "=B2*2").unwrap();
    table.edit(at("A5"), "Next month").unwrap();
    table.page.repeat_rows = 1;
    table.layout.widths.insert(3, 216);
    let mut book = Workbook::single(sales.clone());
    book.add(table, "Totals").unwrap();
    let archive = book.encode().unwrap();
    for has_extent in [true, false] {
        let mut copy = Workbook::decode(archive.as_bytes(), &mut tick).unwrap();
        let out = copy.sheet_mut();
        if !has_extent {
            out.pivot.as_mut().unwrap().output = None;
        }
        let mut source = sales.clone();
        source.edit(at("B2"), "7").unwrap();
        use structure::{Axis, Change, Operation};
        // A note moved inside the generated rectangle would be overwritten
        // on the next refresh. Moving the whole table past it is safe.
        let mut moving = copy.clone();
        assert!(moving.restructure(Change::selected(Axis::Row, Selection::single(at("A5")), Operation::Move(3)), &mut tick).is_err());
        assert!(moving.restructure(Change::selected(Axis::Column, Selection::single(at("B1")), Operation::Insert), &mut tick).is_err());
        moving.restructure(Change::selected(Axis::Row, range("A1", "B4"), Operation::Move(1)), &mut tick).unwrap();
        data::refresh_pivot(moving.sheet_mut(), summarize(&source), &mut tick).unwrap();
        assert_eq!(moving.sheet().text(at("A1")), "Next month");
        assert_eq!(moving.sheet().text(at("B3")), "10");
        let out = copy.sheet_mut();
        data::refresh_pivot(out, summarize(&source), &mut tick).unwrap();
        assert_eq!(out.text(at("B2")), "10");
        assert_eq!(out.text(at("D2")), "=B2*2");
        assert_eq!(out.text(at("A5")), "Next month");
        assert_eq!(out.page.repeat_rows, 1);
        assert_eq!(out.layout.width(3), 216);
        source.edit(at("A3"), "C").unwrap();
        assert!(data::refresh_pivot(out, summarize(&source), &mut tick).is_err());
        assert_eq!(out.text(at("A5")), "Next month");
        assert_eq!(out.text(at("B2")), "10");
        out.edit(at("A5"), "").unwrap();
        data::refresh_pivot(out, summarize(&source), &mut tick).unwrap();
        assert_eq!(out.text(at("B5")), "14");
        assert_eq!(out.text(at("D2")), "=B2*2");
    }
}

#[test]
fn private_upgrade_keeps_undo_redo_and_the_saved_revision_but_recovery_does_not_keep_history() {
    use olo_kit::lint::{DRAWN_GUARD, drawn};
    let _lint = lint::Lint::new();
    let first = open_window(WindowOptions::new("Tables", 760., 480.), Workspace::new);
    drawn(&first, |cx| cx.headless_text_input(TextInputEvent::Insert("27".into())));
    drawn(&first, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&first, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.agent_document(&json!({"action":"edit","op":"format","cell":"A1","style":{"bold":true}}), cx).unwrap();
            v.command("undo", cx);
            v.command("charts", cx);
        })
    });
    let title = drawn(&first, |cx| olo_kit::agent::tree(cx).nodes).into_iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("Title")).unwrap();
    let center = olo_kit::point(olo_kit::px(title.x + title.width / 2.), olo_kit::px(title.y + title.height / 2.));
    for down in [true, false] {
        drawn(&first, move |cx| cx.headless_button(center, olo_kit::MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    drawn(&first, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.command("select-all", cx)));
    drawn(&first, |cx| cx.headless_text_input(TextInputEvent::Insert("Harbor plan".into())));
    let snapshot = drawn(&first, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            assert!(!v.layout_preferences().to_string().contains("Harbor plan"));
            v.snapshot(cx)
        })
        .unwrap()
    });
    let recovery = drawn(&first, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.recovery(cx)).unwrap());
    first.close();
    let recovered = recovery();
    assert!(recovered.get("history").is_none());
    assert!(!recovered.to_string().contains("Harbor plan"));
    let restored = open_window(WindowOptions::new("Tables", 760., 480.), Workspace::new);
    drawn(&restored, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.restore(&snapshot, cx)));
    lint::until_drawn(&restored, "the private workbook handoff", |v, _| !v.locked() && v.calculating.is_none());
    assert!(drawn(&restored, |cx| olo_kit::agent::tree(cx).nodes).iter().any(|n| n.name.as_deref() == Some("Title") && n.value.as_deref() == Some("Harbor plan")));
    let inspect = |command: &'static str| {
        drawn(&restored, move |cx| {
            cx.update_main_view(|v: &mut Workspace, cx| {
                if !command.is_empty() {
                    assert!(v.command(command, cx));
                }
                v.agent_document(&json!({"action":"inspect","cell":"A1","formats":true}), cx).unwrap()
            })
            .unwrap()
        })
    };
    let current = inspect("");
    assert_eq!(current["cells"][0]["input"], "27");
    assert_eq!(current["cells"][0]["style"]["bold"], false);
    let empty = inspect("undo");
    assert_eq!(empty["cells"][0]["input"], "");
    assert_eq!(empty["dirty"], false);
    assert_eq!(inspect("redo")["cells"], current["cells"]);
    assert_eq!(inspect("redo")["cells"][0]["style"]["bold"], true);
    assert_eq!(inspect("undo")["cells"], current["cells"]);
    drawn(&restored, |cx| cx.resize_window(olo_kit::size(olo_kit::px(390.), olo_kit::px(302.))));
    lint::until_drawn(&restored, "the restored inspector in a small tile", |v, cx| !cx.resize_pending() && v.room.width <= olo_kit::px(390.));
    let panel = drawn(&restored, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(panel.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Back")));
    assert!(!panel.iter().any(|n| n.role == "Table" && n.name.as_deref() == Some("Cells")));
    restored.close();
}

#[test]
fn quoting_tabs_cannot_replace_a_tsv_with_a_file_too_large_to_reopen() {
    let base = std::env::var_os("TMPDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/var/tmp"));
    let dir = base.join(format!("olo-tables-tsv-limit-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("Orders.tsv");
    // Each record fills 32 KiB including two quotes and the line break.
    // The same field needs no quotes in the workbook's CSV representation.
    let field: std::sync::Arc<str> = format!("\t{}", "x".repeat(sheet::MAX_FIELD - 4)).into();
    let mut book = Workbook::default();
    for row in 0..sheet::MAX_BYTES / sheet::MAX_FIELD {
        book.sheet_mut().set_row(row, vec![field.clone()]).unwrap();
    }
    let mut tick = |_| Ok(());
    let stamp = storage::save(&path, None, &book, &mut tick).unwrap();
    book.sheet_mut().edit(at("A1"), &format!("{field}x")).unwrap();
    assert!(storage::save(&path, Some(stamp), &book, &mut tick).is_err());
    let (saved, _, _) = storage::open(&path, &mut tick).unwrap();
    assert_eq!(saved.sheet().text(at("A1")), field.as_ref());
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn a_csv_draft_with_many_control_characters_still_edits_and_recovers_after_reload() {
    use olo_kit::lint::drawn;
    let _lint = lint::Lint::new();
    let first = open_window(WindowOptions::new("Tables", 720., 420.), Workspace::new);
    let row = format!("{}\n", "\u{1f}".repeat(sheet::MAX_FIELD));
    let csv = format!("Ledger\n{}{}", "\n".repeat(30), row.repeat(129));
    drawn(&first, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.restore(&json!({"csv":csv}), cx)));
    lint::until_drawn(&first, "the old CSV draft", |v, _| !v.locked());
    let recovery = drawn(&first, |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            v.agent_document(&json!({"action":"edit","op":"set","cell":"B1","value":123}), cx).unwrap();
            v.recovery(cx)
        })
        .unwrap()
    });
    first.close();
    let saved = recovery();
    let recovered = open_window(WindowOptions::new("Tables", 720., 420.), Workspace::new);
    assert!(drawn(&recovered, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.recover(&saved, cx)).unwrap()));
    lint::until_drawn(&recovered, "the complete CSV draft", |v, _| !v.locked());
    let inspect = |cell: &'static str| drawn(&recovered, move |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&json!({"action":"inspect","cell":cell}), cx).unwrap()).unwrap());
    assert_eq!(inspect("B1")["cells"][0]["input"], "123");
    assert_eq!(inspect("A160")["cells"][0]["input"], "\u{1f}".repeat(sheet::MAX_FIELD));
    recovered.close();
}

#[test]
fn a_cell_in_a_large_sheet_can_be_undone_without_a_second_copy_of_the_sheet_in_the_handoff() {
    let selected = Selection::single(at("B1"));
    let mut sheet = Sheet::default();
    for row in 0..65 {
        sheet.edit(Cell { row, col: 0 }, &"x".repeat(32000)).unwrap();
    }
    let mut original = Document::from_book(Workbook::single(sheet), false);
    for index in 0..45 {
        let mut edited = original.sheet().clone();
        let value = format!("{index}{}", "\"".repeat(26000));
        edited.edit(selected.cursor, &value).unwrap();
        original.changed(edited, selected, "Edit Cell", selected);
        if index == 43 {
            original.saved();
        }
    }
    let history = original.history_snapshot().unwrap();
    assert!(history.len() <= sheet::HISTORY_LIMIT);
    let archive = original.book.encode().unwrap();
    assert!(archive.len() > sheet::HISTORY_LIMIT);
    let decoded = Workbook::decode(archive.as_bytes(), &mut |_| Ok(())).unwrap();
    let mut loaded = Document::from_snapshot(decoded, true, Some(&history), &mut |_| Ok(()));
    assert_eq!(loaded.undo(selected, false), Some(selected));
    assert!(loaded.sheet().text(at("B1")).starts_with("43"));
    assert!(!loaded.dirty());
    assert_eq!(loaded.undo(selected, true), Some(selected));
    assert!(loaded.sheet().text(at("B1")).starts_with("44"));
    assert!(loaded.dirty());
    assert_eq!(loaded.sheet().text(at("A65")).len(), 32000);
}

#[test]
fn conditional_totals_use_the_original_id_or_number_in_each_criterion() {
    let mut sheet = Sheet::from_csv("Code,Cost\n'001,7\n'1,11\n1,59\n=1/3,77\n", &mut |_| Ok(())).unwrap();
    for (cell, formula) in [
        ("C2", "=COUNTIF(A2:A3,A2)"),
        ("C3", "=SUMIF(A2:A5,A2,B2:B5)"),
        ("C4", "=SUMIFS(B2:B5,A2:A5,A3)"),
        ("C5", "=SUMIF(A2:A5,A4,B2:B5)"),
        ("C6", "=COUNTIF(A2:A5,A5)"),
        ("C7", "=AVERAGEIF(A2:A5,1/3,B2:B5)"),
        ("C8", r#"=COUNTIF(A2:A3,"001")"#),
        ("C9", r#"=SUMIF(A2:A5,"<1",B2:B5)"#),
    ] {
        sheet.edit(at(cell), formula).unwrap();
    }
    assert_eq!(evaluate(&sheet, &["C2", "C3", "C4", "C5", "C6", "C7", "C8", "C9"]), ["1", "7", "11", "59", "1", "77", "1", "77"]);
}

#[test]
fn edition_estimates_match_blank_cells_wildcards_and_fallbacks_after_csv_import() {
    let mut sheet = Sheet::from_csv("Edition,Units\nRed,10\nBlue,\nred,5\nRainbow,7\nSlate,12\nR*D,5\n", &mut |_| Ok(())).unwrap();
    let cases = [
        (r#"=IF(TRUE,17,IF("skipped",1,2))"#, "17"),
        (r#"=IFERROR(4/0+3,"unavailable")"#, "unavailable"),
        (r#"=IFNA(MATCH("missing",A2:A7,0),"not listed")"#, "not listed"),
        (r#"=IFNA(4/0,"not listed")"#, "#DIV/0!"),
        (r#"=XLOOKUP("red",A2:A7,B2:B7,1/0)"#, "10"),
        (r#"=TEXTJOIN("-",FALSE,B2:B4)"#, "10--5"),
        ("=COUNTBLANK(B2:B8)", "2"),
        (r#"=SUMIF(A2:A7,"r*",B2:B7)"#, "27"),
        (r#"=COUNTIF(A2:A7,"R~*D")"#, "1"),
        (r#"=COUNTIF(A2:A7,"R?D")"#, "3"),
        (r#"="Red-10"=A2&"-"&B2"#, "1"),
        (r#"=SUBSTITUTE("red red","red","blue",2)"#, "red blue"),
        (r#"=AND(B3=0;B3="")"#, "1"),
        ("=DAY(DATE(2025,3,0))", "28"),
        ("=YEAR(DATE(2024,13,1))", "2025"),
        ("=ROUND(1.005,2)", "1.01"),
        ("=ROUNDDOWN(1.15,2)", "1.15"),
        ("=ROUNDUP(-0.012,1)", "-0.1"),
    ];
    for (row, (expr, _)) in cases.iter().enumerate() {
        sheet.edit(Cell { row, col: 3 }, expr).unwrap();
    }
    let results = formula::calculate(&sheet, &AtomicBool::new(false), |_| {});
    for (row, (expr, expected)) in cases.iter().enumerate() {
        let value = results[&Cell { row, col: 3 }].as_ref().map_or_else(|code| code.to_string(), Value::display);
        assert_eq!(value, *expected, "{expr}");
    }
}
