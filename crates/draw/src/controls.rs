//! The host menu bar, toolbar and context menu use the same commands.

use olo_kit::{
    Cx, Element, IntoElement as _, Menu, ParentElement as _, Styled as _, View as _, WindowCx, div, metrics as m,
    parts::Part,
    px, style, undo,
    widgets::{Button, MenuField, StringView, TextControl, ToolBar, turning_of},
    words,
};

use super::{
    Workspace,
    composition::parts,
    document::{COLORS, Ink, Kind, MAX_OBJECTS},
    files::{After, Operation},
    inspector::PANELS,
};

pub const ZOOMS: [u16; 6] = [0, 50, 100, 150, 200, 300];
const STROKES: [u8; 9] = [0, 1, 2, 3, 5, 8, 12, 16, 24];

fn color_menu(ink: Ink) -> Menu {
    let mut menu = Menu::new("Color");
    for (i, (name, [r, g, b])) in COLORS.into_iter().enumerate() {
        menu = menu.item(name, format!("color:{i}")).swatch(style::c([r, g, b, 255])).checked(ink.stroke() == [r, g, b]);
    }
    menu
}

fn stroke_menu(ink: Ink) -> Menu {
    let mut menu = Menu::new("Line Width");
    for width in STROKES {
        menu = menu.item(format!("{width} pt"), format!("stroke:{width}")).checked(ink.width == width);
    }
    menu
}

fn fill_name(filled: bool) -> &'static str {
    if filled { "Filled" } else { "Outline" }
}

fn fill_menu(ink: Ink) -> Menu {
    Menu::new("Fill").item(fill_name(true), "filled").checked(ink.filled).item(fill_name(false), "outline").checked(!ink.filled)
}

fn zoom_name(zoom: u16) -> String {
    if zoom == 0 { words::tr("Fit Page").to_owned() } else { format!("{zoom}%") }
}

fn zoom_menu(title: &'static str, zoom: u16) -> Menu {
    let mut menu = Menu::new(title);
    for z in ZOOMS {
        menu = menu.item(zoom_name(z), format!("zoom:{z}")).checked(z == zoom);
    }
    menu
}

impl Workspace {
    pub(super) fn edit_menu(&self, cx: &WindowCx) -> Menu {
        if let Some(field) = self.editing.map(|_| &self.label).or_else(|| self.inspector.focused(cx)) {
            let field = field.read(cx);
            let copy = !field.is_composing() && !field.selection().is_empty();
            return undo::edit_items_named(Menu::new("Edit"), field.can_undo().then_some(""), field.can_redo().then_some(""))
                .separator()
                .item("Cut", "cut")
                .key("x")
                .enabled(copy)
                .item("Copy", "copy")
                .key("c")
                .enabled(copy)
                .item("Paste", "paste")
                .key("v")
                .enabled(!field.is_composing())
                .separator()
                .item("Select All", "select-all")
                .key("a")
                .enabled(!field.text().is_empty());
        }
        let active = !self.pending.busy();
        let page = &self.editor.page;
        let selected = active && !page.selection.is_empty();
        let can_copy = selected && page.drawing.objects.len() + page.selection.len() <= MAX_OBJECTS;
        let undo_name = if self.pen.nodes.is_empty() { self.editor.undo_name() } else { Some("Draw Path") };
        let menu = undo::edit_items_named(Menu::new("Edit"), undo_name.filter(|_| active), self.editor.redo_name().filter(|_| active && self.pen.nodes.is_empty()))
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(selected)
            .item("Copy", "copy")
            .key("c")
            .enabled(selected)
            .item("Paste", "paste")
            .key("v")
            .enabled(active && page.can_add())
            .item("Paste as Image", "paste-image")
            .enabled(active && page.can_add())
            .item("Duplicate", "duplicate")
            .key("d")
            .enabled(can_copy && page.can_add())
            .item("Delete", "delete")
            .keys("Del")
            .enabled(selected)
            .item("Select All", "select-all")
            .key("a")
            .enabled(active && !page.drawing.objects.is_empty())
            .separator()
            .item("Edit Label…", "label")
            .keys("F2")
            .enabled(active && page.single().is_some());
        menu
    }

