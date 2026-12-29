//! OTalk supplies the order and visibility of Draw's parts. The same
//! drawing, focus handles and pending edits stay alive through layout changes.

use olo_kit::{Cx, Element, ParentElement as _, Styled as _, div, parts::Part, px};
use std::sync::{Arc, OnceLock};

use super::{Workspace, inspector::SECTIONS, library, tools::TOOLS};

/// Version 1 layers can still ask for a VectorCanvas without an explicit
/// layout. Build its default tree once and share the current controls.
fn legacy() -> Arc<Part> {
    static DEFAULT: OnceLock<Arc<Part>> = OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            fn part(kind: &str) -> Part {
                Part { kind: kind.into(), key: kind.into(), ..Part::default() }
            }
            fn group(kind: &str, children: Vec<Part>) -> Part {
                Part { children, ..part(kind) }
            }
            fn named(kind: &str, key: &str, value: &str) -> Part {
                let mut item = part(kind);
                item.props.insert(key.into(), value.into());
                item
            }
            fn tool(command: &str, icon: &str) -> Part {
                let mut button = named("ToolButton", "command", command);
                button.props.insert("icon".into(), icon.into());
                if matches!(command, "inspector" | "rulers") {
                    button.props.insert("toggle".into(), true.into());
                }
                button
            }
            let actions = group(
                "ToolStrip",
                vec![
                    tool("new", "new-document"),
                    tool("open", "folder-open"),
                    tool("save", "save-document"),
                    part("Line"),
                    tool("undo", "undo"),
                    tool("redo", "redo"),
                    part("Line"),
                    tool("inspector", "preferences"),
                    tool("panel:4", "process"),
                    tool("place", "image"),
                    tool("rulers", "ruler"),
                ],
            );
            let selection = Part { children: vec![part("Line"), tool("label", "text"), tool("duplicate", "copy"), tool("delete", "trash-empty")], ..named("ToolStrip", "scope", "selection") };
            let field = Part { children: vec![part("Line"), tool("cut", "cut"), tool("copy", "copy"), tool("paste", "paste")], ..named("ToolStrip", "scope", "field") };
            let bar =
                group("VectorPickers", vec![actions, selection, field, part("Line"), part("VectorStroke"), part("VectorWidth"), part("VectorFill"), part("Space"), part("Line"), part("VectorZoom")]);
            let panel = |section: &str, children| Part { children, ..named("VectorPanel", "section", section) };
            let inspector = group(
                "VectorInspector",
                vec![
                    panel("properties", vec![part("VectorGeometry"), part("VectorColors"), part("VectorEffects"), part("VectorType")]),
                    panel("layers", vec![part("VectorLayers"), part("VectorLayerOrder"), part("VectorObjects")]),
                    panel("pages", vec![part("ArtboardSize"), part("ArtboardOrder"), part("ArtboardGuides")]),
                    panel("history", vec![part("VectorHistory")]),
                    panel("shapes", library::COLLECTIONS.iter().map(|s| named("VectorSymbols", "collection", s)).collect()),
                    panel("templates", library::PRESETS.iter().map(|s| named("VectorTemplate", "preset", s)).collect()),
                ],
            );
            let palette = group("VectorPalette", TOOLS.iter().map(|(tool, _, _)| named("VectorTool", "tool", tool)).collect());
            let desk = group("VectorDesk", vec![inspector, palette, part("VectorPage")]);
            let status = group("VectorStatus", vec![part("ArtboardPicker"), part("VectorFileStatus"), part("VectorDimensions")]);
            Arc::new(group("DocumentModel", vec![bar, desk, status]))
        })
        .clone()
}

pub fn parts(group: &Part) -> impl Iterator<Item = &Part> {
    group.children.iter().filter(|p| !p.flag("away") && !p.flag("hidden"))
}

pub fn panels(group: &Part) -> impl Iterator<Item = (usize, &Part)> {
    parts(group).filter(|p| p.kind == "VectorPanel").filter_map(|p| {
        let index = SECTIONS.iter().position(|&key| key == p.string("section"))?;
        parts(p).next().map(|_| (index, p))
    })
}

impl Workspace {
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        if self.composition == tree {
            return;
        }
        self.composition = tree;
        cx.invalidate();
    }

    pub(super) fn layout(&self) -> Arc<Part> {
        self.composition.clone().unwrap_or_else(legacy)
    }

    pub(super) fn panel_indices(&self) -> Vec<usize> {
        self.layout().find("VectorInspector").into_iter().flat_map(panels).map(|(i, _)| i).collect()
    }

    pub(super) fn page_view(&self, cx: &Cx<Self>) -> Element {
        div().flex_1().min_w_0().min_h_0().h_full().flex().flex_col().child(self.canvas(cx))
    }

    pub(super) fn composed(&mut self, cx: &mut Cx<Self>) -> Element {
        let tree = self.layout();
        let layout = div().flex().flex_col().flex_1().min_h_0().min_w_0();
        // A layer can omit the toolbar. It must still be possible to stop
        // a transfer or finish an edit that began in a different layout.
        if self.pending.busy() || self.editing.is_some() {
            return layout.child(self.edit_controls(cx)).child(self.page_view(cx));
        }
        let editing_fields = !self.inspector.drafts.is_empty();
        if self.quiet && !editing_fields {
            return layout.child(self.page_view(cx));
        }
        let tall = self.room.height >= px(if editing_fields { 200. } else { 160. });
        let view = tree.render(&mut |part| match part.kind.as_str() {
            "VectorPickers" if tall => self.pickers(part, cx),
            "ToolStrip" if tall && self.strip_visible(part, cx) => {
                let menus = self.menus(cx);
                Some(part.toolbar(
                    "Drawing tools",
                    f32::from(self.room.width),
                    &menus,
                    cx.listener(|v, command: &str, cx| {
                        v.action(command, cx);
                    }),
                ))
            }
            "VectorDesk" => Some(self.work_area(part, cx)),
            "VectorPage" => Some(self.page_view(cx)),
            "VectorStatus" if !editing_fields && self.room.height >= px(164.) => self.footer(part, cx),
            _ => None,
        });
        let layout = layout.child(view.unwrap_or_else(|| self.page_view(cx)).flex_1().min_h_0());
        // Finish property edits below the work area. Replacing the status
        // line leaves the field and pointer where the edit began.
        if editing_fields { layout.child(self.edit_controls(cx)) } else { layout }
    }
}
