//! The Layers menu stays available when a tile leaves no room for the
//! inspector. Both routes use the same commands and undo history.

use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point, Styled as _,
    View as _, WindowCx, div, metrics as m, px, style, theme,
    widgets::{Button, CheckBox, ColorWell, Column, ColumnListView, Glyph, GlyphButton, MenuField, Slider, StringView, TextControl, control, heading, turning_of},
};

use super::{Filter, Page, Tool, Workspace, ZOOMS, layers::Blend};
use olo_kit::parts::Part;

const SWATCH_COLUMNS: usize = 8;
pub(super) const COLORS: [[u8; 3]; 16] = [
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

pub(super) fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}
pub(super) fn opaque([r, g, b]: [u8; 3]) -> [u8; 4] {
    [r, g, b, 255]
}

// The two right-hand controls share an edge as the layer gains a mask.
// Let each row wrap independently when translated labels need more room.
fn layer_action_widths(rail: f32) -> (f32, f32) {
    use olo_kit::widgets::{button_width, check_box_width};
    let up = Button::new("Up").min_width(42.).natural_width();
    let down = Button::new("Down").min_width(42.).natural_width();
    let mask = button_width("Add Mask", false).max(check_box_width("Edit Mask"));
    let button = up.max(down).max(((mask - m::TIGHT) / 4.).ceil() * 2.);
    let column = 2. * button + m::TIGHT;
    let left = check_box_width("Visible").max(check_box_width("Lock Alpha"));
    if left + 2. * m::TIGHT + column <= rail { (button, column) } else { (up.max(down), mask) }
}