    pub(super) fn arrange_menu(&self) -> Menu {
        let p = &self.editor.page;
        let units = p.arrange_units().len();
        let has = !p.selection.is_empty();
        let grouped = p.selection.iter().any(|&i| !p.drawing.objects[i].groups.is_empty());
        let mut align = Menu::new("Align");
        for (id, name) in [("left", "Left"), ("center", "Center"), ("right", "Right"), ("top", "Top"), ("middle", "Middle"), ("bottom", "Bottom")] {
            align = align.item(name, format!("align-{id}")).enabled(units > 1);
        }
        Menu::new("Arrange")
            .item("Group", "group")
            .key("g")
            .enabled(p.can_group())
            .item("Ungroup", "ungroup")
            .shift_key("g")
            .enabled(grouped)
            .separator()
            .item("Bring to Front", "front")
            .key("]")
            .enabled(has)
            .item("Send to Back", "back")
            .shift_key("[")
            .enabled(has)
            .separator()
            .submenu(align)
            .item("Distribute Horizontally", "space-x")
            .enabled(units > 2)
            .item("Distribute Vertically", "space-y")
            .enabled(units > 2)
    }

    pub(super) fn path_menu(&self) -> Menu {
        let p = &self.editor.page;
        let can = p.selection.len() > 1 && p.selection.iter().all(|&i| p.drawing.objects[i].closed());
        Menu::new("Path")
            .item("Convert to Path", "to-path")
            .enabled(p.single().is_some_and(|o| o.can_convert() && o.kind != Kind::Path))
            .item("Edit Nodes", "tool:nodes")
            .keys("N")
            .checked(self.mode == "nodes")
            .item("Smooth or Corner", "smooth")
            .enabled(self.node.is_some())
            .item("Close or Open Path", "close-path")
            .enabled(p.single().is_some_and(|o| o.kind == Kind::Path))
            .item("Finish Path", "finish-path")
            .keys("Enter")
            .enabled(self.pen.nodes.len() >= 2)
            .separator()
            .item("Union", "union")
            .enabled(can)
            .item("Subtract", "subtract")
            .enabled(can)
            .item("Intersect", "intersect")
            .enabled(can)
    }

    fn view_menu(&self) -> Menu {
        let panels = self.panel_indices();
        let mut view = Menu::new("View")
            .item("Inspector", "inspector")
            .key("i")
            .checked(!panels.is_empty() && self.inspector.pane.showing())
            .enabled(!panels.is_empty())
            .item("Show rulers", "rulers")
            .key("r")
            .checked(self.rulers)
            .submenu(zoom_menu("Zoom", self.zoom))
            .separator();
        for i in panels {
            view = view.item(PANELS[i], format!("panel:{i}")).checked(self.inspector.pane.showing() && self.inspector.tab == i);
        }
        view.separator().item("Add Page", "page-add").enabled(self.editor.page.drawing.pages.len() < super::document::MAX_BOARDS)
    }

    fn tools_menu(&self) -> Menu {
        let mut tools = Menu::new("Tools");
        for (mode, label, key) in super::tools::TOOLS {
            tools = tools.item(label, format!("tool:{mode}")).keys(key).checked(self.mode == mode);
        }
        tools
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let active = !self.pending.busy();
        let file = Menu::new("File")
            .app_items(None)
            .item("New", "new")
            .key("n")
            .enabled(active)
            .item("Open…", "open")
            .key("o")
            .enabled(active)
            .separator()
            .item("Save", "save")
            .key("s")
            .enabled(active)
            .item("Save As…", "save-as")
            .shift_key("s")
            .enabled(active)
            .separator()
            .item("Place Image…", "place")
            .shift_key("i")
            .enabled(active && self.editor.page.can_add())
            .item("Import SVG…", "import")
            .enabled(active && self.editor.page.can_add())
            .item("Export SVG…", "export")
            .enabled(active)
            .item("Export PNG…", "png")
            .shift_key("e")
            .enabled(active)
            .item("Export PDF…", "pdf")
            .enabled(active)
            .close_quit();
        let mut menus = vec![file, self.edit_menu(cx)];
        if active && self.editing.is_none() {
            let ink = self.ink();
            menus.push(self.tools_menu());
            menus.push(self.arrange_menu());
            menus.push(self.path_menu());
            menus.push(
                Menu::new("Style")
                    .submenu(color_menu(ink))
                    .submenu(stroke_menu(ink))
                    .submenu(fill_menu(ink))
                    .item("Dashed", "dashed")
                    .checked(ink.dashed)
                    .item("Shadow", "shadow")
                    .checked(ink.shadow)
                    .separator()
                    .item("Bold", "bold")
                    .key("b")
                    .checked(self.editor.page.selected().is_some_and(|o| o.text.bold))
                    .item("Italic", "italic")
                    .checked(self.editor.page.selected().is_some_and(|o| o.text.italic)),
            );
            menus.push(self.view_menu());
        }
        olo_kit::menu::with_command_profile(menus, "olo.draw")
    }

