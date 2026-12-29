//! The host menu bar, toolbar and context menu use the same commands.

use olo_kit::{
    Cx, Element, IntoElement as _, Menu, ParentElement as _, Styled as _, View as _, WindowCx, div, metrics as m, px, style, undo,
    widgets::{Button, MenuField, StringView, TextControl, ToolBar, turning_of},
    words,
};

use super::{
    Workspace,
    document::{COLORS, Ink, Kind, MAX_OBJECTS},
    files::{After, Operation},
};

pub const ZOOMS: [u16; 6] = [0, 50, 100, 150, 200, 300];
const STROKES: [u8; 5] = [1, 2, 3, 5, 8];

fn color_menu(ink: Ink) -> Menu {
    let mut menu = Menu::new("Color");
    for (i, (name, [r, g, b])) in COLORS.into_iter().enumerate() {
        menu = menu.item(name, format!("color:{i}")).swatch(style::c([r, g, b, 255])).checked(ink.color == i);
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
        if self.editing.is_some() {
            let field = self.label.read(cx);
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
        let selected = active && self.editor.page.selection.is_some();
        let count = self.editor.page.drawing.objects.len();
        undo::edit_items_named(Menu::new("Edit"), (active && self.editor.can_undo()).then_some(""), (active && self.editor.can_redo()).then_some(""))
            .separator()
            .item("Edit Label…", "label")
            .enabled(active && self.editor.page.selected().is_some_and(|o| !o.kind.line()))
            .item("Duplicate", "duplicate")
            .enabled(selected && count < MAX_OBJECTS)
            .item("Delete", "delete")
            .enabled(selected)
            .separator()
            .item("Bring to Front", "front")
            .enabled(active && self.editor.page.selection.is_some_and(|i| i + 1 < count))
            .item("Send to Back", "back")
            .enabled(active && self.editor.page.selection.is_some_and(|i| i > 0))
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
            .item("Export SVG…", "export")
            .enabled(active)
            .close_quit();
        let mut menus = vec![file, self.edit_menu(cx)];
        if active && self.editing.is_none() {
            let ink = self.ink();
            menus.push(Menu::new("Style").submenu(color_menu(ink)).submenu(stroke_menu(ink)).submenu(fill_menu(ink)));
            menus.push(zoom_menu("View", self.zoom));
        }
        menus
    }

    fn text_command(&mut self, name: &str, cx: &mut Cx<Self>) -> bool {
        self.label.update(cx, |field, cx| {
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
            if !matches!(command, "new" | "open" | "save" | "save-as" | "export") {
                return self.text_command(command, cx);
            }
            if !self.apply_label(cx) {
                return false;
            }
        }
        self.editor.cancel();
        match command {
            "new" => self.leave(After::New, cx),
            "open" => self.leave(After::Open, cx),
            "save" => self.save(After::Stay, cx),
            "save-as" => self.choose(Operation::Save, After::Stay, cx),
            "export" => self.choose(Operation::Export, After::Stay, cx),
            "undo" => self.editor.undo(),
            "redo" => self.editor.redo(),
            "duplicate" if self.editor.page.drawing.objects.len() < MAX_OBJECTS => self.editor.duplicate(),
            "delete" => self.editor.reorder(None),
            "label" => self.edit_label(None, cx),
            "front" => self.editor.reorder(self.editor.page.drawing.objects.len().checked_sub(1)),
            "back" => self.editor.reorder(Some(0)),
            _ if let Some(value) = command.strip_prefix("zoom:").and_then(|s| s.parse::<u16>().ok()).filter(|z| ZOOMS.contains(z)) => {
                self.zoom = value;
                self.scroll = olo_kit::ScrollHandle::new();
            }
            _ => {
                let mut ink = self.ink();
                match command {
                    "filled" => ink.filled = true,
                    "outline" => ink.filled = false,
                    _ if let Some(i) = command.strip_prefix("color:").and_then(|s| s.parse().ok()).filter(|&i| i < COLORS.len()) => ink.color = i,
                    _ if let Some(w) = command.strip_prefix("stroke:").and_then(|s| s.parse().ok()).filter(|w| STROKES.contains(w)) => ink.width = w,
                    _ => return false,
                }
                self.default_ink = ink;
                self.editor.change(|o| o.ink = ink);
            }
        }
        cx.invalidate();
        true
    }

    pub(super) fn controls(&self, cx: &Cx<Self>) -> Element {
        let row = || div().w_full().flex().items_center().gap(px(m::TIGHT)).h(px(m::TOOLBAR_HEIGHT)).flex_shrink_0();
        if let Some(progress) = self.pending.progress() {
            return row().child(turning_of(m::LABEL_ROW)).child(div().flex_1().min_w_0().child(StringView::new(progress).cut(true))).child(Button::new("Stop").on_click(cx.listener(|v, _, cx| {
                v.pending.stop();
                cx.invalidate();
            })));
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
        // The menus still offer all commands in a short horizontal tile.
        if self.room.height > px(0.) && self.room.height < px(160.) {
            return div();
        }
        let choose = cx.listener(|v, name: &str, cx| {
            v.command(name, cx);
        });
        let ink = self.ink();
        let [r, g, b] = ink.stroke();
        let active = !self.pending.busy();
        let zoom = self.zoom;
        // A toolbar picker paints the same face as a MenuField. Keep it
        // wide enough for every choice in the current language.
        let fill_width = MenuField::new("draw-fill", vec![fill_name(true).into(), fill_name(false).into()], 0).natural_width().max(96.);
        let zoom_width = MenuField::new("draw-zoom", vec!["Fit Page".into(), "300%".into()], 0).natural_width().max(118.);
        let menu = self.menus(cx);
        ToolBar::new("draw-tools", "Drawing tools", choose)
            .length(f32::from(self.room.width).max(1.))
            .at_foot()
            .command("new", "new-document")
            .command("open", "folder-open")
            .command("save", "save-document")
            .separator()
            .command("undo", "undo")
            .command("redo", "redo")
            .separator()
            .command("label", "text")
            .command("duplicate", "copy")
            .command("delete", "trash-empty")
            .separator()
            .colors("Color", words::tr(COLORS[ink.color].0), Some(style::c([r, g, b, 255])), move |_| color_menu(ink))
            .enabled(active)
            .picker("Line Width", format!("{} pt", ink.width), 64., move |_| stroke_menu(ink))
            .enabled(active)
            .picker("Fill", words::tr(fill_name(ink.filled)), fill_width, move |_| fill_menu(ink))
            .enabled(active)
            .space()
            .separator()
            .picker("Zoom", zoom_name(zoom), zoom_width, move |_| zoom_menu("Zoom", zoom))
            .enabled(active)
            .menus(&menu)
            .into_element()
    }

    pub(super) fn hint(&self) -> &'static str {
        if self.editing.is_some() {
            return "Press Enter to apply the label or Escape to cancel.";
        }
        if self.editor.page.drawing.objects.len() >= MAX_OBJECTS {
            return "This page has 768 objects. Delete one to add another.";
        }
        match self.tool {
            Some(Kind::Arrow) => "Drag from one shape to another to connect them.",
            Some(Kind::Line) => "Hold Shift for a horizontal or vertical line.",
            Some(Kind::Text) => "Click a shape to label it or click the page to add text.",
            Some(Kind::Ellipse) => "Drag to draw an ellipse. Hold Shift for a circle.",
            Some(Kind::Rectangle) => "Drag to draw a rectangle. Hold Shift for a square.",
            Some(Kind::Diamond) => "Drag to draw a diamond. Press Escape to select it.",
            None if self.editor.page.selected().is_some_and(|o| o.kind.line()) => "Drag an end to change where the line meets a shape.",
            None if self.editor.page.selection.is_some() => "Drag a handle to resize. Double-click to edit a label.",
            None => "Click an object to select it or drag to move it.",
        }
    }

    pub(super) fn footer(&self) -> Element {
        let mut name = self.name();
        if self.editor.dirty() {
            name.insert_str(0, "• ");
        }
        let width = f32::from(self.room.width);
        let mut row = div().w_full().flex().items_center().gap(px(m::SPACING)).h(px(m::LABEL_ROW)).flex_shrink_0();
        let title = StringView::new(name).name(true).height(m::LABEL_ROW);
        if width < 460. {
            return row.child(div().flex_1().min_w_0().child(title));
        }
        row = row.child(div().w(px((width * 0.25).min(220.))).child(title));
        let hint = if self.editor.page.drawing.objects.is_empty() && self.editing.is_none() && self.zoom == 0 { "Open a drawing from the File menu." } else { self.hint() };
        row = row.child(div().flex_1().min_w_0().child(StringView::new(hint).cut_words(true).dim(true).height(m::LABEL_ROW)));
        if width >= 660. {
            let page = &self.editor.page;
            let info = if let Some(o) = page.selected() {
                let [a, b] = page.drawing.ends(o);
                format!("{}  {:.0} × {:.0}", o.kind.name(), (b.x - a.x).abs(), (b.y - a.y).abs())
            } else {
                "960 × 600".to_owned()
            };
            row = row.child(StringView::new(info).height(m::LABEL_ROW));
        }
        row
    }
}
