//! The original SheetEditor has no script children. Map it onto the same
//! typed controls as DocumentModel so existing installations keep working.

use olo_kit::parts::Part;
use serde_json::json;
use std::sync::{Arc, OnceLock};

use crate::inspector::Section;

fn leaf(kind: &str) -> Part {
    Part { kind: kind.into(), ..Default::default() }
}
fn group(kind: &str, children: Vec<Part>) -> Part {
    Part { children, ..leaf(kind) }
}

fn commands(ids: &[&str]) -> Part {
    let mut row = group(
        "Row",
        ids.iter()
            .map(|command| {
                let mut button = leaf("SheetCommand");
                button.props.insert("command".into(), json!(command));
                if *command == "clear-format" {
                    button.props.insert("grow".into(), json!(1));
                }
                button
            })
            .collect(),
    );
    row.props.insert("wrap".into(), json!(true));
    row
}

fn controls(section: Section) -> Vec<Part> {
    match section {
        Section::Format => vec![
            leaf("CellTypography"),
            commands(&["bold", "italic", "underline"]),
            leaf("CellColors"),
            leaf("NumberFormats"),
            commands(&["number", "currency", "percent", "date"]),
            commands(&["apply-format", "clear-format"]),
        ],
        Section::Sheet => vec![
            leaf("SheetSettings"),
            commands(&["rename-sheet", "duplicate-sheet"]),
            leaf("RangeNames"),
            commands(&["define-name", "remove-name"]),
            leaf("CellDimensions"),
            commands(&["resize-cells", "freeze"]),
        ],
        Section::Data => vec![leaf("SortRows"), commands(&["sort-asc", "sort-desc"]), leaf("RowFilter"), commands(&["filter", "clear-filter"]), commands(&["rules", "pivot"])],
        Section::Rules => vec![leaf("CellValidation"), commands(&["apply-rule", "remove-rule"])],
        Section::Find => vec![leaf("FindCells"), commands(&["find-previous", "find-again"]), commands(&["replace", "replace-all"])],
        Section::Pivot => vec![leaf("PivotFields"), commands(&["create-pivot", "refresh-pivot"])],
        Section::Charts => vec![leaf("ChartPreview"), leaf("ChartSettings"), commands(&["add-chart", "change-chart", "remove-chart"])],
        Section::Page => vec![leaf("PrintArea"), commands(&["use-area"]), leaf("PrintHeaders"), commands(&["apply-page", "print", "export-pdf"])],
        Section::History => vec![leaf("SheetHistory")],
    }
}

fn strip() -> Part {
    let buttons = [
        ("open", "folder-open", false),
        ("save", "save-document", false),
        ("", "", false),
        ("undo", "undo", false),
        ("redo", "redo", false),
        ("", "", false),
        ("bold", "format-bold", true),
        ("italic", "format-italic", true),
        ("underline", "format-underline", true),
        ("", "", false),
        ("align-left", "align-left", true),
        ("align-center", "align-center", true),
        ("align-right", "align-right", true),
        ("", "", false),
        ("format", "font", false),
        ("data", "query", false),
        ("add-sheet", "insert-table", false),
        (" ", "", false),
        ("print", "printer", false),
        ("history", "datetime", true),
        ("sidebar", "preferences", true),
    ];
    let mut bar = group(
        "ToolStrip",
        buttons
            .iter()
            .map(|&(command, icon, toggle)| {
                if command.is_empty() {
                    return leaf("Line");
                }
                if command == " " {
                    return leaf("Space");
                }
                let mut item = leaf("ToolButton");
                item.props.insert("command".into(), json!(command));
                item.props.insert("icon".into(), json!(icon));
                item.props.insert("toggle".into(), json!(toggle));
                item
            })
            .collect(),
    );
    bar.key = "tables-tools".into();
    bar
}

pub fn layout(section: Section) -> Arc<Part> {
    static LAYOUT: [OnceLock<Arc<Part>>; 9] = [const { OnceLock::new() }; 9];
    LAYOUT[section as usize]
        .get_or_init(|| {
            let mut sum = leaf("FormulaAction");
            sum.props.insert("function".into(), json!("sum"));
            let mut main = group("Column", vec![group("Row", vec![leaf("CellAddress"), leaf("FormulaBar"), sum]), leaf("SheetGrid")]);
            main.props.insert("grow".into(), json!(1));
            let area = group("SheetSplit", vec![group("SheetInspector", controls(section)), main]);
            let status = group("Row", vec![leaf("SheetProgress"), leaf("FormulaHints"), leaf("SheetTabs"), leaf("WorkbookTitle"), leaf("SelectionSummary")]);
            Arc::new(group("DocumentModel", vec![strip(), area, status]))
        })
        .clone()
}