    fn text_command(&mut self, name: &str, cx: &mut Cx<Self>) -> bool {
        let Some(child) = self.editing.map(|_| &self.label).or_else(|| self.inspector.focused(cx)) else { return false };
        child.update(cx, |field, cx| {
            if field.is_composing() {
                return false;
            }
            match name {
                "undo" => field.undo_step(cx),
                "redo" => field.redo_step(cx),
                "copy" | "cut" if !field.selection().is_empty() => {
                    field.copy_to_clipboard();
                    if name == "cut" {
                        field.insert("", cx);
                    }
                }
                "paste" => field.paste_from_clipboard(cx),
                "select-all" => field.select_all_text(cx),
                _ => return false,
            }
            true
        })
    }

    pub(super) fn action(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.pending.busy() {
            return false;
        }
        if self.editing.is_some() {
            if !matches!(command, "new" | "open" | "save" | "save-as" | "export" | "png" | "pdf" | "place" | "import") {
                return self.text_command(command, cx);
            }
            if !self.apply_label(cx) {
                return false;
            }
        }
        if self.inspector.focused(cx).is_some() && matches!(command, "undo" | "redo" | "copy" | "cut" | "paste" | "select-all") {
            return self.text_command(command, cx);
        }
        if !self.apply_fields(cx) {
            return false;
        }
        self.editor.cancel();
        if !self.pen.nodes.is_empty() && !matches!(command, "finish-path" | "undo") && !self.finish_pen(false, cx) {
            return true;
        }
        if !matches!(command, "smooth") {
            self.node = None;
        }
        match command {
            "new" => self.leave(After::New, cx),
            "open" => self.leave(After::Open, cx),
            "save" => self.save(After::Stay, cx),
            "save-as" => self.choose(Operation::Save, After::Stay, cx),
            "export" => self.choose(Operation::Export, After::Stay, cx),
            "png" => self.choose(Operation::Png, After::Stay, cx),
            "pdf" => self.choose(Operation::Pdf, After::Stay, cx),
            "place" => self.choose(Operation::Place, After::Stay, cx),
            "import" => self.choose(Operation::Import, After::Stay, cx),
            "undo" if !self.pen.nodes.is_empty() => {
                self.pen.nodes.pop();
            }
            "undo" => self.editor.undo(),
            "redo" => self.editor.redo(),
            "duplicate" if self.editor.page.drawing.objects.len() < MAX_OBJECTS => self.editor.duplicate(),
            "delete" => self.editor.reorder(None),
            "select-all" => self.editor.page.select_all(),
            "copy" | "cut" => self.copy_objects(command == "cut", cx),
            "paste" | "paste-image" => self.paste_objects(command == "paste-image", cx),
            "group" | "ungroup" => self.editor.group(command == "group"),
            "align-left" => self.editor.align(false, 0),
            "align-center" => self.editor.align(false, 1),
            "align-right" => self.editor.align(false, 2),
            "align-top" => self.editor.align(true, 0),
            "align-middle" => self.editor.align(true, 1),
            "align-bottom" => self.editor.align(true, 2),
            "space-x" | "space-y" => self.editor.align(command == "space-y", 3),
            "finish-path" => {
                self.finish_pen(false, cx);
            }
            "to-path" if self.editor.page.single().is_some_and(|o| o.can_convert()) => {
                self.editor.change("Convert to Path", |o| {
                    o.reshape(o.contours());
                });
                self.choose_mode("nodes", true, cx);
            }
            "close-path" if self.editor.page.single().is_some_and(|o| o.kind == Kind::Path) => {
                self.editor.change("Close or Open Path", |o| {
                    for c in std::sync::Arc::make_mut(&mut o.path) {
                        c.closed = !c.closed;
                    }
                });
            }
            "smooth" if let Some(node) = self.node => self.editor.toggle_smooth(node),
            "union" | "subtract" | "intersect" => self.combine_paths(command, cx),
            "bold" | "italic" | "mono" | "text-left" | "text-center" | "text-right" => {
                let t = self.editor.page.selected().map(|o| o.text.clone()).unwrap_or_default();
                self.editor.change("Text Style", |o| match command {
                    "bold" => o.text.set_weight(if t.bold { 400 } else { 700 }),
                    "italic" => o.text.italic = !t.italic,
                    "mono" => {
                        o.text.family.clear();
                        o.text.mono = !t.mono;
                    }
                    "text-left" => o.text.align = -1,
                    "text-right" => o.text.align = 1,
                    _ => o.text.align = 0,
                });
            }
            _ if let Some(mode) = command.strip_prefix("tool:") => self.choose_mode(mode, true, cx),
            _ if self.panel_action(command, cx) => {}
            "label" => self.edit_label(None, cx),
            "front" => self.editor.reorder(self.editor.page.drawing.objects.len().checked_sub(1)),
            "back" => self.editor.reorder(Some(0)),
            _ if let Some(value) = command.strip_prefix("zoom:").and_then(|s| s.parse::<u16>().ok()).filter(|z| ZOOMS.contains(z)) => {
                self.zoom = value;
                self.scroll = olo_kit::ScrollHandle::new();
            }
            _ => {
                let ink = self.ink();
                let index = command.strip_prefix("color:").and_then(|s| s.parse::<usize>().ok()).filter(|&i| i < COLORS.len());
                let width = command.strip_prefix("stroke:").and_then(|s| s.parse::<u8>().ok()).filter(|w| STROKES.contains(w));
                if index.is_none() && width.is_none() && !matches!(command, "filled" | "outline" | "dashed" | "shadow") {
                    return false;
                }
                let set = |value: &mut Ink| match command {
                    "filled" | "outline" => value.filled = command == "filled",
                    "dashed" => value.dashed = !ink.dashed,
                    "shadow" => value.shadow = !ink.shadow,
                    _ if let Some(i) = index => {
                        value.color = i;
                        value.stroke_rgb = None;
                    }
                    _ if let Some(w) = width => value.width = w,
                    _ => {}
                };
                set(&mut self.default_ink);
                self.editor.change("Appearance", |o| set(&mut o.ink));
            }
        }
        cx.invalidate();
        true
    }

