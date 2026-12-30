use super::*;

const SHEET: &str = "Sheet1";

fn command(n: &Node) -> Option<&'static str> {
    olo_tables::Workspace::sheet_command_label(n.string("command")).map(tr)
}

pub(super) fn mark(n: &Node, _mode: &str) -> Option<Mark> {
    // Switching the grid to formulas leaves the entry and result for C1
    // unchanged. Statistics apply only to a selection of several cells.
    Some(match n.kind.as_str() {
        "CellAddress" => Mark::Field("C1".into()),
        "FormulaBar" => Mark::Entry("=A1*B1".into()),
        "FormulaAction" => {
            let (caption, _) = olo_tables::Workspace::formula_action(n.string("function"))?;
            Mark::Action(tr(caption))
        }
        "SheetTabs" => Mark::Field(SHEET.into()),
        "WorkbookTitle" => Mark::Text(format!("{}.olotables", tr("Untitled"))),
        "SelectionSummary" => Mark::Text("48".into()),
        "SheetCommand" => Mark::Action(command(n)?),
        _ => return None,
    })
}

pub(super) fn detail(n: &Node, mode: &str) -> Option<Detail> {
    Some(match n.kind.as_str() {
        "SheetInspector" => Detail::Heading(tr(match mode {
            "format" => "Format Cells",
            "sheet" => "Sheet",
            "data" => "Sort and Filter",
            "rules" => "Validation",
            "find" => "Find and Replace",
            "pivot" => "Pivot Table",
            "charts" => "Charts",
            "page" => "Page Setup",
            "history" => "History",
            _ => return None,
        })),
        "CellTypography" => Detail::Value(tr("Font"), format!("{} 12", tr("System font"))),
        "CellColors" => Detail::Value(tr("Colors"), tr("Default").into()),
        "NumberFormats" => Detail::Value(tr("Number format"), tr("General").into()),
        "SheetSettings" => Detail::Value(tr("Sheet name"), SHEET.into()),
        "RangeNames" => Detail::Label(tr("Named ranges")),
        "CellDimensions" => Detail::Value(tr("Cell size"), "112 × 24".into()),
        "SortRows" => Detail::Value(tr("Column"), "A".into()),
        "RowFilter" => Detail::Label(tr("Filter rows")),
        "CellValidation" => Detail::Value(tr("Rule"), tr("Checkbox").into()),
        "FindCells" => {
            let replace = n.props.get("replace").and_then(|v| v.as_bool()).unwrap_or(true);
            Detail::Label(if replace { tr("Replace with") } else { tr("Find") })
        }
        // With only C1 selected, Tables offers the used range A1:C4.
        // The pivot groups by its first column and sums the last.
        "PivotFields" => Detail::Value(tr("Pivot Table"), format!("A · {} C", tr("Sum"))),
        "ChartSettings" => Detail::Value(tr("Chart Type"), format!("{} · A1:C4", tr("Line"))),
        "PrintArea" => Detail::Value(tr("Print area"), tr("Auto").into()),
        "PrintHeaders" => Detail::Toggle(tr("Fit to width"), true),
        "SheetHistory" => Detail::Label(tr("Start")),
        "SheetCommand" => Detail::Action(command(n)?),
        _ => return None,
    })
}

pub(super) fn gutter(width: f32) -> f32 {
    // Keep the whole formula visible in C1 before adding row numbers.
    if width >= 192. {
        48.
    } else if width >= 156. {
        28.
    } else {
        0.
    }
}

pub(super) fn sheet(g: &mut Painter, b: Rect, p: &Palette, formulas: bool) {
    // Keep A1:C4 as the used range. Only the surrounding blank cells
    // and their headings grow with the preview.
    const HEADINGS: [&str; 27] = ["", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z"];
    let width = f32::from(b.size.width);
    let height = f32::from(b.size.height);
    if height < m::LIST_ROW {
        return;
    }
    // The editor starts at 112 × 24. Fit whole cells to this well,
    // with a bounded number of nodes even on very large surfaces.
    let columns = ((width - gutter(width)) / 112.).round().clamp(3., (HEADINGS.len() - 1) as f32) as usize;
    let rows = if height < m::LIST_ROW + m::LABEL_ROW { 0 } else { ((height - m::LIST_ROW) / m::CONTROL_HEIGHT).round().clamp(1., 128.) as usize };
    let results = if formulas { ["=A1*B1", "=A2*B2", "=A3*B3", "=A4*B4"] } else { ["48", "42", "27", "55"] };
    let inputs = [("12", "4"), ("7", "6"), ("9", "3"), ("11", "5")];
    let numbers = (1..=rows).map(|i| i.to_string()).collect::<Vec<_>>();
    let mut cells = vec![""; (rows + 1) * (columns + 1)];
    cells[..=columns].copy_from_slice(&HEADINGS[..=columns]);
    for (i, row) in cells.chunks_exact_mut(columns + 1).skip(1).enumerate() {
        row[0] = &numbers[i];
        if let Some(&(a, b)) = inputs.get(i) {
            row[1..=3].copy_from_slice(&[a, b, results[i]]);
        }
    }
    let lines = cells.chunks_exact(columns + 1).collect::<Vec<_>>();
    grid(g, b, p, &lines, true);
}