impl Workspace {
    // on_drag_move hears the whole window. A stroke on the canvas must
    // never change the color wheel or scroll the navigator.
    pub(super) fn inspector_picker(element: Element, pick: fn(&mut Self, Point<Pixels>, &mut Cx<Self>), cx: &Cx<Self>) -> Element {
        element
            .on_window_mouse_down(|_, cx| *cx.node_state::<bool>() = false)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, e: &MouseDownEvent, cx| {
                    if v.ready() {
                        *cx.node_state::<bool>() = true;
                        pick(v, e.position, cx);
                    }
                }),
            )
            .on_drag_move(cx.listener(move |v, e: &MouseMoveEvent, cx| {
                if e.dragging() && *cx.node_state::<bool>() && v.ready() {
                    pick(v, e.position, cx);
                }
            }))
            .on_window_mouse_up(|_, cx| *cx.node_state::<bool>() = false)
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let ready = self.ready();
        let editable = self.doc.current().editable();
        let erasable = self.doc.current().erasable();
        let selection = self.doc.selection.is_some();
        let sizes = Menu::new("New Canvas")
            .item("64 × 64 px", "paint-icon")
            .item("512 × 512 px", "paint-square")
            .item("640 × 400 px", "paint-new")
            .keyed_as("new")
            .item("1920 × 1080 px", "paint-hd")
            .item("Custom Size…", "paint-new-size");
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
            .item("Export Image…", "paint-export")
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
            .item("Cut", "paint-cut")
            .keyed_as("cut")
            .enabled(ready && erasable)
            .item("Copy", "paint-copy")
            .keyed_as("copy")
            .enabled(ready)
            .item("Copy Merged", "paint-copy-merged")
            .enabled(ready)
            .item("Paste", "paint-paste")
            .keyed_as("paste")
            .enabled(ready && self.doc.can_add())
            .item(if selection { "Clear Selection" } else { "Clear Layer" }, "paint-clear")
            .enabled(ready && erasable)
            .separator()
            .item("Select All", "paint-all")
            .keyed_as("select-all")
            .enabled(ready || self.naming.is_some())
            .item("Deselect", "paint-none")
            .enabled(ready && selection)
            .item("Invert Selection", "paint-invert-selection")
            .enabled(ready && selection)
            .submenu(self.selection_menu())
            .enabled(ready && selection && erasable);
        let mut tools = Menu::new("Tools");
        for (tool, name, label, key) in Tool::ALL {
            tools = tools.item(format!("{}   {}", olo_kit::words::tr(label), key.to_ascii_uppercase()), format!("paint-tool-{name}")).checked(self.tool == tool).enabled(ready);
        }
        tools =
            tools.separator().item("Swap Colors", "paint-swap").enabled(ready).item("Open Palette…", "paint-palette-open").enabled(ready).item("Save Palette…", "paint-palette-save").enabled(ready);
        let mut filters = Menu::new("Adjustments");
        for (i, effect) in Filter::ALL.iter().enumerate() {
            filters = filters.item(effect.name(), format!("paint-filter-{i}"));
        }
        let image = Menu::new("Image")
            .item("Crop to Selection", "paint-crop")
            .enabled(ready && selection)
            .item("Image Size…", "paint-size")
            .enabled(ready)
            .item("Canvas Size…", "paint-canvas-size")
            .enabled(ready)
            .separator()
            .item("Rotate Left", "paint-rotate-left")
            .enabled(ready)
            .item("Rotate Right", "paint-rotate-right")
            .enabled(ready)
            .item("Flip Horizontal", "paint-flip-h")
            .enabled(ready)
            .item("Flip Vertical", "paint-flip-v")
            .enabled(ready)
            .separator()
            .submenu(filters)
            .enabled(ready && editable)
            .item("Pixel Art", "paint-pixel-art")
            .enabled(ready);
        let sections = self.sections();
        let mut view = Menu::new("View")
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
            .enabled(ready)
            .item("Pixel Grid", "paint-grid")
            .checked(self.grid)
            .enabled(ready);
        if !sections.is_empty() {
            view = view.separator().item("Inspector", "paint-inspector").checked(self.side.showing()).enabled(ready);
        }
        for (page, _) in sections {
            let i = Page::ALL.iter().position(|(p, _)| *p == page).unwrap();
            view = view.item(page.title(), format!("paint-page-{i}")).checked(self.side.showing() && self.page == page).enabled(ready);
        }
        olo_kit::menu::with_command_profile(vec![file, edit, tools, image, self.layer_menu(), view], "olo.paint")
    }

    pub(super) fn selection_menu(&self) -> Menu {
        Menu::new("Transform Selection")
            .item("Resize Selection…", "paint-selection-size")
            .item("Rotate Left", "paint-selection-left")
            .item("Rotate Right", "paint-selection-right")
            .item("Flip Horizontal", "paint-selection-h")
            .item("Flip Vertical", "paint-selection-v")
    }

    pub(super) fn layer_menu(&self) -> Menu {
        let active = self.doc.active;
        let count = self.doc.layers.len();
        let current = self.doc.current();
        let mask = current.mask.is_some();
        let ready = self.ready();
        let mut opacity = Menu::new("Opacity");
        for value in (0..=100).step_by(10) {
            opacity = opacity.item(format!("{value}%"), format!("paint-opacity-{value}")).checked(current.opacity == value);
        }
        let mut blend = Menu::new("Blend Mode");
        for (i, (mode, label)) in Blend::ALL.iter().enumerate() {
            blend = blend.item(*label, format!("paint-blend-{i}")).checked(*mode == current.props.blend);
        }
        let mut mask_menu = Menu::new("Layer Mask")
            .item("Add Mask", "paint-mask")
            .enabled(!mask && self.doc.room_for(1))
            .item("Edit Mask", "paint-edit-mask")
            .enabled(mask)
            .checked(current.props.edit_mask)
            .item("Apply Mask", "paint-apply-mask")
            .enabled(mask)
            .item("Remove Mask", "paint-delete-mask")
            .enabled(mask);
        if !ready {
            mask_menu = mask_menu.enabled(false);
        }
        let mut layers = Menu::new("Layers")
            .item("Add Layer", "paint-add")
            .enabled(ready && self.doc.can_add())
            .item("Rename Layer…", "paint-rename")
            .enabled(ready)
            .item("Duplicate Layer", "paint-duplicate")
            .enabled(ready && self.doc.can_add() && (!mask || self.doc.room_for(2)))
            .item("Remove Layer", "paint-remove")
            .enabled(ready && count > 1)
            .separator()
            .item("Move Up", "paint-up")
            .enabled(ready && active + 1 < count)
            .item("Move Down", "paint-down")
            .enabled(ready && active > 0)
            .item("Merge Down", "paint-merge")
            .enabled(ready && active > 0 && current.visible && self.doc.layers[active - 1].visible)
            .item("Flatten Image", "paint-flatten")
            .enabled(ready && count > 1)
            .separator()
            .item("Visible", "paint-visible")
            .checked(current.visible)
            .enabled(ready)
            .item("Lock Alpha", "paint-lock-alpha")
            .checked(current.props.lock_alpha)
            .enabled(ready && !current.props.edit_mask)
            .submenu(opacity)
            .enabled(ready)
            .submenu(blend)
            .enabled(ready)
            .submenu(mask_menu)
            .enabled(ready)
            .item("Edit Text…", "paint-edit-text")
            .enabled(ready && current.props.text.is_some())
            .item("Rasterize Text", "paint-rasterize")
            .enabled(ready && current.props.text.is_some())
            .separator();
        for (i, layer) in self.doc.layers.iter().enumerate().rev() {
            layers = layers.item(layer.name(), format!("paint-layer-{i}")).checked(i == active).enabled(ready);
        }
        layers
    }
    pub(super) fn swatches(&self, palette: &[[u8; 3]], start: usize, swatch: f32, cx: &Cx<Self>) -> Element {
        let mut grid = div().relative().flex().flex_col().flex_shrink_0().child(olo_kit::canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0());
        for (r, colors) in palette.chunks(SWATCH_COLUMNS).enumerate() {
            let mut row = div().flex().items_center();
            for (c, &color) in colors.iter().enumerate() {
                let chosen = if start == usize::MAX { self.rgb == color } else { self.palette.index == start + r * SWATCH_COLUMNS + c };
                let name = hex(color);
                let item = control(format!("paint-swatch-{start}-{r}-{c}"), swatch, swatch, move |g, b, state| {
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
                    if start != usize::MAX {
                        v.palette.index = start + r * SWATCH_COLUMNS + c;
                    }
                    v.rgb = color;
                    cx.invalidate();
                }));
                row = row.child(item);
            }
            grid = grid.child(row);
        }
        grid
    }

    pub(super) fn color_menu(&self, cx: &Cx<Self>) -> MenuField {
        let mut colors = self.palette.colors.clone();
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
                    if *index < v.palette.colors.len() {
                        v.palette.index = *index;
                    }
                    v.rgb = color;
                    cx.invalidate();
                }
            }))
    }

    fn layer_list(&self, cx: &mut Cx<Self>, rail: f32) -> Element {
        let active = self.doc.active;
        let count = self.doc.layers.len();
        let row = count - 1 - active;
        if self.list.selected_row() != Some(row) {
            self.list.select_row(row);
            self.list.reveal(cx, row);
        }
        let columns = vec![Column::new("Layer", rail - 90.).no_sort(), Column::new("Opacity", 68.).right().no_sort()];
        let list = ColumnListView::new(cx, "paint-layers", &self.list, columns, count, |v, cell, g| {
            if let Some(l) = v.doc.layers.iter().rev().nth(cell.row) {
                match cell.column {
                    0 => {
                        super::thumbnails::cell_preview(cell, g, &v.doc, Some(l));
                        cell.text(g, l.name());
                    }
                    _ if l.visible => cell.text(g, format!("{}%", l.opacity)),
                    _ => cell.text(g, olo_kit::words::tr("Hidden")),
                }
            }
        })
        .no_header()
        .row_height(36.)
        .row_key(|v, index| style::key((v.history.revision(), v.drag.is_some(), v.doc.layers.iter().rev().nth(index).map(|l| (l.number, &l.label, l.visible, l.opacity, l.props.edit_mask)))))
        .on_drag(cx.listener(|v, row: &usize, cx| {
            if v.ready() && *row < v.doc.layers.len() {
                v.reorder = Some(v.doc.layers.len() - 1 - *row);
                cx.invalidate();
            }
        }))
        .on_context(cx.listener(|v, event: &(usize, olo_kit::Point<Pixels>), cx| {
            if v.ready() && event.0 < v.doc.layers.len() {
                v.doc.active = v.doc.layers.len() - 1 - event.0;
                v.context(event.1, true, cx);
            }
        }))
        .on_open(cx.listener(|v, row: &usize, cx| {
            if *row < v.doc.layers.len() && v.ready() {
                v.doc.active = v.doc.layers.len() - 1 - *row;
                v.command(if v.doc.current().props.text.is_some() { "paint-edit-text" } else { "paint-rename" }, cx);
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
        div().flex_1().min_h_0().overflow_hidden().child(list)
    }

    pub(super) fn layer_part(&self, part: &Part, rail: f32, height: f32, cx: &mut Cx<Self>) -> Option<Element> {
        let count = self.doc.layers.len();
        let active = self.doc.active;
        let layer = self.doc.current();
        Some(match part.kind.as_str() {
            "LayerList" => self.layer_list(cx, rail),
            "BitmapSwatches" => {
                let rows = part.number("rows").unwrap_or(2.).clamp(1., 4.) as usize;
                let swatch = (rail / (2. * SWATCH_COLUMNS as f32)).floor() * 2.;
                if height < 368. + rows as f32 * swatch {
                    return None;
                }
                let color = div()
                    .flex()
                    .items_center()
                    .gap(px(m::TIGHT))
                    .flex_shrink_0()
                    .child(div().flex_1().min_w_0().child(heading("Color").cut(true)))
                    .child(StringView::new(hex(self.rgb)).mono(true).dim(true))
                    .child(ColorWell::new(style::c(opaque(self.rgb)), m::MARK_ROW));
                let capacity = SWATCH_COLUMNS * rows;
                let page = self.palette.index / capacity * capacity;
                div().flex().flex_col().gap(px(m::STACK)).flex_shrink_0().child(color).child(self.swatches(
                    &self.palette.colors[page..(page + capacity).min(self.palette.colors.len())],
                    page,
                    swatch,
                    cx,
                ))
            }
            "LayerHeading" => {
                let tools = div()
                    .flex()
                    .items_center()
                    .gap(px(m::TIGHT))
                    .flex_shrink_0()
                    .child(div().flex_1().min_w_0().child(heading("Layers").cut(true)))
                    .child(GlyphButton::new("Add Layer", Glyph::Plus).enabled(self.ready() && self.doc.can_add()).on_click(cx.listener(|v, _, cx| {
                        v.command("paint-add", cx);
                    })))
                    .child(GlyphButton::new("Remove Layer", Glyph::Close).enabled(self.ready() && count > 1).on_click(cx.listener(|v, _, cx| {
                        v.command("paint-remove", cx);
                    })));
                tools
            }
            "LayerBlend" if height >= 274. => {
                let mode = Blend::ALL.iter().position(|(m, _)| *m == layer.props.blend).unwrap_or_default();
                let blend = MenuField::new("paint-blend", Blend::ALL.iter().map(|m| m.1.into()).collect(), mode).name("Blend Mode").width(rail).enabled(self.ready()).on_change(cx.listener(
                    |v, i: &usize, cx| {
                        v.command(&format!("paint-blend-{i}"), cx);
                    },
                ));

                blend.into_element()
            }
            "LayerOpacity" if height >= 226. => {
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
                opacity.into_element()
            }
            "LayerVisibility" if height >= 226. => CheckBox::new("Visible", layer.visible)
                .height(m::CONTROL_HEIGHT)
                .enabled(self.ready())
                .on_toggle(cx.listener(|v, _, cx| {
                    v.command("paint-visible", cx);
                }))
                .into_element(),
            "LayerOrder" if height >= 226. => {
                let (button, _) = layer_action_widths(rail);
                let up = Button::new("Up").min_width(button).tip("Move Up").enabled(self.ready() && active + 1 < count).on_click(cx.listener(|v, _, cx| {
                    v.command("paint-up", cx);
                }));
                let down = Button::new("Down").min_width(button).tip("Move Down").enabled(self.ready() && active > 0).on_click(cx.listener(|v, _, cx| {
                    v.command("paint-down", cx);
                }));
                // Move both buttons to the next line together when the
                // translated labels are wide. Short tiles retain the menu.
                let pair = up.natural_width() + down.natural_width() + m::TIGHT;
                let full = olo_kit::widgets::check_box_width("Visible") + pair + 2. * m::TIGHT;
                if rail < pair || (rail < full && height < 390.) {
                    return None;
                }
                div().flex().flex_shrink_0().items_center().gap(px(m::TIGHT)).child(up).child(down)
            }
            "LayerText" if height >= 330. && layer.props.text.is_some() => Button::new("Edit Text…")
                .enabled(self.ready())
                .on_click(cx.listener(|v, _, cx| {
                    v.command("paint-edit-text", cx);
                }))
                .into_element(),
            "LayerAlpha" if height >= 330. => CheckBox::new("Lock Alpha", layer.props.lock_alpha)
                .height(m::CONTROL_HEIGHT)
                .enabled(self.ready() && !layer.props.edit_mask)
                .on_toggle(cx.listener(|v, _, cx| {
                    v.command("paint-lock-alpha", cx);
                }))
                .into_element(),
            "LayerMask" if height >= 390. && layer.mask.is_some() => {
                let (_, column) = layer_action_widths(rail);
                div().w(px(column)).flex_shrink_0().child(CheckBox::new("Edit Mask", layer.props.edit_mask).height(m::CONTROL_HEIGHT).enabled(self.ready()).on_toggle(cx.listener(|v, _, cx| {
                    v.command("paint-edit-mask", cx);
                })))
            }
            "LayerMask" if height >= 390. => {
                let (_, column) = layer_action_widths(rail);
                Button::new("Add Mask")
                    .min_width(column)
                    .enabled(self.ready() && self.doc.room_for(1))
                    .on_click(cx.listener(|v, _, cx| {
                        v.command("paint-mask", cx);
                    }))
                    .into_element()
            }
            _ => return None,
        })
    }

    pub(super) fn zoom_control(&self, cx: &Cx<Self>) -> Element {
        let zoom = MenuField::new("paint-zoom", ZOOMS.iter().enumerate().map(|(i, z)| if i == 0 { olo_kit::words::tr("Fit").into() } else { format!("{:.0}%", z * 100.).into() }).collect(), self.zoom)
            .name("Zoom")
            .enabled(self.ready())
            .on_change(cx.listener(|v, index: &usize, cx| {
                v.finish_gesture();
                v.set_zoom(*index);
                cx.invalidate();
            }));
        zoom.into_element()
    }

    // Keep save progress, cancellation and in-progress field edits
    // reachable even if a layer removes the optional status controls.
    fn pending_control(&self, cx: &Cx<Self>, width: f32) -> Element {
        let row = div().w_full().h(px(m::CONTROL_HEIGHT)).flex_shrink_0().flex().items_center().gap(px(m::TIGHT));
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
        row
    }

    pub(super) fn layout(&self, cx: &mut Cx<Self>) -> Element {
        let (width, height) = (f32::from(self.available.width), f32::from(self.available.height));
        // The multiline text editor takes more room than the usual
        // footer. Fold the tools before a row could disappear behind it.
        let height = height
            - match &self.options {
                Some(super::Form::Text { .. }) => 56. + m::STACK + if width < 574. { m::STACK + m::CONTROL_HEIGHT } else { 0. },
                Some(super::Form::Size { .. }) if width <= 660. => m::STACK + m::CONTROL_HEIGHT,
                _ => 0.,
            };
        let main = self.composed_content(cx, width, height);
        let mut layout = div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(m::STACK))
            .overflow_hidden()
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    if v.naming.as_ref().is_some_and(|f| !f.read(cx).is_composing()) {
                        v.finish_name(false, cx);
                        cx.stop_propagation();
                    } else if v.options.is_some() && v.job.is_none() {
                        v.form_command("paint-cancel", cx);
                        cx.stop_propagation();
                    } else if v.reorder.take().is_some() {
                        v.drop_over = None;
                        v.list.mark_drop(None);
                        cx.invalidate();
                        cx.stop_propagation();
                    }
                }
            }))
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.available != b.size {
                    v.available = b.size;
                    cx.invalidate();
                }
            }))
            .on_drag_move(cx.listener(|v, e: &olo_kit::MouseMoveEvent, cx| {
                if v.reorder.is_some() && e.dragging() {
                    let over = v.list.row_under(e.position);
                    if v.drop_over != over {
                        v.drop_over = over;
                        v.list.mark_drop(over);
                        cx.invalidate_at_frame();
                    }
                }
            }))
            .on_window_mouse_up(cx.listener(|v, e: &MouseUpEvent, cx| {
                if v.opacity_start.is_some() {
                    v.finish_gesture();
                    cx.invalidate();
                }
                if let Some(from) = v.reorder.take() {
                    v.drop_over = None;
                    v.list.mark_drop(None);
                    if let Some(row) = v.list.row_under(e.position)
                        && v.ready()
                    {
                        let row = row.unwrap_or(v.doc.layers.len() - 1).min(v.doc.layers.len() - 1);
                        v.reorder_layer(from, v.doc.layers.len() - 1 - row);
                    }
                    cx.invalidate();
                }
            }))
            .child(main);
        if let Some(form) = &self.options
            && self.job.is_none()
        {
            layout = layout.child(self.form_bar(form, width, cx));
        } else if self.job.is_some() || self.naming.is_some() {
            layout = layout.child(self.pending_control(cx, width));
        }
        layout
    }
}