    pub(super) fn edit_controls(&self, cx: &Cx<Self>) -> Element {
        let row = || div().w_full().flex().items_center().gap(px(m::TIGHT)).h(px(m::TOOLBAR_HEIGHT)).flex_shrink_0();
        if let Some(progress) = self.pending.progress() {
            return row().child(turning_of(m::LABEL_ROW)).child(div().flex_1().min_w_0().child(StringView::new(progress).cut(true))).child(Button::new("Stop").on_click(cx.listener(|v, _, cx| {
                v.pending.stop();
                cx.invalidate();
            })));
        }
        if self.pending.busy() {
            return div();
        }
        if !self.inspector.drafts.is_empty() {
            return row().child(div().flex_1().min_w_0().child(StringView::new("Properties").cut(true))).child(Button::new("Cancel").on_click(cx.listener(|v, _, cx| v.cancel_fields(cx)))).child(
                Button::new("Apply").default(true).on_click(cx.listener(|v, _, cx| {
                    v.apply_fields(cx);
                })),
            );
        }
        if self.editing.is_some() {
            let field = TextControl::new(cx, &self.label);
            let field = if f32::from(self.room.width) >= 440. { field.label("Label:") } else { field };
            return row().child(div().flex_1().min_w_0().child(field)).child(Button::new("Cancel").on_click(cx.listener(|v, _, cx| v.cancel_label(cx)))).child(
                Button::new("Apply").default(true).on_click(cx.listener(|v, _, cx| {
                    v.apply_label(cx);
                })),
            );
        }
        div()
    }

    pub(super) fn strip_visible(&self, strip: &Part, cx: &WindowCx) -> bool {
        match strip.string("scope") {
            "" => true,
            "field" => self.inspector.focused(cx).is_some(),
            "selection" => self.inspector.focused(cx).is_none(),
            _ => false,
        }
    }

