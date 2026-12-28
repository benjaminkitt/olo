//! One kit control owns the cursor, the pinned headings and the scroll
//! position. The worker receives an edit only for the cell that requested it.

use super::*;
use olo_kit::{
    widgets::{ToggleChange, ToggleHeading, ToggleMatrix, ToggleMatrixState, inline_error},
    words::count,
};
use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct Binding {
    pub(super) grid: ToggleMatrixState,
    owner: Weak<()>,
    origin: (u32, u32),
}

impl Binding {
    pub(super) fn sync(&mut self, node: &Node, owner: &Arc<()>) {
        let origin = (node.start, node.end);
        let owner = Arc::downgrade(owner);
        if !self.owner.ptr_eq(&owner) || self.origin != origin || node.flag("away") {
            self.grid.cancel_press();
            self.owner = owner;
            self.origin = origin;
        }
    }
}

fn list<'a>(n: &'a Node, property: &str) -> &'a [Value] {
    n.props.get(property).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn message<'a>(n: &'a Node, property: &str) -> Option<&'a str> {
    let text = n.string(property);
    (!text.trim().is_empty()).then_some(text)
}

fn headings(n: &Node, names: &str, short: &str, keys: &str) -> Vec<ToggleHeading> {
    let keys = list(n, keys);
    let short = list(n, short);
    list(n, names)
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let label = name.as_str().unwrap_or_default();
            // An explicit key can contain any of the characters used for a
            // position. Keep the two cases distinct even if the app adds keys.
            let id = keys.get(index).and_then(Value::as_str).map_or_else(|| format!("@{index}:{label}"), |key| format!("={key}"));
            let heading = ToggleHeading::new(id, label.to_owned());
            match short.get(index).and_then(Value::as_str) {
                Some(label) => heading.short(label.to_owned()),
                None => heading,
            }
        })
        .collect()
}

fn index(n: &Node, names: &str, keys: &str, id: &str, previous: usize) -> Option<usize> {
    let keys = list(n, keys);
    if let Some(key) = id.strip_prefix('=') {
        return keys.iter().position(|item| item.as_str() == Some(key));
    }
    let name = list(n, names).get(previous)?.as_str()?;
    (keys.is_empty() && id == format!("@{previous}:{name}")).then_some(previous)
}

// A row or column can move while an edit waits in the window queue.
// Without explicit keys the position must still have its original label.
pub(crate) fn resolve(n: &Node, edit: &ToggleChange, args: &mut [Value]) -> bool {
    let [row, column, Value::Bool(on)] = args else { return false };
    if n.kind != "ToggleMatrix" || !n.callbacks.contains_key("change") || n.flag("disabled") || n.flag("away") || message(n, "locked").is_some() || *on != edit.on {
        return false;
    }
    let Some(r) = index(n, "rows", "row_keys", edit.row_key.as_str(), edit.row) else { return false };
    let Some(c) = index(n, "columns", "column_keys", edit.column_key.as_str(), edit.column) else { return false };
    if n.toggle_cell_value(r, c).is_none() {
        return false;
    }
    *row = r.into();
    *column = c.into();
    true
}

fn title(n: &Node, rows: usize, columns: usize) -> String {
    let name = message(n, "name").unwrap_or_else(|| olo_kit::tr!("Table"));
    let rows = count(rows as u64, "{n} row", "{n} rows");
    let columns = count(columns as u64, "{n} column", "{n} columns");
    format!("{name}, {rows}, {columns}")
}

pub(super) fn draw(n: &Node, binding: &Binding, row: bool, cx: &mut Cx<Window>) -> Element {
    let mut root = div().flex().flex_col().min_h_0().min_w_0().gap(px(m::TIGHT)).overflow_hidden();
    let grow = if row { n.number("grow").is_none() && n.number("width").is_none() && n.number("fill_width").is_none() } else { layout::fill_stack(n, false) };
    if grow {
        root = root.flex_1();
    }
    let problem = message(n, "problem");
    if list(n, "rows").is_empty() || list(n, "columns").is_empty() {
        return root.justify_center().child(match problem {
            Some(text) => inline_error(text.to_owned()),
            None => StringView::new(message(n, "empty").unwrap_or_else(|| olo_kit::tr!("No items")).to_owned()).dim(true).centred(true).lines(3).into_element(),
        });
    }
    let rows = headings(n, "rows", "short_rows", "row_keys");
    let columns = headings(n, "columns", "short_columns", "column_keys");
    let name = title(n, rows.len(), columns.len());
    let values = list(n, "values").iter().map(|row| row.as_array().into_iter().flatten().filter_map(Value::as_bool).collect()).collect();
    let current = n.props.get("current").and_then(Value::as_u64).map(|v| v as usize);
    let locked = message(n, "locked");
    let mut matrix = ToggleMatrix::new(n.key.clone(), &binding.grid, rows, columns, values).name(name).current(current).enabled(!n.flag("disabled"));
    if locked.is_none() && !n.flag("disabled") && n.callbacks.contains_key("change") {
        let key = n.key.clone();
        let origin = binding.origin;
        let owner = binding.owner.clone();
        matrix = matrix.on_change(cx.listener(move |w: &mut Window, edit: &ToggleChange, cx| {
            if !w.controls.matrices.get(&key).is_some_and(|current| current.owner.ptr_eq(&owner)) {
                return;
            }
            let args = vec![edit.row.into(), edit.column.into(), edit.on.into()];
            w.invoke_guarded(&key, "change", args, gestures::Guard::Matrix(origin, Box::new(edit.clone())), cx);
        }));
    }
    root = root.child(matrix.into_element().flex_1().min_h_0().min_w_0());
    if let Some(text) = locked {
        root = root.child(StringView::new(text.to_owned()).small(true).dim(true).lines(2).into_element().flex_shrink_0());
    }
    if let Some(text) = problem {
        root = root.child(inline_error(text.to_owned()).flex_shrink_0());
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_queued_click_follows_both_axes_and_cannot_cross_a_lock() {
        let mut n = Node {
            kind: "ToggleMatrix".into(),
            callbacks: [("change".into(), 1)].into(),
            props: [
                ("rows".into(), json!(["Tap", "Tap"])),
                ("columns".into(), json!(["Late", "Early"])),
                ("row_keys".into(), json!(["B", "A"])),
                ("column_keys".into(), json!(["L", "@1/E"])),
                ("values".into(), json!([[false, false], [false, false]])),
            ]
            .into(),
            ..Default::default()
        };
        let edit = ToggleChange { row: 0, column: 0, row_key: "=A".into(), column_key: "=@1/E".into(), on: true };
        let mut args = [json!(0), json!(0), json!(true)];
        assert!(resolve(&n, &edit, &mut args));
        assert_eq!(args, [json!(1), json!(1), json!(true)]);
        n.props.insert("locked".into(), json!("Review only"));
        assert!(!resolve(&n, &edit, &mut args));
        n.props.remove("locked");
        n.props.insert("row_keys".into(), json!(["B", "C"]));
        assert!(!resolve(&n, &edit, &mut args));
        n.props.remove("row_keys");
        n.props.remove("column_keys");
        assert!(!resolve(&n, &edit, &mut args));
        let by_position = ToggleChange { row_key: "@0:Tap".into(), column_key: "@0:Late".into(), ..edit };
        assert!(resolve(&n, &by_position, &mut args));
        n.props.insert("columns".into(), json!(["Early", "Late"]));
        assert!(!resolve(&n, &by_position, &mut args));
    }
}
