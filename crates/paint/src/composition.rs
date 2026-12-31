//! OTalk supplies a tree of controls. All parts of a tab share its
//! painting, selection, tool and undo history. Rendering a tree never
//! dispatches a command or opens a file.

use olo_kit::{
    Cx, Element, IntoElement as _, Menu, ParentElement as _, Styled as _, View as _, div, metrics as m,
    parts::Part,
    px,
    widgets::{Button, Glyph, GlyphButton, MenuField, Panes, ScrollView, StringView, side_divider_within, turning_of},
};
use std::{cell::OnceCell, sync::LazyLock};

use super::{Page, Tool, Workspace};

// Installed versions with PaintCanvas have no part tree. Supply the
// original controls once, using the same renderers as DocumentModel.
static LEGACY: LazyLock<Part> = LazyLock::new(|| {
    fn group(kind: &str, children: Vec<Part>) -> Part {
        Part { kind: kind.into(), children, ..Part::default() }
    }
    fn item(kind: &str) -> Part {
        group(kind, Vec::new())
    }
    fn with(kind: &str, key: &str, value: &str) -> Part {
        Part { props: [(key.to_owned(), value.into())].into(), ..item(kind) }
    }
    fn section(name: &str, children: Vec<Part>) -> Part {
        Part { children, ..with("BitmapPanel", "section", name) }
    }
    let row = |first: &str, last: &str| Part { props: [("wrap".into(), true.into())].into(), ..group("Row", vec![item(first), item("Space"), item(last)]) };
    let actions = |names: &[&str]| names.iter().map(|n| with("BitmapAction", "command", n)).collect::<Vec<_>>();
    let panes = group(
        "BitmapInspector",
        vec![
            section(
                "layers",
                vec![
                    item("BitmapSwatches"),
                    item("LayerHeading"),
                    item("LayerList"),
                    item("LayerBlend"),
                    item("LayerText"),
                    row("LayerAlpha", "LayerMask"),
                    row("LayerVisibility", "LayerOrder"),
                    item("LayerOpacity"),
                ],
            ),
            section("brush", vec![item("BrushHardness"), item("BrushSpacing"), item("BrushOpacity"), item("BrushSmoothing"), item("ColorTolerance"), item("BrushPressure"), item("CloneSource")]),
            section(
                "color",
                vec![
                    item("BitmapInks"),
                    item("HueWheel"),
                    with("InkChannel", "channel", "hue"),
                    with("InkChannel", "channel", "saturation"),
                    with("InkChannel", "channel", "value"),
                    item("InkPalette"),
                    item("RecentInks"),
                    item("InkRamps"),
                ],
            ),
            section("effects", vec![item("BitmapFilter"), item("FilterCurve"), item("FilterSettings"), item("ApplyFilter")]),
            section("history", vec![item("BitmapHistory")]),
            section("navigator", vec![item("BitmapNavigator"), item("BitmapDimensions"), group("Row", actions(&["paint-fit", "paint-actual"]))]),
        ],
    );
    let tools = Tool::ALL.iter().map(|(_, name, _, _)| with("BitmapTool", "tool", name)).collect();
    let mut status = vec![item("BitmapInkMenu"), item("BitmapTitle"), item("BitmapDimensions")];
    status.extend(actions(&["paint-undo", "paint-redo"]));
    status.push(item("BitmapZoom"));
    group("DocumentModel", vec![group("BitmapDesk", vec![panes, group("BitmapToolbox", tools), item("BitmapSurface")]), group("BitmapStatus", status)])
});

#[derive(Clone, Copy)]
struct Room<'a> {
    width: f32,
    height: f32,
    panes: Panes,
    status: bool,
    panel: Option<Page>,
    menus: &'a OnceCell<Vec<Menu>>,
}

impl Workspace {
    fn tree(&self) -> &Part {
        self.composition.as_deref().unwrap_or(&LEGACY)
    }

    pub(super) fn sections(&self) -> Vec<(Page, &Part)> {
        self.tree()
            .find("BitmapInspector")
            .into_iter()
            .flat_map(|p| &p.children)
            .filter(|p| p.kind == "BitmapPanel" && !p.flag("away") && !p.flag("hidden") && !p.children.is_empty())
            .filter_map(|p| Some((Page::from_section(p.string("section"))?, p)))
            .collect()
    }

    pub(super) fn available_page(&self, page: Page) -> bool {
        self.sections().iter().any(|(p, _)| *p == page)
    }

