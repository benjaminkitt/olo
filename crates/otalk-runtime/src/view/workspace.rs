//! Resolve the panes once the whole workspace is known. Scoped bars and
//! navigation buttons can appear before the panes they belong to.

use super::{J, Node, Res, Vm, builder};

#[derive(Clone, Copy, Default)]
struct Layout {
    wide: bool,
    list: bool,
    detail: bool,
    document: bool,
    inspector: bool,
    navigator: bool,
    back: bool,
    navigate: bool,
}

impl Node {
    /// A form next to an editor can scroll as a unit. A second document
    /// needs the pane's full height for its own grid or canvas instead.
    pub fn native_inspector(&self) -> Option<&Node> {
        fn document(n: &Node) -> bool {
            !away(n) && (n.kind == "DocumentModel" || n.children.iter().any(document))
        }
        self.editor_side_pane().filter(|pane| !document(pane))
    }

    // Both kinds of companion yield to the primary pane in a narrow tile.
    fn editor_side_pane(&self) -> Option<&Node> {
        if self.kind != "Workspace"
            || !self.children.iter().any(|pane| {
                pane.kind == "Pane"
                    && kind(pane) == "document"
                    && pane.children.iter().any(|editor| {
                        let kind = if editor.kind == "DocumentModel" {
                            editor.props.get("provider").and_then(J::as_str).and_then(otalk_lang::library::document_kind).unwrap_or_default()
                        } else {
                            &editor.kind
                        };
                        editor.props.get("mode").and_then(J::as_str).is_some_and(|mode| otalk_lang::library::workspace_mode(kind, mode))
                    })
            })
        {
            return None;
        }
        self.children.iter().find(|pane| pane.kind == "Pane" && kind(pane) == "inspector")
    }

    /// A tile can shrink before the worker publishes a new view. Apply the
    /// pane policy immediately to what was already visible. Only the worker
    /// can bring back a hidden control and its callbacks.
    pub fn visible_children(&self, width: f32, height: f32) -> impl DoubleEndedIterator<Item = &Node> + Clone {
        let layout = (self.kind == "Workspace").then(|| Layout::new(self, (width.into(), height.into())));
        self.children.iter().filter(move |n| !away(n) && layout.as_ref().is_none_or(|l| l.direct(n)))
    }
}

fn away(node: &Node) -> bool {
    node.props.get("away") == Some(&J::Bool(true))
}

fn kind(node: &Node) -> &str {
    node.props.get("kind").and_then(J::as_str).unwrap_or_default()
}

impl Layout {
    fn active(&self, pane: &Node) -> bool {
        let active = pane.props.get("active").and_then(J::as_bool);
        if kind(pane) == "navigator" { self.wide || active.unwrap_or(false) } else { active.unwrap_or(true) }
    }

    fn new(workspace: &Node, (width, height): (f64, f64)) -> Self {
        let mut layout = Self { wide: width >= 720., ..Self::default() };
        // A scoped bar serves all active panes of the same kind.
        for pane in &workspace.children {
            if pane.kind != "Pane" || away(pane) {
                continue;
            }
            let active = layout.active(pane);
            match kind(pane) {
                "list" => layout.list |= active,
                "detail" => layout.detail |= active,
                "document" => layout.document |= active,
                "inspector" => layout.inspector |= active,
                "navigator" => {
                    layout.navigator |= active;
                    layout.navigate = !layout.wide;
                }
                _ => {}
            }
        }
        if !layout.wide {
            // A native editor owns the unsaved document, keyboard and
            // menus. Keep that pane in place when only one pane fits.
            if workspace.editor_side_pane().is_some() {
                layout.inspector = false;
            }
            if layout.navigator {
                layout.list = false;
                layout.detail = false;
                layout.document = false;
                layout.inspector = false;
            } else if height < 340. && (layout.detail || layout.inspector) {
                layout.back = layout.list || layout.document;
                layout.list = false;
                layout.document = false;
            }
        }
        layout
    }

    fn visible(&self, kind: &str) -> bool {
        match kind {
            "list" => self.list,
            "detail" => self.detail,
            "document" => self.document,
            "inspector" => self.inspector,
            "navigator" => self.navigator,
            _ => false,
        }
    }

    fn direct(&self, node: &Node) -> bool {
        match node.kind.as_str() {
            "Pane" => self.active(node) && self.visible(kind(node)),
            "Toolbar" | "TabBar" => node.props.get("scope").and_then(J::as_str).is_none_or(|scope| self.visible(scope)),
            _ => true,
        }
    }

    fn visit(&self, vm: &mut Vm, node: &mut Node, inherited: bool) -> Res<()> {
        let hidden = inherited
            || away(node)
            || (node.kind == "Button"
                && match kind(node) {
                    "back" => !self.back,
                    "navigate" => !self.navigate,
                    _ => false,
                });
        if hidden {
            // The kit walks inputs and menu actions independently of layout.
            // Retain the nodes and their keys so selection and undo survive.
            if let Some(away) = node.props.get_mut("away") {
                *away = J::Bool(true);
            } else {
                vm.charge(64)?;
                node.props.insert("away".into(), J::Bool(true));
            }
            node.props.remove("focus");
            if !node.callbacks.is_empty() {
                let calls = &mut builder(vm)?.calls;
                for id in node.callbacks.values() {
                    calls.remove(id);
                }
                node.callbacks.clear();
            }
        } else if node.kind == "Workspace" {
            // A nested workspace has already resolved its own controls.
            return Ok(());
        }
        if !node.children.is_empty() {
            vm.spend(node.children.len())?;
            for child in &mut node.children {
                self.visit(vm, child, hidden)?;
            }
        }
        Ok(())
    }
}

pub(super) fn arrange(vm: &mut Vm, workspace: &mut Node) -> Res<()> {
    vm.spend(2 * workspace.children.len())?;
    let layout = Layout::new(workspace, vm.size);
    let hidden = away(workspace);
    for child in &mut workspace.children {
        let suppressed = hidden || !layout.direct(child);
        layout.visit(vm, child, suppressed)?;
    }
    Ok(())
}