    pub(super) fn pickers(&self, group: &Part, cx: &Cx<Self>) -> Option<Element> {
        let choose = cx.listener(|v, name: &str, cx| {
            v.command(name, cx);
        });
        let ink = self.ink();
        let zoom = self.zoom;
        let name = group.find("ToolStrip").map(|s| s.string("name")).filter(|s| !s.is_empty()).unwrap_or("Drawing tools");
        // A single strip gives the commands and pickers a shared overflow menu.
        let mut bar = ToolBar::new(group.key.clone(), name.to_owned(), choose).length(f32::from(self.room.width).max(1.)).at_foot();
        let mut any = false;
        for part in parts(group) {
            bar = match part.kind.as_str() {
                "ToolStrip" if self.strip_visible(part, cx) && part.find("ToolButton").is_some() => part.append_toolbar(bar),
                "Line" => {
                    bar = bar.separator();
                    continue;
                }
                "Space" => {
                    bar = bar.space();
                    continue;
                }
                "VectorStroke" => {
                    let [r, g, b] = ink.stroke();
                    let name = if ink.stroke_rgb.is_some() { format!("#{r:02X}{g:02X}{b:02X}") } else { words::tr(COLORS[ink.color].0).into() };
                    bar.colors("Color", name, Some(style::c([r, g, b, 255])), move |_| color_menu(ink))
                }
                "VectorWidth" => bar.picker("Line Width", format!("{} pt", ink.width), 64., move |_| stroke_menu(ink)),
                "VectorFill" => {
                    let width = MenuField::new("draw-fill", vec![fill_name(true).into(), fill_name(false).into()], 0).natural_width().max(96.);
                    bar.picker("Fill", words::tr(fill_name(ink.filled)), width, move |_| fill_menu(ink))
                }
                "VectorZoom" => {
                    let width = MenuField::new("draw-zoom", vec!["Fit Page".into(), "300%".into()], 0).natural_width().max(118.);
                    bar.picker("Zoom", zoom_name(zoom), width, move |_| zoom_menu("Zoom", zoom))
                }
                _ => continue,
            };
            any = true;
        }
        any.then(|| bar.menus(&self.menus(cx)).into_element())
    }

    pub(super) fn hint(&self) -> &'static str {
        if self.editing.is_some() {
            return "Press Enter to apply the label or Escape to cancel.";
        }
        if self.editor.page.drawing.objects.len() >= MAX_OBJECTS {
            return "This page has 768 objects. Delete one to add another.";
        }
        if !self.editor.page.can_add() {
            return "Choose a visible, unlocked layer to draw.";
        }
        match self.mode.as_str() {
            "pen" => "Click for a corner or drag for a curve. Click the first point to close the path. Enter finishes an open path.",
            "nodes" => "Drag a node or handle. Double-click an edge to add a node or a node to change its handles.",
            "guides" => "Drag a vertical guide. Hold Shift for a horizontal guide or Alt to remove one.",
            "pan" => "Zoom in, then drag to pan.",
            "library" => "Choose a shape to add it to this page.",
            "arrow" | "elbow" => "Drag from one shape to another to connect them.",
            "line" => "Hold Shift for a horizontal or vertical line.",
            "text" => "Click a shape to label it or click the page to add text.",
            "ellipse" => "Drag to draw an ellipse. Hold Shift for a circle.",
            "rectangle" => "Drag to draw a rectangle. Hold Shift for a square.",
            "diamond" => "Drag to draw a diamond. Press Escape to select it.",
            _ if self.editor.page.selected().is_some_and(|o| o.kind.line()) => "Drag an end to change where the line meets a shape.",
            _ if self.editor.page.selected().is_some() => "Drag a handle to resize. Double-click to edit a label.",
            _ => "Drag around objects or Shift-click to select several.",
        }
    }

    pub(super) fn footer(&self, group: &Part, cx: &Cx<Self>) -> Option<Element> {
        let width = f32::from(self.room.width);
        let page = &self.editor.page;
        let mut row = div().w_full().flex().items_center().gap(px(m::SPACING)).h(px(m::CONTROL_HEIGHT)).flex_shrink_0();
        let mut any = false;
        for part in parts(group) {
            let item = part.render(&mut |child| match child.kind.as_str() {
                "ArtboardPicker" if width >= 320. || page.drawing.pages.len() > 1 => Some(self.page_picker(cx, (width * 0.28).clamp(94., 210.)).into_element()),
                "VectorFileStatus" => {
                    let mut name = self.name();
                    if self.editor.dirty() {
                        name.insert_str(0, "• ");
                    }
                    Some(div().flex_1().min_w_0().child(StringView::new(name).name(true).height(m::LABEL_ROW)))
                }
                "VectorDimensions" if width >= 580. => {
                    let info = if let Some(frame) = page.frame() {
                        let prefix = if let Some(o) = page.single() { o.kind.name().to_owned() } else { format!("{} {}", page.selection.len(), words::tr("Objects")) };
                        format!("{prefix}   {:.0} × {:.0}", frame.size().x, frame.size().y)
                    } else {
                        format!("{} × {} pt", page.drawing.width, page.drawing.height)
                    };
                    Some(StringView::new(info).dim(true).height(m::LABEL_ROW).into_element())
                }
                _ => None,
            });
            if let Some(item) = item {
                any = true;
                row = row.child(item);
            }
        }
        any.then_some(row)
    }
}