    pub(super) fn composed_content(&self, cx: &mut Cx<Self>, width: f32, height: f32) -> Element {
        let tree = self.tree();
        let bar = if !self.distraction_free && tree.find("ToolStrip").is_some() { m::CONTROL_HEIGHT + 2. * m::STACK } else { 0. };
        let height = (height - bar).max(0.);
        let panes = if self.distraction_free || self.sections().is_empty() { Panes::Rest } else { self.side.panes(width, if height < 228. { width } else { 412. }) };
        // A page choice while the inspector is beside the canvas must
        // not cover the painting on the next resize. In a narrow tile,
        // View can still bring the inspector to the front explicitly.
        if matches!(panes, Panes::Both(_)) {
            self.side.show_rest();
        }
        let menus = OnceCell::new();
        let room = Room { width, height, panes, status: false, panel: None, menus: &menus };
        self.render_part(tree, room, cx).unwrap_or_else(div).flex_1().min_h_0().min_w_0()
    }

    fn render_part(&self, part: &Part, room: Room<'_>, cx: &mut Cx<Self>) -> Option<Element> {
        part.render(&mut |p| self.control_part(p, room, cx))
    }

    fn control_part(&self, part: &Part, room: Room<'_>, cx: &mut Cx<Self>) -> Option<Element> {
        let Room { width, height, panes, status, panel, menus } = room;
        let kind = part.kind.as_str();
        if self.distraction_free && !matches!(kind, "BitmapDesk" | "BitmapSurface") {
            return None;
        }
        Some(match kind {
            "ToolStrip" => {
                let current = menus.get_or_init(|| self.menus(cx));
                part.toolbar(
                    "Tools",
                    width,
                    current,
                    cx.listener(|v, cmd: &str, cx| {
                        v.command(cmd, cx);
                    }),
                )
            }
            "BitmapDesk" => {
                let mut main = div().flex_1().relative().min_h_0().w_full().flex().gap(px(m::SPACING));
                // Keep the splitter next to the canvas on the edge
                // chosen by the script, even while the pane is hidden.
                let trailing = part.children.iter().take_while(|p| p.kind != "BitmapInspector").any(|p| p.kind == "BitmapSurface");
                let side = self.side.clone().trailing(trailing);
                if !trailing && let Some(inspector) = self.inspector(room, cx) {
                    main = main.child(inspector);
                }
                if panes != Panes::Pane {
                    for p in &part.children {
                        if p.kind != "BitmapInspector"
                            && let Some(child) = self.render_part(p, room, cx)
                        {
                            main = main.child(child);
                        }
                    }
                }
                if trailing && let Some(inspector) = self.inspector(room, cx) {
                    main = main.child(inspector);
                }
                if !self.distraction_free && !side.alone() && (panes != Panes::Rest || side.collapsed() && !self.sections().is_empty()) {
                    main = main.child(side_divider_within(&side, panes.width(), "Inspector", cx.listener(|_, _, cx| cx.invalidate())));
                }
                main
            }
            "BitmapSurface" => div().flex_1().min_w_0().min_h_0().overflow_hidden().child(self.canvas(cx)),
            "BitmapInspector" => return self.inspector(room, cx),
            "BitmapToolbox" if width >= 548. && height >= 354. => return self.tool_strip(part, height, cx),
            "BitmapTool" => return self.tool_button(part.string("tool"), cx),
            "BitmapStatus" if self.options.is_none() && self.job.is_none() && self.naming.is_none() => {
                let mut row = div().w_full().h(px(m::CONTROL_HEIGHT)).flex_shrink_0().flex().items_center().gap(px(m::TIGHT));
                if self.rendering.is_some() {
                    row = row.child(turning_of(m::LABEL_ROW));
                }
                for p in &part.children {
                    if let Some(child) = self.render_part(p, Room { status: true, ..room }, cx) {
                        row = row.child(child);
                    }
                }
                row
            }
            "BitmapTitle" => {
                let label = if panes == Panes::Rest && width < 450. {
                    self.doc.current().name()
                } else if self.dirty() {
                    format!("{} · {}", self.name(), olo_kit::words::tr("Modified"))
                } else {
                    self.name()
                };
                div().flex_1().min_w_0().child(StringView::new(label).cut(true))
            }
            "BitmapInkMenu" if panes == Panes::Rest => self.color_menu(cx).into_element(),
            "BitmapDimensions" if (!status || width >= 540.) && (panel != Some(Page::Navigator) || height > 205.) => {
                StringView::new(format!("{} × {} px", self.doc.width, self.doc.height)).dim(status).into_element()
            }
            "BitmapZoom" => self.zoom_control(cx),
            "BitmapAction" => return self.action_control(part.string("command"), room, cx),
            "BitmapHistory" => self.history_panel(cx, width).flex_1().min_h_0(),
            "BitmapNavigator" => self.navigator_panel(cx),
            "BrushHardness" | "BrushSpacing" | "BrushOpacity" | "BrushSmoothing" | "BrushPressure" | "ColorTolerance" | "CloneSource" => {
                if self.composition.is_none() && kind == "CloneSource" && self.tool != Tool::Clone {
                    return None;
                }
                return self.brush_option(kind, width, cx);
            }
            "BitmapInks" | "HueWheel" | "InkChannel" | "InkPalette" | "RecentInks" | "InkRamps" => return self.color_option(part, width, height, cx),
            "BitmapFilter" | "FilterCurve" | "FilterSettings" | "ApplyFilter" => return self.effect_option(kind, width, cx),
            "BitmapSwatches" | "LayerHeading" | "LayerList" | "LayerBlend" | "LayerOpacity" | "LayerVisibility" | "LayerAlpha" | "LayerMask" | "LayerOrder" | "LayerText" => {
                return self.layer_part(part, width, height, cx);
            }
            _ => return None,
        })
    }

