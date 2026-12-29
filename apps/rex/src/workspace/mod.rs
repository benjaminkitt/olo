//! Workspace operations use the latest server view. The window owns its
//! layers, including the layout hidden behind each zoom.

use olo_rex_client::{BlockInfo, LayerKind, LayerState, LayerView, LayoutNode, WindowView};

pub(crate) static HOST_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

mod arrange;
pub(crate) use arrange::{Arrangement, Site};
mod close;
mod layout;
pub(crate) use close::{Close, Closing};
mod operations;
mod transfer;
pub(crate) use layout::{after_split, balance, move_target, resize, tab_index};
pub(crate) use operations::{Edit, Label, Pin, Submission, minimize, restorable};
pub(crate) use transfer::{Tab, Transfer};

/// The header follows the focused pane in a floating split. A missing
/// tree means the layer shows just that pane.
pub(crate) struct Surface<'a> {
    pub layer: &'a LayerView,
    pub head: &'a BlockInfo,
    pub tree: Option<&'a LayoutNode>,
    pub zoomed: bool,
}

pub(crate) fn block<'a>(layer: &'a LayerView, id: &str) -> Option<&'a BlockInfo> {
    layer.blocks.iter().find(|b| !id.is_empty() && b.block_id == id)
}

fn first<'a>(layer: &'a LayerView, node: &LayoutNode) -> Option<&'a BlockInfo> {
    if let Some(split) = &node.split { first(layer, &split.before).or_else(|| first(layer, &split.after)) } else { block(layer, node.block_id.as_deref()?) }
}

fn contains(node: &LayoutNode, id: &str) -> bool {
    if let Some(split) = &node.split { contains(&split.before, id) || contains(&split.after, id) } else { node.block_id.as_deref() == Some(id) }
}

fn surface<'a>(window: &WindowView, layer: &'a LayerView) -> Option<Surface<'a>> {
    if layer.layer_state() == LayerState::Minimized {
        return None;
    }
    let placed = |id: &str| block(layer, id).filter(|_| layer.layout.as_ref().is_none_or(|tree| contains(tree, id)));
    // Before API 21 a tiled zoom used the same field as a floating zoom.
    let tile = (layer.layer_kind() == LayerKind::Tiled).then_some(window.tiled_zoomed_block_id.as_deref()).flatten();
    if let Some(head) = tile.and_then(placed).or_else(|| window.zoomed_block_id.as_deref().and_then(placed)) {
        return Some(Surface { layer, head, tree: None, zoomed: true });
    }
    let (head, tree) = match &layer.layout {
        Some(root) => {
            let head = window.focused_block_id.as_deref().and_then(placed).or_else(|| first(layer, root))?;
            (head, root.split.is_some().then_some(root))
        }
        None => (layer.blocks.first().filter(|b| !b.block_id.is_empty())?, None),
    };
    Some(Surface { layer, head, tree, zoomed: false })
}

/// Paint from back to front. A zoomed float covers the panes without
/// changing their saved geometry or the order of the other floats.
pub(crate) fn surfaces(window: &WindowView) -> impl Iterator<Item = Surface<'_>> {
    let mut front = None;
    let mut layers = window.layers.iter().filter_map(|layer| surface(window, layer));
    std::iter::from_fn(move || {
        for layer in &mut layers {
            if layer.zoomed && layer.layer.layer_kind() == LayerKind::Floating {
                front = Some(layer);
            } else {
                return Some(layer);
            }
        }
        front.take()
    })
}

pub(crate) fn visible_blocks(window: &WindowView) -> Vec<&str> {
    fn visit<'a>(layer: &'a LayerView, node: &'a LayoutNode, shown: &mut Vec<&'a str>) {
        if let Some(split) = &node.split {
            visit(layer, &split.before, shown);
            visit(layer, &split.after, shown);
        } else if let Some(id) = node.block_id.as_deref()
            && block(layer, id).is_some()
        {
            shown.push(id);
        }
    }
    let mut shown = Vec::new();
    for surface in surfaces(window) {
        if let Some(root) = surface.tree {
            visit(surface.layer, root, &mut shown);
        } else {
            shown.push(&surface.head.block_id);
        }
    }
    shown
}

pub(crate) fn focused(window: &WindowView) -> Option<&str> {
    let mut shown = surfaces(window);
    let first = shown.next()?;
    let id = window.focused_block_id.as_deref();
    if id == Some(first.head.block_id.as_str()) {
        return Some(&first.head.block_id);
    }
    if let Some(id) = id
        && shown.any(|layer| layer.head.block_id == id)
    {
        return Some(id);
    }
    Some(&first.head.block_id)
}

pub(crate) fn zoomed(window: &WindowView) -> bool {
    surfaces(window).any(|layer| layer.zoomed)
}

pub(crate) fn preferences() -> crate::settings::otalk::WorkspaceSettings {
    use crate::settings::otalk::{Confirm, WorkspaceSettings};
    if crate::alternate::profile().is_some() { crate::settings::otalk::current().workspace() } else { WorkspaceSettings { confirm: Confirm::Never, ..Default::default() } }
}

/// Project a deliberate focus change while the numbered reply is in
/// flight. A float taking focus does not disturb the tiled zoom below.
pub(crate) fn focus(window: &mut WindowView, id: &str) {
    let Some(layer) = window.layers.iter_mut().find(|l| block(l, id).is_some()) else { return };
    if layer.layer_state() == LayerState::Minimized {
        layer.state = Some("normal".into());
    }
    let tiled = layer.layer_kind() == LayerKind::Tiled;
    if tiled && window.tiled_zoomed_block_id.as_deref() != Some(id) {
        window.tiled_zoomed_block_id = None;
    }
    if let Some(previous) = window.zoomed_block_id.as_deref()
        && previous != id
        && (tiled || window.layers.iter().any(|l| l.layer_kind() == LayerKind::Floating && block(l, previous).is_some()))
    {
        window.zoomed_block_id = None;
    }
    window.focused_block_id = Some(id.into());
}

/// Check both names and counts. In particular, a third pane or a moved
/// anchor invalidates permission to clean up the temporary pane.
pub(crate) fn new_tab_placement(view: &olo_rex_client::SessionView, tab: &str, anchor: &str, moved: Option<&str>) -> bool {
    if tab.is_empty() || anchor.is_empty() || moved.is_some_and(|id| id.is_empty() || id == anchor) {
        return false;
    }
    view.find_block(anchor).is_some_and(|(w, _, _)| w.window_id == tab && w.all_blocks().count() == 1 + usize::from(moved.is_some()) && moved.is_none_or(|id| w.find_block(id).is_some()))
}

#[cfg(test)]
mod tests;
