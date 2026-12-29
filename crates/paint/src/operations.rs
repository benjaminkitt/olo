//! Canvas, menus, inspector and keyboard share these operations.

use std::sync::atomic::AtomicBool;

use olo_kit::{Cx, Menu, Pixels, Point, View as _, menu::context_menu};

use super::{Document, Dot, Filter, Lettering, Outcome, Page, Selection, Tool, Workspace, ZOOMS, bitmap::TOO_LARGE, layers::Blend, options::SizeKind, transform::Transform};

impl Workspace {
    pub(super) fn perform(&mut self, name: &'static str, cx: &mut Cx<Self>, op: impl FnOnce(&mut Document, &AtomicBool) -> Result<(), String> + Send + 'static) {
        let mut doc = self.doc.for_worker();
        self.work(name, cx, move |stop| {
            op(&mut doc, stop)?;
            doc.prepare_tiles(stop)?;
            Ok(Outcome::Edited(doc, name))
        });
    }

    pub(super) fn select_region(&mut self, cx: &mut Cx<Self>, op: impl FnOnce(&Document, &AtomicBool) -> Result<Option<Selection>, String> + Send + 'static) {
        let doc = self.doc.clone();
        self.work("Selecting…", cx, move |stop| Ok(Outcome::Selected(op(&doc, stop)?)));
    }

    pub(super) fn transform(&mut self, op: Transform, selected: bool, cx: &mut Cx<Self>) {
        self.perform(op.name(), cx, move |doc, stop| doc.transform(op, selected, stop));
    }

    pub(super) fn apply_filter(&mut self, effect: Filter, cx: &mut Cx<Self>) {
        if !self.doc.current().editable() {
            self.error("Choose a visible pixel layer or mask.", cx);
            return;
        }
        self.perform(effect.name(), cx, move |doc, stop| doc.filter(effect, stop));
    }

    pub(super) fn start_text(&mut self, location: Option<Dot>, cx: &mut Cx<Self>) {
        let new = location.is_some();
        if new && !self.doc.can_add() {
            self.error(TOO_LARGE, cx);
            return;
        }
        let [r, g, b] = self.rgb;
        let text = match location {
            Some(Dot(x, y)) => Lettering { text: String::new(), family: String::new(), size: 32, bold: false, italic: false, ink: [r, g, b, 255], placement: [1., 0., 0., 1., x as f32, y as f32] },
            None => {
                let Some(text) = self.doc.current().props.text.clone() else {
                    return;
                };
                text
            }
        };
        self.work("Loading fonts…", cx, move |stop| {
            let fonts = olo_font_book::text::families();
            super::bitmap::check(stop)?;
            if fonts.is_empty() {
                return Err("No fonts are available.".into());
            }
            Ok(Outcome::Fonts(fonts, text, new))
        });
    }

    pub(super) fn tool_named(&mut self, name: &str, cx: &mut Cx<Self>) -> bool {
        let Some(tool) = Tool::parse(name) else {
            return false;
        };
        if !self.ready() {
            return false;
        }
        self.finish_gesture();
        if self.tool != tool {
            self.tool = tool;
            cx.emit(name.to_owned());
        }
        self.canvas_focus.focus(cx);
        cx.invalidate();
        true
    }

    pub(super) fn reorder_layer(&mut self, from: usize, to: usize) {
        if from == to || from >= self.doc.layers.len() || to >= self.doc.layers.len() {
            return;
        }
        self.edit("Move Layer", |doc| {
            let layer = doc.layers.remove(from);
            doc.layers.insert(to, layer);
            doc.active = to;
        });
    }

    pub(super) fn jump_to(&mut self, row: usize) {
        if row >= self.history.len() {
            return;
        }
        let initial = (self.doc.width, self.doc.height);
        while self.history.position() != row {
            let redo = row > self.history.position();
            self.history.step(&mut self.doc, redo);
        }
        if initial != (self.doc.width, self.doc.height) {
            self.set_zoom(0);
            self.clone_source = None;
        }
    }

