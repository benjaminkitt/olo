//! Resolve edits against server split IDs. Never rebuild a layout from
//! labels or from the order of a layer's block descriptions.

use olo_rex_client::{LayerView, LayoutNode, SplitDirection, SplitNode, WindowView};

pub(crate) fn tab_index(index: i64, count: usize) -> Option<usize> {
    match index {
        -1 => count.checked_sub(1),
        _ => usize::try_from(index).ok()?.checked_sub(1).filter(|&i| i < count),
    }
}

fn axis(direction: &str) -> Option<(SplitDirection, bool)> {
    use SplitDirection::*;
    match direction {
        "left" => Some((Horizontal, true)),
        "right" => Some((Horizontal, false)),
        "up" => Some((Vertical, true)),
        "down" => Some((Vertical, false)),
        _ => None,
    }
}

fn layer<'a>(window: &'a WindowView, id: &str) -> Option<&'a LayerView> {
    window.layers.iter().find(|layer| super::block(layer, id).is_some())
}

/// From the pane outward, with the side of the divider the pane is on.
fn path<'a>(node: &'a LayoutNode, id: &str, out: &mut Vec<(&'a SplitNode, bool)>) -> Option<&'a LayoutNode> {
    let Some(split) = &node.split else { return (node.block_id.as_deref() == Some(id)).then_some(node) };
    for (child, before) in [(&split.before, true), (&split.after, false)] {
        if let Some(leaf) = path(child, id, out) {
            out.push((split, before));
            return Some(leaf);
        }
    }
    None
}

/// Find the facing edge of the adjacent subtree. Where the edge has
/// multiple panes, use the one nearest the centre of the original pane.
/// The server gives *all* rects in window coordinates, including floats.
pub(crate) fn move_target<'a>(window: &'a WindowView, id: &str, direction: &str) -> Option<&'a str> {
    let (axis, negative) = axis(direction)?;
    let layer = layer(window, id)?;
    let mut ancestors = Vec::new();
    let pane = path(layer.layout.as_ref()?, id, &mut ancestors)?;
    let (divider, _) = ancestors.into_iter().find(|(s, before)| s.direction == axis && *before != negative)?;
    let mut neighbor = if negative { &*divider.before } else { &*divider.after };
    let perpendicular = usize::from(axis == SplitDirection::Horizontal);
    let center = pane.rect[perpendicular] + pane.rect[perpendicular + 2] / 2.;
    while let Some(split) = &neighbor.split {
        let before = if split.direction == axis { !negative } else { center <= split.after.rect[perpendicular] };
        neighbor = if before { &split.before } else { &split.after };
    }
    let target = neighbor.block_id.as_deref().filter(|&target| target != id)?;
    Some(&super::block(layer, target)?.block_id)
}

/// A keyboard step moves the facing divider. A pane at the edge of the
/// layer instead moves the divider on its other side in that direction.
pub(crate) fn resize(window: &WindowView, id: &str, direction: &str, percent: f64) -> Option<(String, f64)> {
    let (axis, negative) = axis(direction)?;
    if !percent.is_finite() || percent <= 0. {
        return None;
    }
    let mut ancestors = Vec::new();
    path(layer(window, id)?.layout.as_ref()?, id, &mut ancestors)?;
    let split = ancestors.iter().find(|(s, before)| s.direction == axis && *before != negative).or_else(|| ancestors.iter().find(|(s, _)| s.direction == axis))?.0;
    let delta = if negative { -percent } else { percent };
    let ratio = split.ratio + delta / 100.;
    (ratio > 0. && ratio < 1. && ratio != split.ratio).then(|| (split.split_id.clone(), ratio))
}

/// Consecutive splits along one axis form a run of equal columns or
/// rows. A perpendicular subtree occupies one slot in that run.
pub(crate) fn balance(window: &WindowView, id: &str) -> Vec<(String, f64)> {
    fn visit(node: &LayoutNode, parent: SplitDirection, changes: &mut Vec<(String, f64)>) -> usize {
        let Some(split) = &node.split else { return 1 };
        let left = visit(&split.before, split.direction, changes);
        let right = visit(&split.after, split.direction, changes);
        let ratio = left as f64 / (left + right) as f64;
        if split.direction != SplitDirection::Other && (split.ratio - ratio).abs() > f64::EPSILON {
            changes.push((split.split_id.clone(), ratio));
        }
        if split.direction == parent { left + right } else { 1 }
    }

    let mut changes = Vec::new();
    if let Some(node) = layer(window, id).and_then(|l| l.layout.as_ref()).filter(|root| super::contains(root, id)) {
        visit(node, SplitDirection::Other, &mut changes);
    }
    changes
}

/// A split response can arrive after the user moves or closes the pane.
/// Auto-balance only while the two leaves still share their divider.
pub(crate) fn after_split(view: &olo_rex_client::SessionView, anchor: &str, added: &str) -> Option<Vec<(String, f64)>> {
    let (window, layer, _) = view.find_block(anchor)?;
    let mut parents = Vec::new();
    path(layer.layout.as_ref()?, anchor, &mut parents)?;
    let (split, before) = parents.first()?;
    let other = if *before { &split.after } else { &split.before };
    if added == anchor || other.block_id.as_deref() != Some(added) || super::block(layer, added).is_none() {
        return None;
    }
    Some(balance(window, anchor))
}
