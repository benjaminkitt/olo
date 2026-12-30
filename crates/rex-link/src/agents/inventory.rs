//! Validate Rex's session and window inventories before deciding a tab
//! is gone. The desktop and the host service require the same evidence.

use std::collections::{HashMap, HashSet};
use serde_json::Value;

#[derive(Default)]
pub struct Inventory {
    pub windows: HashSet<String>,
    pub blocks: HashMap<String, String>,
    pub active: Option<String>,
    pub revision: Option<u64>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn inventory_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| valid_id(id))
}

/// What a `session.view` reply says, validated whole.
///
/// A view that contradicts itself is no proof of anything: a reply that
/// names an active window it doesn't list, or a window's focus, zoom or
/// layer layout naming a block that window or layer doesn't hold, is
/// refused as incomplete. So is a missing or duplicated id. Nothing
/// supplied is nothing checked (Astra, BUG-1 2).
pub fn session(view: &Value, session: &str) -> Result<Inventory, String> {
    let invalid = |problem: &str| format!("session.view {problem}");
    if view["session_id"].as_str() != Some(session) {
        return Err(invalid("did not identify the requested session"));
    }
    let windows = view["windows"].as_array().ok_or_else(|| invalid("is missing the windows array"))?;
    // (Omitted or null optional data is nothing checked; a supplied one
    // of the wrong shape is a malformed reply, not an omission.)
    let active = match view.get("active_window_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if valid_id(id) => Some(id.clone()),
        Some(_) => return Err(invalid("has an invalid active window id")),
    };
    let mut inventory = Inventory { active, ..Default::default() };
    inventory.revision = match view.get("revision") {
        None | Some(Value::Null) => None,
        Some(revision) => Some(revision.as_u64().ok_or_else(|| invalid("has an invalid revision"))?),
    };
    for w in windows {
        let wid = inventory_id(&w["window_id"]).ok_or_else(|| invalid("has an invalid window id"))?;
        if !inventory.windows.insert(wid.to_owned()) {
            return Err(invalid("has a duplicate window id"));
        }
        let mut in_window: HashSet<&str> = HashSet::new();
        let layers = w["layers"].as_array().ok_or_else(|| invalid("is missing a window's layers array"))?;
        for layer in layers {
            let blocks = layer["blocks"].as_array().ok_or_else(|| invalid("is missing a layer's blocks array"))?;
            let mut in_layer: HashSet<&str> = HashSet::new();
            for block in blocks {
                let bid = inventory_id(&block["block_id"]).ok_or_else(|| invalid("has an invalid block id"))?;
                if inventory.blocks.insert(bid.to_owned(), wid.to_owned()).is_some() {
                    return Err(invalid("has a duplicate block id"));
                }
                in_layer.insert(bid);
                in_window.insert(bid);
            }
            match layer.get("layout") {
                None | Some(Value::Null) => {}
                Some(layout) => {
                    let leaves = layout_leaves(layout).ok_or_else(|| invalid("has a malformed layout"))?;
                    for leaf in leaves {
                        if !in_layer.contains(leaf) {
                            return Err(invalid("has a layout naming a block its layer doesn't hold"));
                        }
                    }
                }
            }
        }
        for key in ["focused_block_id", "zoomed_block_id"] {
            match w.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::String(id)) if in_window.contains(id.as_str()) => {}
                Some(Value::String(_)) => return Err(invalid("names a window's block it doesn't hold")),
                Some(_) => return Err(invalid("has an invalid block reference")),
            }
        }
    }
    if let Some(active) = &inventory.active
        && !inventory.windows.contains(active)
    {
        return Err(invalid("names an active window it doesn't list"));
    }
    Ok(inventory)
}

/// The blocks a layer's layout tree names, each as the server wrote it.
///
/// A node is exactly one of a leaf (a valid `block_id`, its `split`
/// absent or null) or a split (both `before` and `after`, its
/// `block_id` absent or null): one that is both, neither, or a split
/// missing a branch is no layout at all, and neither is one naming a
/// block twice (Astra, BUG-1 1 and 6). `"split": null` on a leaf is
/// how the desktop's own `LayoutNode` writes an absent split
/// (`crates/rex/src/model.rs`), so it is valid.
fn layout_leaves(layout: &Value) -> Option<HashSet<&str>> {
    let mut out: HashSet<&str> = HashSet::new();
    let mut stack = vec![layout];
    while let Some(node) = stack.pop() {
        if !node.is_object() {
            return None;
        }
        let block = match node.get("block_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if valid_id(id) => Some(id.as_str()),
            Some(_) => return None,
        };
        match node.get("split") {
            None | Some(Value::Null) => {
                // (A block named twice in one layout is no layout: a failed
                // insert says so, once.)
                if !out.insert(block?) {
                    return None;
                }
            }
            Some(split) => {
                if block.is_some() {
                    return None;
                }
                let split = split.as_object()?;
                stack.push(split.get("before")?);
                stack.push(split.get("after")?);
            }
        }
    }
    Some(out)
}

/// A missing, malformed or duplicate session ID makes the list inconclusive.
pub fn sessions(list: &Value) -> Result<Vec<String>, String> {
    let Some(sessions) = list["sessions"].as_array() else {
        return Err("session.list reply missing `sessions` array".into());
    };
    let mut seen = HashSet::with_capacity(sessions.len());
    let mut ids = Vec::with_capacity(sessions.len());
    for s in sessions {
        let Some(id) = inventory_id(&s["session_id"]).filter(|id| seen.insert(*id)) else {
            return Err("session.list has an invalid or duplicate session id".into());
        };
        ids.push(id.to_owned());
    }
    Ok(ids)
}
