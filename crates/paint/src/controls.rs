//! The Layers menu stays available when a tile leaves no room for the
//! inspector. Both routes use the same commands and undo history.

use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, KeyDownEvent, Menu, MouseUpEvent, ParentElement as _, Pixels, Styled as _, View as _, WindowCx, div, metrics as m, px, style, theme,
    widgets::{Button, CheckBox, ColorControl, ColorWell, Column, ColumnListView, Glyph, GlyphButton, MenuField, Slider, StringView, TextControl, check_box_width, control, heading, turning_of},
};

use super::{Workspace, ZOOMS};

const MIN_RAIL: f32 = 224.;
const SWATCH_COLUMNS: usize = 8;
const COLORS: [[u8; 3]; 16] = [
    [0, 0, 0],
    [100, 109, 122],
    [195, 203, 215],
    [255, 255, 255],
    [134, 69, 45],
    [201, 37, 53],
    [243, 105, 36],
    [253, 200, 35],
    [46, 133, 56],
    [123, 189, 62],
    [15, 160, 153],
    [69, 185, 234],
    [34, 78, 162],
    [94, 55, 172],
    [187, 64, 176],
    [239, 100, 137],
];

fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}
fn opaque([r, g, b]: [u8; 3]) -> [u8; 4] {
    [r, g, b, 255]
}