    pub(super) fn context(&self, at: Point<Pixels>, layers: bool, cx: &mut Cx<Self>) {
        let menu = if layers {
            self.layer_menu()
        } else {
            let mut menu = Menu::new("Painting")
                .item("Cut", "paint-cut")
                .enabled(self.doc.current().erasable())
                .item("Copy", "paint-copy")
                .item("Copy Merged", "paint-copy-merged")
                .item("Paste", "paint-paste")
                .enabled(self.doc.can_add())
                .separator();
            if self.doc.selection.is_some() {
                menu = menu.submenu(self.selection_menu()).enabled(self.doc.current().erasable()).item("Crop to Selection", "paint-crop").item("Deselect", "paint-none");
            } else {
                menu = menu.item("Select All", "paint-all").item("Add Layer", "paint-add").enabled(self.doc.can_add());
            }
            menu.separator().item("Actual Pixels", "paint-actual").item("Fit to Window", "paint-fit")
        };
        let listener = cx.listener(|v, cmd: &str, cx| {
            v.command(cmd, cx);
        });
        context_menu(cx, menu, at, listener);
    }

    pub(super) fn show_page(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.scroll = olo_kit::ScrollHandle::new();
        }
        self.side.show_pane();
    }

    pub(super) fn paint_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let active = self.doc.active;
        let count = self.doc.layers.len();
        let current = self.doc.current();
        let edit = current.editable();
        let selected = self.doc.selection.is_some();
        let movable = selected && current.erasable();
        let mask = current.mask.is_some();
        match command {
            "paint-undo" if self.history.can_undo() => self.jump_to(self.history.position() - 1),
            "paint-redo" if self.history.can_redo() => self.jump_to(self.history.position() + 1),
            "paint-all" => self.doc.selection = Some(self.doc.area().into()),
            "paint-none" => self.doc.selection = None,
            "paint-invert-selection" if selected => self.select_region(cx, |doc, stop| Selection::by(doc, |p| !doc.selected(p), stop)),
            "paint-clear" if current.erasable() => self.change_pixels(None, cx),
            "paint-copy" | "paint-copy-merged" => self.copy_image(false, command == "paint-copy-merged", cx),
            "paint-cut" if current.erasable() => self.copy_image(true, false, cx),
            "paint-paste" if self.doc.can_add() => self.paste_image(cx),
            "paint-crop" if selected => self.transform(Transform::Crop(self.doc.bounds()), false, cx),
            "paint-size" => self.size_form(SizeKind::Image, cx),
            "paint-canvas-size" => self.size_form(SizeKind::Canvas, cx),
            "paint-new-size" => self.size_form(SizeKind::New, cx),
            "paint-selection-size" if movable => self.size_form(SizeKind::Selection, cx),
            "paint-rotate-left" => self.transform(Transform::RotateLeft, false, cx),
            "paint-rotate-right" => self.transform(Transform::RotateRight, false, cx),
            "paint-flip-h" => self.transform(Transform::FlipHorizontal, false, cx),
            "paint-flip-v" => self.transform(Transform::FlipVertical, false, cx),
            "paint-selection-left" if movable => self.transform(Transform::RotateLeft, true, cx),
            "paint-selection-right" if movable => self.transform(Transform::RotateRight, true, cx),
            "paint-selection-h" if movable => self.transform(Transform::FlipHorizontal, true, cx),
            "paint-selection-v" if movable => self.transform(Transform::FlipVertical, true, cx),
            "paint-add" if self.doc.can_add() => self.edit("Add Layer", |doc| doc.add(false)),
            "paint-duplicate" if self.doc.can_add() && (!mask || self.doc.room_for(2)) => self.edit("Duplicate Layer", |doc| doc.add(true)),
            "paint-rename" => self.start_name(current.name(), cx),
            "paint-remove" if count > 1 => self.edit("Remove Layer", |doc| {
                doc.layers.remove(active);
                doc.active = active.min(count - 2);
            }),
            "paint-up" if active + 1 < count => self.reorder_layer(active, active + 1),
            "paint-down" if active > 0 => self.reorder_layer(active, active - 1),
            "paint-visible" => self.edit("Visible", |doc| doc.layers[active].visible = !doc.layers[active].visible),
            "paint-lock-alpha" if !current.props.edit_mask => self.edit("Lock Alpha", |doc| doc.layers[active].props.lock_alpha = !doc.layers[active].props.lock_alpha),
            "paint-mask" if !mask && self.doc.room_for(1) => self.perform("Add Mask", cx, Document::add_mask),
            "paint-apply-mask" if mask => self.perform("Apply Mask", cx, Document::apply_mask),
            "paint-edit-mask" if mask => self.edit("Edit Mask", |doc| doc.layers[active].props.edit_mask = !doc.layers[active].props.edit_mask),
            "paint-delete-mask" if mask => self.edit("Remove Mask", |doc| {
                doc.layers[active].mask = None;
                doc.layers[active].props.edit_mask = false;
            }),
            "paint-merge" if active > 0 && current.visible && self.doc.layers[active - 1].visible => self.perform("Merge Down", cx, |doc, stop| doc.merge(false, stop)),
            "paint-flatten" if count > 1 => self.perform("Flatten Image", cx, |doc, stop| doc.merge(true, stop)),
            "paint-edit-text" if current.props.text.is_some() => self.start_text(None, cx),
            "paint-rasterize" if current.props.text.is_some() => self.edit("Rasterize Text", |doc| doc.layers[active].props.text = None),
            "paint-fit" => self.set_zoom(0),
            "paint-actual" => self.set_zoom(3),
            "paint-larger" if self.zoom + 1 < ZOOMS.len() => self.zoom_step(true, cx),
            "paint-smaller" => self.zoom_step(false, cx),
            "paint-grid" => self.grid = !self.grid,
            "paint-pixel-art" => {
                self.smooth = false;
                self.grid = true;
                self.set_zoom(7);
                self.tool_named("pixel", cx);
            }
            "paint-swap" => std::mem::swap(&mut self.rgb, &mut self.palette.secondary),
            "paint-palette-save" => self.palette_command(command, cx),
            "paint-palette-open" => self.palette_command(command, cx),
            "paint-inspector" if !self.sections().is_empty() => self.side.toggle(),
            "paint-clone-source" => self.clone_source = None,
            "paint-apply-filter" if edit => self.apply_filter(self.effect, cx),
            _ => {
                if let Some(name) = command.strip_prefix("paint-tool-") {
                    return self.tool_named(name, cx);
                }
                if let Some(index) = command.strip_prefix("paint-page-").and_then(|s| s.parse::<usize>().ok()).and_then(|i| Page::ALL.get(i)).filter(|entry| self.available_page(entry.0)) {
                    self.show_page(index.0);
                } else if let Some(layer) = command.strip_prefix("paint-layer-").and_then(|s| s.parse::<usize>().ok()).filter(|i| *i < count) {
                    self.doc.active = layer;
                } else if let Some(alpha) = command.strip_prefix("paint-opacity-").and_then(|s| s.parse::<u8>().ok()).filter(|a| *a <= 100) {
                    self.edit("Opacity", |doc| doc.layers[active].opacity = alpha);
                } else if let Some(&(blend, _)) = command.strip_prefix("paint-blend-").and_then(|s| s.parse::<usize>().ok()).and_then(|i| Blend::ALL.get(i)) {
                    self.edit("Blend Mode", |doc| doc.layers[active].props.blend = blend);
                } else if let Some(&effect) = command.strip_prefix("paint-filter-").and_then(|s| s.parse::<usize>().ok()).and_then(|i| Filter::ALL.get(i)) {
                    self.effect = effect;
                    if matches!(effect, Filter::Grayscale | Filter::Invert) || !self.sections().iter().any(|(p, panel)| *p == Page::Effects && panel.find("ApplyFilter").is_some()) {
                        self.apply_filter(effect, cx);
                    } else {
                        self.show_page(Page::Effects);
                    }
                } else {
                    return false;
                }
            }
        }
        true
    }
}