    fn action_control(&self, command: &str, room: Room<'_>, cx: &Cx<Self>) -> Option<Element> {
        if (room.status && room.width < 740.) || (room.panel == Some(Page::Navigator) && room.height <= 205.) {
            return None;
        }
        // Common status actions need no menu allocation while painting.
        let (label, enabled) = match command {
            "paint-undo" => ("Undo".into(), self.history.can_undo()),
            "paint-redo" => ("Redo".into(), self.history.can_redo()),
            "paint-fit" => ("Fit".into(), true),
            "paint-actual" => ("100%".into(), true),
            "paint-new" | "paint-open" | "paint-save" | "paint-export" | "paint-cut" | "paint-copy" | "paint-copy-merged" | "paint-paste" | "paint-add" | "paint-duplicate" | "paint-remove"
            | "paint-edit-text" | "paint-grid" | "paint-inspector" | "paint-page-4" | "paint-page-5" => {
                let menus = room.menus.get_or_init(|| self.menus(cx));
                let action = menus.iter().find_map(|m| m.find_action(command))?;
                (action.label.clone(), action.enabled)
            }
            _ => return None,
        };
        let command = command.to_owned();
        Some(
            Button::new(label)
                .min_width(if room.status { 60. } else { 50. })
                .enabled(self.ready() && enabled)
                .on_click(cx.listener(move |v, _, cx| {
                    v.command(&command, cx);
                }))
                .into_element(),
        )
    }

    fn inspector(&self, room: Room<'_>, cx: &mut Cx<Self>) -> Option<Element> {
        let rail = match room.panes {
            Panes::Both(w) => w,
            Panes::Pane => room.width,
            Panes::Rest => return None,
        };
        let sections = self.sections();
        let active = sections.iter().position(|(page, _)| *page == self.page).unwrap_or_default();
        let &(page, panel) = sections.get(active)?;
        let order = sections.iter().map(|(p, _)| *p).collect::<Vec<_>>();
        let pages = MenuField::new("paint-page", order.iter().map(|p| p.title().into()).collect(), active)
            .name("Inspector")
            .width((rail - m::CONTROL_HEIGHT - m::SPACING).max(1.))
            .enabled(self.ready())
            .on_change(cx.listener(move |v, i: &usize, cx| {
                if let Some(&page) = order.get(*i) {
                    v.show_page(page);
                    cx.invalidate();
                }
            }));
        let close = GlyphButton::new("Hide Inspector", Glyph::Close).enabled(self.ready()).on_click(cx.listener(|v, _, cx| {
            v.side.toggle();
            cx.invalidate();
        }));
        let top = div().w_full().flex().items_center().gap(px(m::TIGHT)).flex_shrink_0().child(div().flex_1().min_w_0().child(pages)).child(close);
        let scroll = panel.find("LayerList").is_none() && panel.find("BitmapHistory").is_none() && panel.find("BitmapNavigator").is_none();
        let width = if scroll { (rail - 20.).max(1.) } else { rail };
        let mut body = div().flex().flex_col().gap(px(if page == Page::Brush { m::SPACING } else { m::STACK })).w(px(width)).min_h_0();
        for child in &panel.children {
            if let Some(element) = self.render_part(child, Room { width, panel: Some(page), ..room }, cx) {
                body = body.child(element);
            }
        }
        let content = if scroll { div().size_full().child(ScrollView::new(&self.scroll).auto_hide(true).border(false).child(body.flex_shrink_0())) } else { body.h_full() };
        // The inspector is its own column within an OTalk document
        // pane. Its Apply row ends here, before the tool strip.
        Some(
            div()
                .w(px(rail))
                .h_full()
                .relative()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(m::SPACING))
                .child(top)
                .child(div().flex_1().min_h_0().overflow_hidden().child(content))
                .child(olo_kit::canvas(olo_kit::review::container).paint_key(0).absolute().inset_0()),
        )
    }
}