impl Workspace {
    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let ready = self.ready();
        let active = self.doc.active;
        let count = self.doc.layers.len();
        let layer = self.doc.current();
        let sizes = Menu::new("New Canvas").item("64 × 64 px", "paint-icon").item("512 × 512 px", "paint-square").item("640 × 400 px", "paint-new").keyed_as("new").item("1920 × 1080 px", "paint-hd");
        let file = Menu::new("File")
            .app_items(None)
            .submenu(sizes)
            .enabled(ready)
            .item("Open…", "paint-open")
            .keyed_as("open")
            .enabled(ready)
            .separator()
            .item("Save", "paint-save")
            .keyed_as("save")
            .enabled(ready && (self.dirty() || self.identity.is_none()))
            .item("Save As…", "paint-save-as")
            .keyed_as("save-as")
            .enabled(ready)
            .item("Export PNG…", "paint-export")
            .enabled(ready)
            .close_quit();
        let (undo, redo) = if let Some(field) = &self.naming {
            let text = field.read(cx);
            (text.can_undo(), text.can_redo())
        } else {
            (ready && self.history.can_undo(), ready && self.history.can_redo())
        };
        let edit = Menu::new("Edit")
            .item("Undo", "paint-undo")
            .keyed_as("undo")
            .enabled(undo)
            .item("Redo", "paint-redo")
            .keyed_as("redo")
            .enabled(redo)
            .separator()
            .item("Select All", "paint-all")
            .keyed_as("select-all")
            .enabled(ready || self.naming.is_some())
            .item("Deselect", "paint-none")
            .enabled(ready && self.selection.is_some())
            .item(if self.selection.is_some() { "Clear Selection" } else { "Clear Layer" }, "paint-clear")
            .enabled(ready && layer.visible);
        let mut opacity = Menu::new("Opacity");
        for value in (0..=100).step_by(10) {
            opacity = opacity.item(format!("{value}%"), format!("paint-opacity-{value}")).checked(layer.opacity == value);
        }
        let mut layers = Menu::new("Layers")
            .item("Add Layer", "paint-add")
            .enabled(ready && self.doc.can_add())
            .item("Rename Layer…", "paint-rename")
            .enabled(ready)
            .item("Duplicate Layer", "paint-duplicate")
            .enabled(ready && self.doc.can_add())
            .item("Remove Layer", "paint-remove")
            .enabled(ready && count > 1)
            .separator()
            .item("Move Up", "paint-up")
            .enabled(ready && active + 1 < count)
            .item("Move Down", "paint-down")
            .enabled(ready && active > 0)
            .item("Visible", "paint-visible")
            .checked(layer.visible)
            .enabled(ready)
            .submenu(opacity)
            .enabled(ready)
            .separator();
        for (i, l) in self.doc.layers.iter().enumerate().rev() {
            layers = layers.item(l.name(), format!("paint-layer-{i}")).checked(i == active).enabled(ready);
        }
        let view = Menu::new("View")
            .item("Zoom In", "paint-larger")
            .keyed_as("bigger")
            .enabled(ready && self.zoom + 1 < ZOOMS.len())
            .item("Zoom Out", "paint-smaller")
            .keyed_as("smaller")
            .enabled(ready)
            .item("Actual Pixels", "paint-actual")
            .checked(self.zoom == 3)
            .enabled(ready)
            .item("Fit to Window", "paint-fit")
            .keyed_as("default-size")
            .checked(self.zoom == 0)
            .enabled(ready);
        vec![file, edit, layers, view]
    }

    fn swatches(&self, swatch: f32, cx: &Cx<Self>) -> Element {
        let mut grid = div().relative().flex().flex_col().flex_shrink_0().child(olo_kit::canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0());
        for colors in COLORS.chunks_exact(SWATCH_COLUMNS) {
            let mut row = div().flex().items_center();
            for &color in colors {
                let chosen = self.rgb == color;
                let name = hex(color);
                let item = control(name.clone(), swatch, swatch, move |g, b, state| {
                    let palette = theme::palette();
                    let r = style::snap_centred(g, b.center(), swatch - 2. * m::SELECTION_PAD, swatch - 2. * m::SELECTION_PAD);
                    if chosen || state.pressed {
                        style::selection_plate(g, r, &palette);
                    }
                    style::paint_swatch(g, r, style::c(opaque(color)), &palette);
                    if state.focused || state.hovered {
                        let outline = style::inset(g, r, -1.);
                        style::frame_rect(g, outline, style::c(if state.focused { palette.keyboard_navigation } else { palette.panel_text }));
                    }
                })
                .agent("Button", name.clone(), Some(chosen))
                .tip(name)
                .look((color, chosen))
                .enabled(self.ready())
                .focusable()
                .on_click(cx.listener(move |v, _, cx| {
                    v.rgb = color;
                    cx.invalidate();
                }));
                row = row.child(item);
            }
            grid = grid.child(row);
        }
        grid
    }

    fn color_menu(&self, cx: &Cx<Self>) -> MenuField {
        let mut colors = COLORS.to_vec();
        let selected = colors.iter().position(|c| *c == self.rgb).unwrap_or_else(|| {
            colors.push(self.rgb);
            colors.len() - 1
        });
        MenuField::new("paint-color", colors.iter().map(|&c| hex(c).into()).collect(), selected)
            .name("Color")
            .swatches(colors.iter().map(|&c| Some((opaque(c), hex(c).into()))).collect())
            .enabled(self.ready())
            .on_change(cx.listener(move |v, index: &usize, cx| {
                if let Some(&color) = colors.get(*index) {
                    v.rgb = color;
                    cx.invalidate();
                }
            }))
    }

    fn inspector(&self, cx: &mut Cx<Self>, tall: bool) -> Element {
        let active = self.doc.active;
        let count = self.doc.layers.len();
        let row = count - 1 - active;
        if self.list.selected_row() != Some(row) {
            self.list.select_row(row);
            self.list.reveal(cx, row);
        }
        let layer = self.doc.current();
        let up = Button::new("Up").min_width(42.).tip("Move Up").enabled(self.ready() && active + 1 < count).on_click(cx.listener(|v, _, cx| {
            v.command("paint-up", cx);
        }));
        let down = Button::new("Down").min_width(42.).tip("Move Down").enabled(self.ready() && active > 0).on_click(cx.listener(|v, _, cx| {
            v.command("paint-down", cx);
        }));
        // Keep both rows of colour samples on the two-point grid, even
        // when the translated layer commands need a wider inspector.
        let needed = check_box_width("Visible") + up.natural_width() + down.natural_width() + 2. * m::TIGHT;
        let swatch = (needed.max(MIN_RAIL) / (2. * SWATCH_COLUMNS as f32)).ceil() * 2.;
        let rail = swatch * SWATCH_COLUMNS as f32;
        let columns = vec![Column::new("Layer", rail - 108.).no_sort(), Column::new("Opacity", 84.).right().no_sort()];
        let list = ColumnListView::new(cx, "paint-layers", &self.list, columns, count, |v, cell, g| {
            if let Some(l) = v.doc.layers.iter().rev().nth(cell.row) {
                match cell.column {
                    0 => cell.text(g, l.name()),
                    _ if l.visible => cell.text(g, format!("{}%", l.opacity)),
                    _ => cell.text(g, olo_kit::words::tr("Hidden")),
                }
            }
        })
        .no_header()
        .row_height(m::CONTROL_HEIGHT)
        .row_key(|v, index| style::key(v.doc.layers.iter().rev().nth(index).map(|l| (l.number, &l.label, l.visible, l.opacity))))
        .on_open(cx.listener(|v, row: &usize, cx| {
            if *row < v.doc.layers.len() && v.ready() {
                v.doc.active = v.doc.layers.len() - 1 - *row;
                v.command("paint-rename", cx);
            }
        }))
        .on_select(cx.listener(|v, _, cx| {
            if let Some(i) = v.list.selected_row().filter(|i| *i < v.doc.layers.len())
                && v.ready()
            {
                v.finish_gesture();
                v.doc.active = v.doc.layers.len() - 1 - i;
            }
            cx.invalidate();
        }));
        let color = div()
            .flex()
            .items_center()
            .gap(px(m::TIGHT))
            .flex_shrink_0()
            .child(div().flex_1().child(heading("Color")))
            .child(StringView::new(hex(self.rgb)).mono(true).dim(true))
            .child(ColorWell::new(style::c(opaque(self.rgb)), m::MARK_ROW));
        let mut colors = div().flex().flex_col().gap(px(m::STACK)).flex_shrink_0().child(color).child(self.swatches(swatch, cx));
        if tall {
            let ramps = ColorControl::new("paint-rgb", self.rgb)
                .ramp_width(rail - 96. - m::SPACING)
                .enabled(self.ready())
                .on_change(cx.listener(|v, rgb: &[u8; 3], cx| {
                    v.rgb = *rgb;
                    cx.invalidate();
                }))
                .build(cx);
            colors = colors.child(ramps);
        }
        let tools = div()
            .flex()
            .items_center()
            .gap(px(m::TIGHT))
            .flex_shrink_0()
            .child(div().flex_1().child(heading("Layers")))
            .child(GlyphButton::new("Add Layer", Glyph::Plus).enabled(self.ready() && self.doc.can_add()).on_click(cx.listener(|v, _, cx| {
                v.command("paint-add", cx);
            })))
            .child(GlyphButton::new("Remove Layer", Glyph::Close).enabled(self.ready() && count > 1).on_click(cx.listener(|v, _, cx| {
                v.command("paint-remove", cx);
            })));
        let options = div()
            .flex()
            .items_center()
            .gap(px(m::TIGHT))
            .flex_shrink_0()
            .child(div().flex_1().child(CheckBox::new("Visible", layer.visible).height(m::CONTROL_HEIGHT).enabled(self.ready()).on_toggle(cx.listener(|v, _, cx| {
                v.command("paint-visible", cx);
            }))))
            .child(up)
            .child(down);
        let opacity =
            Slider::new("paint-opacity", f32::from(layer.opacity), 0. ..=100.).step(1.).width(rail).label("Opacity").value_text(format!("{}%", layer.opacity)).enabled(self.ready()).on_change(
                cx.listener(|v, value: &f32, cx| {
                    if !v.ready() {
                        return;
                    }
                    if v.opacity_start.is_none() {
                        v.opacity_start = Some(v.doc.clone());
                    }
                    v.doc.layers[v.doc.active].opacity = value.round() as u8;
                    if !olo_kit::widgets::control::pointer_held(cx) {
                        v.finish_gesture();
                    }
                    cx.invalidate();
                }),
            );
        let layers = div().flex_1().min_h_0().flex().flex_col().gap(px(m::STACK)).child(tools).child(div().flex_1().min_h_0().overflow_hidden().child(list)).child(options).child(opacity);
        div().w(px(rail)).h_full().flex_shrink_0().flex().flex_col().gap(px(m::SECTION)).child(colors).child(layers)
    }

    fn footer(&self, cx: &Cx<Self>, side: bool, width: f32) -> Element {
        let mut row = div().w_full().h(px(m::CONTROL_HEIGHT)).flex_shrink_0().flex().items_center().gap(px(m::TIGHT));
        if let Some(field) = &self.naming {
            let mut control = TextControl::new(cx, field);
            if width >= 450. {
                control = control.label("Layer name:");
            }
            return row
                .child(div().flex_1().min_w_0().child(control))
                .child(Button::new("Cancel").min_width(60.).on_click(cx.listener(|v, _, cx| v.finish_name(false, cx))))
                .child(Button::new("Rename").min_width(60.).enabled(!field.read(cx).text().trim().is_empty()).on_click(cx.listener(|v, _, cx| v.finish_name(true, cx))));
        }
        if let Some(job) = &self.job {
            return row
                .child(turning_of(m::LABEL_ROW))
                .child(div().flex_1().min_w_0().child(StringView::new(job.label).cut(true)))
                .child(Button::new("Cancel").on_click(cx.listener(|v, _, cx| v.cancel(cx))));
        }
        let title = if self.dirty() { format!("{} · {}", self.name(), olo_kit::words::tr("Modified")) } else { self.name() };
        let zoom = MenuField::new("paint-zoom", ZOOMS.iter().enumerate().map(|(i, z)| if i == 0 { olo_kit::words::tr("Fit").into() } else { format!("{:.0}%", z * 100.).into() }).collect(), self.zoom)
            .name("Zoom")
            .enabled(self.ready())
            .on_change(cx.listener(|v, index: &usize, cx| {
                v.finish_gesture();
                v.set_zoom(*index);
                cx.invalidate();
            }));
        if !side {
            row = row.child(self.color_menu(cx));
        }
        let label = if !side && width < 450. { self.doc.current().name() } else { title };
        row = row.child(div().flex_1().min_w_0().child(StringView::new(label).cut(true)));
        if width >= 540. {
            let (w, h) = (self.doc.width, self.doc.height);
            row = row.child(StringView::new(format!("{w} × {h} px")).dim(true));
        }
        if width >= 740. {
            row = row
                .child(Button::new("Undo").min_width(60.).enabled(self.ready() && self.history.can_undo()).on_click(cx.listener(|v, _, cx| {
                    v.command("paint-undo", cx);
                })))
                .child(Button::new("Redo").min_width(60.).enabled(self.ready() && self.history.can_redo()).on_click(cx.listener(|v, _, cx| {
                    v.command("paint-redo", cx);
                })));
        }
        row.child(zoom)
    }

    pub(super) fn layout(&self, cx: &mut Cx<Self>) -> Element {
        let (width, height) = (f32::from(self.available.width), f32::from(self.available.height));
        let side = width >= 656. && height >= 352.;
        let mut main = div().flex_1().min_h_0().w_full().flex().gap(px(m::SECTION)).child(div().flex_1().min_w_0().min_h_0().h_full().overflow_hidden().child(self.canvas(cx)));
        if side {
            main = main.child(self.inspector(cx, height >= 448.));
        }
        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(m::STACK))
            .overflow_hidden()
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && v.naming.as_ref().is_some_and(|f| !f.read(cx).is_composing()) {
                    v.finish_name(false, cx);
                    cx.stop_propagation();
                }
            }))
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.available != b.size {
                    v.available = b.size;
                    cx.invalidate();
                }
            }))
            .on_window_mouse_up(cx.listener(|v, _: &MouseUpEvent, cx| {
                if v.opacity_start.is_some() {
                    v.finish_gesture();
                    cx.invalidate();
                }
            }))
            .child(main)
            .child(self.footer(cx, side, width))
    }
}
