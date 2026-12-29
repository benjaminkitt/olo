//! A layout edit from a menu can wait while another client changes the
//! tab. Record the ordered split and leaf IDs on both sides of a swap.
//! A resize keeps that structure. A move or a replaced branch does not.

use super::{block, focused, visible_blocks};
use olo_rex_client::{LayerView, LayoutNode, SessionView, SplitDirection};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Pane(String),
    Split(String, SplitDirection),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Site {
    tab: String,
    layer: String,
    pane: String,
    structure: Vec<Part>,
}

impl Site {
    pub(crate) fn read(view: &SessionView, id: &str) -> Option<Self> {
        fn visit(layer: &LayerView, node: &LayoutNode, parts: &mut Vec<Part>) -> Option<()> {
            match (&node.split, node.block_id.as_deref()) {
                (Some(s), None) if !s.split_id.is_empty() && s.direction != SplitDirection::Other => {
                    parts.push(Part::Split(s.split_id.clone(), s.direction));
                    visit(layer, &s.before, parts)?;
                    visit(layer, &s.after, parts)?;
                }
                (None, Some(pane)) if block(layer, pane).is_some() => parts.push(Part::Pane(pane.into())),
                _ => return None,
            }
            Some(())
        }

        let (tab, layer, _) = view.find_block(id)?;
        if id.is_empty() || !visible_blocks(tab).contains(&id) {
            return None;
        }
        let mut structure = Vec::new();
        if let Some(root) = &layer.layout {
            visit(layer, root, &mut structure)?;
        } else if layer.blocks.len() == 1 {
            structure.push(Part::Pane(id.into()));
        } else {
            return None;
        }
        let mut ids = std::collections::HashSet::new();
        let repeated = structure.iter().any(|part| match part {
            Part::Split(id, _) | Part::Pane(id) => !ids.insert(id.as_str()),
        });
        if repeated || !structure.iter().any(|part| matches!(part, Part::Pane(p) if p == id)) {
            return None;
        }
        Some(Self { tab: tab.window_id.clone(), layer: layer.layer_id.clone(), pane: id.into(), structure })
    }

    pub(crate) fn current(&self, view: &SessionView) -> bool {
        Self::read(view, &self.pane).as_ref() == Some(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    Swap(Site),
    Split { anchor: String, axis: &'static str, before: bool, percent: u8, pair: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Arrangement {
    session: String,
    source: Site,
    change: Change,
}

impl Arrangement {
    pub fn source(view: &SessionView) -> Option<&str> {
        focused(view.active_window().or_else(|| view.windows.first())?)
    }

    /// The selected pane and its ancestors, nearest first. The number
    /// of leaves gives each ancestor a distinct label in the dialog.
    pub fn anchors(view: &SessionView, id: &str) -> Vec<(String, usize)> {
        fn visit(tree: &LayoutNode, pane: &str, rows: &mut Vec<(String, usize)>) -> (bool, usize) {
            let Some(s) = &tree.split else { return (tree.block_id.as_deref() == Some(pane), 1) };
            let (a, left) = visit(&s.before, pane, rows);
            let (b, right) = visit(&s.after, pane, rows);
            if a || b {
                rows.push((s.split_id.clone(), left + right));
            }
            (a || b, left + right)
        }
        let mut rows = vec![(id.to_owned(), 1)];
        if let Some(root) = view.find_block(id).and_then(|(_, l, _)| l.layout.as_ref()) {
            visit(root, id, &mut rows);
        }
        rows
    }

    pub fn capture(view: &SessionView, args: &Value) -> Result<Self, String> {
        let id = Self::source(view).ok_or("Choose a pane.")?;
        let source = Site::read(view, id).ok_or("This layout is not available.")?;
        let change = match args["mode"].as_str() {
            Some("swap") => {
                if ["direction", "percent", "pair", "anchor_id"].iter().any(|k| args.get(*k).is_some()) {
                    return Err("A swap takes only the other pane’s block ID.".into());
                }
                let other = args["block_id"].as_str().filter(|&b| b != id).and_then(|id| Site::read(view, id)).ok_or("Choose another visible pane in this session.")?;
                Change::Swap(other)
            }
            Some("split") => {
                if args.get("block_id").is_some() {
                    return Err("Use an anchor ID when splitting a group.".into());
                }
                let anchor = match args.get("anchor_id") {
                    Some(value) => value.as_str().ok_or("Choose this pane or one of its groups.")?,
                    None => id,
                };
                if !Self::anchors(view, id).iter().any(|(a, _)| a == anchor) {
                    return Err("Choose this pane or one of its groups.".into());
                }
                let (axis, before) = match args["direction"].as_str() {
                    Some("left") => ("horizontal", true),
                    Some("right") => ("horizontal", false),
                    Some("up") => ("vertical", true),
                    Some("down") => ("vertical", false),
                    _ => return Err("Choose a direction.".into()),
                };
                let percent = match args.get("percent") {
                    None => 50,
                    Some(value) => value.as_u64().filter(|n| (1..100).contains(n)).ok_or("Enter a percentage from 1 to 99.")? as u8,
                };
                let pair = match args.get("pair") {
                    Some(value) => value.as_bool().ok_or("Choose one or two new panes.")?,
                    None => false,
                };
                Change::Split { anchor: anchor.into(), axis, before, percent, pair }
            }
            _ => return Err("Choose split or swap.".into()),
        };
        Ok(Self { session: view.session_id.clone(), source, change })
    }

    pub fn current(&self, view: &SessionView) -> bool {
        self.session == view.session_id
            && Self::source(view) == Some(&self.source.pane)
            && self.source.current(view)
            && match &self.change {
                Change::Swap(other) => other.current(view),
                Change::Split { .. } => true,
            }
    }

    pub fn swap(&self) -> Option<(&str, &str)> {
        match &self.change {
            Change::Swap(other) => Some((&self.source.pane, &other.pane)),
            Change::Split { .. } => None,
        }
    }

    pub fn split(&self, options: Option<&Value>) -> Option<Value> {
        let Change::Split { anchor, axis, before, percent, pair } = &self.change else { return None };
        let mut shell = json!({"flavor":"com.superlogical.terminal.shell"});
        if let Some(options) = options {
            shell["options"] = options.clone();
        }
        let leaf = json!({"block":shell});
        let layout = if *pair {
            let cross = if *axis == "horizontal" { "vertical" } else { "horizontal" };
            json!({"split":{"direction":cross,"ratio":0.5,"before":leaf,"after":leaf}})
        } else {
            leaf
        };
        let ratio = f64::from(if *before { *percent } else { 100 - *percent }) / 100.;
        let side = if *before { "before" } else { "after" };
        Some(json!({"session_id":self.session, "anchor_id":anchor, "direction":axis, "side":side, "ratio":ratio, "focus":true, "layout":layout}))
    }
}
