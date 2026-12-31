//! The sample selects flowers in garden.sqlite. The pending edit belongs to
//! species, so the records and the query both show the same three flowers.

use super::*;

pub(super) fn mark(n: &Node, mode: &str) -> Option<Mark> {
    use Mark::{Action, Field, Group, Space, Text, Tool};
    Some(match n.kind.as_str() {
        "ConnectionPicker" => Field("garden.sqlite".into()),
        "TransactionBar" => Group(vec![Text(olo_kit::tr!("Pending changes · {}", 1)), Space, Action(tr("Roll Back…")), Action(tr("Review…")), Action(tr("Commit…"))]),
        "TableFilter" if mode == "browse" => Group(vec![Text(tr("All columns").into()), Field(tr("Search table").into()), Action(tr("Find")), Action(tr("Clear"))]),
        "RowActions" if mode == "browse" => Group(vec![Action(tr("Add Row…")), Action(tr("Edit Row…")), Action(tr("Delete Row…"))]),
        "PageNavigation" if matches!(mode, "browse" | "query") => Group(vec![Space, Text(olo_kit::tr!("Rows {} to {}", 1, 3)), Tool("←", false), Tool("→", false)]),
        "SqlTabs" if mode == "query" => Text(olo_kit::tr!("Query {}", 1)),
        "SqlActions" if mode == "query" => {
            let run = Action(tr("Run"));
            if n.props.get("plan").is_none_or(|p| p == true) { Group(vec![run, Action(tr("Plan"))]) } else { run }
        }
        "ResultTabs" if mode == "query" => Text(olo_kit::tr!("Result {}", 1)),
        "TransactionActions" => Group(vec![Action(tr("Undo")), Action(tr("Redo")), Action(tr("Back")), Action(tr("Roll Back…")), Action(tr("Commit…"))]),
        "RelationshipActions" => Group(vec![Action(tr("Done")), Action(tr("Follow Key"))]),
        _ => return None,
    })
}

pub(super) fn detail(n: &Node, _mode: &str) -> Option<Detail> {
    Some(match n.kind.as_str() {
        "OperationList" => Detail::Value(tr("Operation"), format!("{} · species · 1", tr("Edit Row"))),
        "ChangePreview" => Detail::Value("Iris", format!("{} 2024 → {} 2025", tr("Before"), tr("After"))),
        "RelationshipMap" => Detail::Value(tr("Relationships"), "flowers → species".into()),
        "RelationshipList" => Detail::Value(tr("Foreign key"), "flowers.name → species.name".into()),
        _ => return None,
    })
}
