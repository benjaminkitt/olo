//! The side pane switches to the whole work area in a narrow tile.
//! Property fields apply on Return and retain their own text undo.

use super::{
    Workspace,
    composition::{panels, parts},
    document::{Board, COLORS, LIMIT, Layer, MAX_BOARDS, MAX_LAYERS, valid_label},
    library,
};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, IntoElement as _, Menu, ParentElement as _, ScrollHandle, Styled as _, WindowCx, div, menu, metrics as m,
    parts::Part,
    px, style, theme,
    widgets::{
        Button, CheckBox, Column, ColumnListView, Front, ListModel, MenuField, Panes, ScrollView, SidePane, StringView, TextControl, TextField, TextFieldEvent, control, heading, side_divider_within,
    },
    words,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub const PANELS: [&str; 6] = ["Properties", "Layers", "Pages", "History", "Shapes", "Templates"];
pub const SECTIONS: [&str; 6] = ["properties", "layers", "pages", "history", "shapes", "templates"];
const FIELDS: [(&str, &str); 16] = [
    ("x", "X"),
    ("y", "Y"),
    ("width", "Width"),
    ("height", "Height"),
    ("angle", "Rotation"),
    ("stroke", "Stroke"),
    ("fill", "Fill"),
    ("gradient", "Gradient"),
    ("opacity", "Opacity (%)"),
    ("size", "Text size"),
    ("layer-name", "Name"),
    ("page-width", "Page width"),
    ("page-height", "Page height"),
    ("page-name", "Name"),
    ("family", "Family"),
    ("weight", "Weight"),
];

pub struct Inspector {
    pub pane: SidePane,
    pub tab: usize,
    pub list: ListModel,
    history: ListModel,
    scroll: ScrollHandle,
    fields: Vec<Child<TextField>>,
    values: Vec<String>,
    error: Option<usize>,
    pub drafts: BTreeMap<usize, String>,
}

impl Inspector {
    pub fn new(cx: &mut Cx<Workspace>) -> Self {
        let fields = FIELDS
            .iter()
            .enumerate()
            .map(|(i, &(_, label))| {
                let field = cx.new_view(|_| TextField::new().name(label).max_len(128).no_controls().keeps_enter());
                cx.subscribe(&field, move |v, event: &TextFieldEvent, cx| match event {
                    TextFieldEvent::Entered => {
                        v.apply_field(i, cx);
                    }
                    TextFieldEvent::Changed => {
                        let panel = &mut v.inspector;
                        let text = panel.fields[i].read(cx).text().to_owned();
                        if text == panel.values[i] {
                            panel.drafts.remove(&i);
                        } else {
                            panel.drafts.insert(i, text);
                        }
                        if panel.error == Some(i) {
                            panel.error = None;
                        }
                        cx.invalidate();
                    }
                    _ => {}
                });
                field
            })
            .collect();
        Self {
            pane: SidePane::new(264., 236.).first(Front::Rest),
            tab: 0,
            list: ListModel::new(false),
            history: ListModel::new(false),
            scroll: ScrollHandle::new(),
            fields,
            values: vec!["\0".into(); FIELDS.len()],
            error: None,
            drafts: BTreeMap::new(),
        }
    }
    pub fn show(&mut self, tab: usize) {
        if tab >= PANELS.len() {
            return;
        }
        if self.tab != tab {
            self.scroll = ScrollHandle::new();
            self.list = ListModel::new(false);
            self.error = None;
            self.tab = tab;
        }
        self.pane.show_pane();
    }
    pub fn layout(&self) -> Value {
        json!([self.pane.width(), self.pane.collapsed(), self.tab])
    }
    pub fn restore(&mut self, layout: &Value) {
        let width = layout[0].as_f64().map(|n| n.clamp(236., 1600.) as f32);
        self.pane = SidePane::new(264., 236.).first(Front::Rest).restored(width, layout[1].as_bool().unwrap_or(false));
        self.tab = layout[2].as_u64().map(|i| i as usize).filter(|&i| i < PANELS.len()).unwrap_or_default();
    }
    pub fn restore_drafts(&mut self, state: &Value, legacy: bool) {
        self.drafts = serde_json::from_value(state.clone()).unwrap_or_default();
        self.drafts.retain(|&i, text| i < FIELDS.len() && valid_label(text));
        // Earlier page and layer sections shared one Name field.
        if legacy
            && self.tab == 2
            && let Some(value) = self.drafts.remove(&10)
        {
            self.drafts.insert(13, value);
        }
        if !self.drafts.is_empty() {
            self.pane.show_pane();
        }
    }

    pub fn focused(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        self.fields.iter().find(|f| f.is_focused(cx))
    }
    fn set(&mut self, i: usize, value: String, cx: &mut Cx<Workspace>) {
        if self.values[i] == value {
            return;
        }
        let field = &self.fields[i];
        let shown = self.drafts.get(&i).unwrap_or(&value).clone();
        field.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_text(shown, cx);
        });
        self.values[i] = value;
        if self.error == Some(i) {
            self.error = None;
        }
    }
    fn field(&self, i: usize, cx: &WindowCx, divider: f32) -> Element {
        let field = TextControl::new(cx, &self.fields[i]).label(FIELDS[i].1).divider(divider).error(self.error == Some(i)).into_element();
        if self.error != Some(i) && !self.fields[i].is_focused(cx) {
            return field;
        }
        // The pane can shrink to a single row when an error appears.
        // Reveal the field in content coordinates after the new layout.
        let scroll = self.scroll.clone();
        field.on_layout_bounds_changed(move |bounds, cx| {
            let top = bounds.top() - scroll.bounds().top();
            scroll.reveal(cx, top, top + bounds.size.height);
        })
    }
}

fn rgb(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}
pub fn parse_rgb(s: &str) -> Option<[u8; 3]> {
    let s = s.trim_start_matches('#');
    if s.len() != 6 || !s.is_ascii() {
        return None;
    }
    Some([u8::from_str_radix(&s[0..2], 16).ok()?, u8::from_str_radix(&s[2..4], 16).ok()?, u8::from_str_radix(&s[4..6], 16).ok()?])
}

fn row() -> Element {
    div().w_full().flex().flex_wrap().items_center().gap(px(m::TIGHT)).flex_shrink_0()
}
fn section() -> Element {
    div().w_full().flex().flex_col().gap(px(m::TIGHT)).flex_shrink_0()
}
fn button(cx: &Cx<Workspace>, label: &'static str, id: &'static str, enabled: bool) -> Button {
    Button::new(label).small().enabled(enabled).on_click(cx.listener(move |v, _, cx| {
        v.action(id, cx);
    }))
}
fn check(cx: &Cx<Workspace>, label: &'static str, id: &'static str, on: bool) -> CheckBox {
    CheckBox::new(label, on).on_toggle(cx.listener(move |v, _, cx| {
        v.action(id, cx);
    }))
}

pub fn page_name(index: usize, board: &Board) -> String {
    if board.name.is_empty() { format!("{} {}", words::tr("Page"), index + 1) } else { board.name.clone() }
}

fn layer_name(index: usize, layer: &Layer) -> String {
    if layer.name.is_empty() { format!("{} {}", words::tr("Layer"), index + 1) } else { layer.name.clone() }
}

impl Workspace {
    pub fn cancel_fields(&mut self, cx: &mut Cx<Self>) {
        for i in std::mem::take(&mut self.inspector.drafts).into_keys() {
            self.inspector.values[i] = "\0".to_owned();
        }
        self.inspector.error = None;
        self.focus.focus(cx);
        cx.invalidate();
    }
    pub fn apply_fields(&mut self, cx: &mut Cx<Self>) -> bool {
        let keys: Vec<_> = self.inspector.drafts.keys().copied().collect();
        keys.into_iter().all(|i| self.apply_field(i, cx))
    }
    fn apply_field(&mut self, i: usize, cx: &mut Cx<Self>) -> bool {
        if self.pending.busy() || self.editing.is_some() || self.inspector.fields[i].read(cx).is_composing() {
            return false;
        }
        let text = self.inspector.drafts.get(&i).map(String::as_str).unwrap_or_else(|| self.inspector.fields[i].read(cx).text()).trim().to_owned();
        let key = FIELDS[i].0;
        let number = text.trim_end_matches(['°', '%']).replace(',', ".").parse::<f32>().ok().filter(|v| v.is_finite() && v.abs() <= LIMIT * 2.);
        let ok = match key {
            "layer-name" if valid_label(&text) => {
                self.editor.edit("Rename Layer", |p| {
                    let i = p.layer;
                    p.revise().layers[i].name = text;
                });
                true
            }
            "page-name" if valid_label(&text) => {
                self.editor.edit("Rename Page", |p| p.revise().name = text);
                true
            }
            "page-width" | "page-height" => number.is_some_and(|n| {
                (48. ..=LIMIT).contains(&n) && {
                    self.editor.edit("Resize Page", |p| {
                        let board = p.revise();
                        if key == "page-width" {
                            board.width = n;
                        } else {
                            board.height = n;
                        }
                        let size = board.size();
                        board.guides.retain(|g| g.at <= size.axis(g.horizontal));
                    });
                    true
                }
            }),
            "stroke" | "fill" | "gradient" if parse_rgb(&text).is_some() || (key != "stroke" && text.is_empty()) => {
                let c = parse_rgb(&text);
                let set = |ink: &mut super::Ink| match key {
                    "stroke" => ink.stroke_rgb = c,
                    "fill" => {
                        ink.fill_rgb = c;
                        ink.filled = c.is_some();
                    }
                    _ => {
                        ink.gradient = c;
                        ink.filled |= c.is_some();
                    }
                };
                set(&mut self.default_ink);
                self.editor.change("Color", |o| set(&mut o.ink));
                true
            }
            "opacity" => number.is_some_and(|n| {
                (0. ..=100.).contains(&n) && {
                    self.default_ink.opacity = n.round() as u8;
                    self.editor.change("Opacity", |o| o.ink.opacity = n.round() as u8);
                    true
                }
            }),
            "family" if valid_label(&text) => {
                self.editor.change("Text Style", |o| {
                    o.text.family = text.clone();
                    o.text.mono = text.eq_ignore_ascii_case(style::MONO_FONT);
                });
                true
            }
            "weight" => text.parse::<u16>().is_ok_and(|weight| {
                (1..=1000).contains(&weight) && {
                    self.editor.change("Text Style", |o| o.text.set_weight(weight));
                    true
                }
            }),
            "size" => number.is_some_and(|n| {
                (1. ..=1024.).contains(&n) && {
                    self.editor.change("Text Size", |o| o.text.size = n.round() as u16);
                    true
                }
            }),
            _ => number.is_some_and(|n| self.editor.property(key, n) || text == self.inspector.values[i]),
        };
        self.inspector.error = (!ok).then_some(i);
        if ok {
            self.inspector.drafts.remove(&i);
            self.inspector.values[i] = "\0".into();
            self.focus.focus(cx);
        } else {
            self.inspector.pane.show_pane();
            self.inspector.fields[i].focus(cx);
        }
        cx.invalidate();
        ok
    }

    fn color_field(&self, i: usize, divider: f32, cx: &Cx<Self>) -> Element {
        let current = self.inspector.drafts.get(&i).unwrap_or(&self.inspector.values[i]);
        let color = parse_rgb(current);
        let name = FIELDS[i].1;
        let well = control(format!("draw-swatch-{i}"), m::CONTROL_HEIGHT, m::CONTROL_HEIGHT, move |g, b, state| {
            let p = theme::palette();
            let rect = style::inset(g, b, 1.);
            let [r, gc, b] = color.unwrap_or([255; 3]);
            style::paint_swatch(g, rect, style::c([r, gc, b, 255]), &p);
            if color.is_none() {
                let line = style::inset(g, rect, 3.);
                g.paint_segment(line.bottom_left(), line.top_right(), px(1.5), false, style::c(p.panel_text));
            }
            if state.hovered || state.pressed {
                style::frame_rect(g, rect, style::c(p.keyboard_navigation));
            }
        })
        .look((i, color))
        .agent("Button", name, None)
        .tip(name)
        .on_click(cx.listener(move |_v, e: &olo_kit::ClickEvent, cx| {
            let mut options = Menu::new(name);
            if i != 5 {
                options = options.item("None", "none").checked(color.is_none()).separator();
            }
            for (label, rgb_value) in COLORS {
                let [r, g, b] = rgb_value;
                options = options.item(label, rgb(rgb_value)).checked(color == Some(rgb_value)).swatch(style::c([r, g, b, 255]));
            }
            let assign = cx.listener(move |v, choice: &str, cx| {
                let value = if choice == "none" { String::new() } else { choice.to_owned() };
                v.inspector.drafts.insert(i, value);
                v.apply_field(i, cx);
            });
            menu::context_menu(cx, options, e.position(), assign);
        }));
        div().w_full().flex().items_center().gap(px(m::TIGHT)).flex_shrink_0().child(div().flex_1().min_w_0().child(self.inspector.field(i, cx, divider))).child(well)
    }
    fn geometry(&mut self, cx: &mut Cx<Self>, divider: f32) -> Element {
        let page = &self.editor.page;
        if let Some(frame) = page.property_frame() {
            let name = if let Some(o) = page.single() { o.kind.name().into() } else { format!("{} · {}", words::tr("Selection"), page.selection.len()) };
            let angle = page.angle();
            for (i, n) in [frame.0.x, frame.0.y, frame.size().x, frame.size().y, angle].into_iter().enumerate() {
                self.inspector.set(i, format!("{}", (n * 100.).round() / 100.), cx);
            }
            let mut geometry = section().child(heading(name));
            for i in 0..=4 {
                geometry = geometry.child(self.inspector.field(i, cx, divider));
            }
            geometry
        } else {
            let title = section().child(heading("New Shapes"));
            if page.drawing.objects.is_empty() { title } else { title.child(StringView::new(self.hint()).wrap(true).dim(true)) }
        }
    }

    fn colors(&mut self, cx: &mut Cx<Self>, divider: f32) -> Element {
        let ink = self.ink();
        self.inspector.set(5, rgb(ink.stroke()), cx);
        self.inspector.set(6, ink.fill().map(rgb).unwrap_or_default(), cx);
        self.inspector.set(7, ink.gradient.map(rgb).unwrap_or_default(), cx);
        self.inspector.set(8, ink.opacity.to_string(), cx);
        let mut paint = section().child(heading("Appearance"));
        for i in 5..=7 {
            paint = paint.child(self.color_field(i, divider, cx));
        }
        paint.child(self.inspector.field(8, cx, divider))
    }

    fn effects(&self, cx: &Cx<Self>, divider: f32) -> Element {
        let ink = self.ink();
        let widths = [0, 1, 2, 3, 5, 8, 12, 16, 24];
        let mut choices: Vec<_> = widths.iter().map(|n| format!("{n} pt").into()).collect();
        let selected = widths.iter().position(|&n| n == ink.width).unwrap_or_else(|| {
            choices.push(format!("{} pt", ink.width).into());
            choices.len() - 1
        });
        let divider = divider.max(TextControl::label_room("Line Width"));
        let paint = section().child(MenuField::new("draw-width", choices, selected).label("Line Width").divider(divider).on_change(cx.listener(move |v, index: &usize, cx| {
            if let Some(n) = widths.get(*index) {
                v.action(&format!("stroke:{n}"), cx);
            }
        })));
        // Line up the Shadow checkbox with the field unless Dashed needs more room.
        let gap = (divider - olo_kit::widgets::check_box_width("Dashed")).max(m::SPACING);
        paint.child(row().gap_x(px(gap)).child(check(cx, "Dashed", "dashed", ink.dashed)).child(check(cx, "Shadow", "shadow", ink.shadow)))
    }

    fn type_controls(&mut self, cx: &mut Cx<Self>, divider: f32) -> Option<Element> {
        let page = &self.editor.page;
        let obj = page.selected()?;
        self.inspector.set(9, obj.nominal().to_string(), cx);
        let t = &obj.text;
        self.inspector.set(14, t.family().to_owned(), cx);
        self.inspector.set(15, t.weight().to_string(), cx);
        Some(
            section()
                .child(heading("Text"))
                .child(self.inspector.field(14, cx, divider))
                .child(self.inspector.field(9, cx, divider))
                .child(self.inspector.field(15, cx, divider))
                .child(MenuField::new("draw-align", vec!["Left".into(), "Center".into(), "Right".into()], (t.align + 1) as usize).label("Alignment").divider(divider).on_change(cx.listener(
                    |v, i: &usize, cx| {
                        v.action(["text-left", "text-center", "text-right"][*i], cx);
                    },
                )))
                .child(row().child(check(cx, "Bold", "bold", t.bold)).child(check(cx, "Italic", "italic", t.italic)))
                .child(check(cx, "Monospace", "mono", t.mono))
                .child(row().child(button(cx, "Edit Label…", "label", page.single().is_some()))),
        )
    }

    pub fn page_picker(&self, cx: &Cx<Self>, width: f32) -> MenuField {
        let d = &self.editor.page.drawing;
        let pages = d.pages.iter().enumerate().map(|(i, p)| page_name(i, p).into()).collect();
        MenuField::new("draw-pages", pages, d.active).name("Page").width(width).on_change(cx.listener(|v, i: &usize, cx| {
            v.action(&format!("page:{i}"), cx);
        }))
    }

    fn artboard_size(&mut self, cx: &mut Cx<Self>, width: f32) -> Element {
        let d = &self.editor.page.drawing;
        self.inspector.set(13, d.name.clone(), cx);
        self.inspector.set(11, d.width.to_string(), cx);
        self.inspector.set(12, d.height.to_string(), cx);
        let room = (11..=13).map(|i| TextControl::label_room(FIELDS[i].1)).fold(0_f32, f32::max);
        let mut result = section().child(heading("Artboard")).child(self.page_picker(cx, width));
        for i in [13, 11, 12] {
            result = result.child(self.inspector.field(i, cx, room));
        }
        result
    }

    fn artboard_order(&self, cx: &Cx<Self>) -> Element {
        let d = &self.editor.page.drawing;
        let available = d.pages.len() < MAX_BOARDS;
        let column = |a, b| Button::new(a).small().natural_width().max(Button::new(b).small().natural_width());
        let left = column("Add Page", "Move Left");
        let right = column("Duplicate", "Move Right");
        section()
            .child(row().child(button(cx, "Add Page", "page-add", available).min_width(left)).child(button(cx, "Duplicate", "page-copy", available).min_width(right)))
            .child(row().child(button(cx, "Move Left", "page-prev", d.active > 0).min_width(left)).child(button(cx, "Move Right", "page-next", d.active + 1 < d.pages.len()).min_width(right)))
            .child(row().child(button(cx, "Delete Page", "page-delete", d.pages.len() > 1)))
    }

    fn artboard_guides(&self, cx: &Cx<Self>) -> Element {
        let d = &self.editor.page.drawing;
        section().child(check(cx, "Show rulers", "rulers", self.rulers)).child(row().child(button(cx, "Place Guide", "tool:guides", true)).child(button(
            cx,
            "Clear Guides",
            "clear-guides",
            !d.guides.is_empty(),
        )))
    }

    fn layers(&mut self, cx: &mut Cx<Self>, width: f32) -> Element {
        let d = &self.editor.page.drawing;
        let i = self.editor.page.layer;
        let layer = &d.layers[i];
        self.inspector.set(10, layer.name.clone(), cx);
        let layers = d.layers.iter().enumerate().map(|(i, l)| layer_name(i, l).into()).collect();
        section()
            .child(MenuField::new("draw-layers", layers, i).name("Layer").width(width).on_change(cx.listener(|v, i: &usize, cx| {
                v.action(&format!("layer:{i}"), cx);
            })))
            .child(self.inspector.field(10, cx, 0.))
            .child(row().child(check(cx, "Visible", "layer-visible", !layer.hidden)).child(check(cx, "Locked", "layer-lock", layer.locked)))
    }

    fn layer_order(&self, cx: &Cx<Self>) -> Element {
        let page = &self.editor.page;
        let d = &page.drawing;
        let i = page.layer;
        let layer = &d.layers[i];
        section()
            .child(row().child(button(cx, "Add Layer", "layer-add", d.layers.len() < MAX_LAYERS)).child(button(cx, "Delete Layer", "layer-delete", d.layers.len() > 1 && !layer.locked)))
            .child(row().child(button(cx, "Raise", "layer-up", i + 1 < d.layers.len())).child(button(cx, "Lower", "layer-down", i > 0)))
            .child(row().child(button(cx, "Move Selection Here", "layer-move", !page.selection.is_empty() && page.can_add())))
    }

    fn objects(&mut self, cx: &mut Cx<Self>, width: f32) -> Element {
        let page = &self.editor.page;
        let d = &page.drawing;
        let i = page.layer;
        let layer = &d.layers[i];
        let labels: Vec<_> = d
            .objects
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, obj)| obj.layer == i)
            .map(|(idx, o)| {
                let group = o.groups.last().map_or_else(String::new, |g| format!("{} {g}   ", words::tr("Group")));
                let name = if o.label.is_empty() { o.kind.name() } else { &o.label };
                let state = if o.hidden {
                    words::tr("Hidden")
                } else if o.locked {
                    words::tr("Locked")
                } else {
                    ""
                };
                (idx, format!("{group}{name}  {state}"))
            })
            .collect();
        let model = &self.inspector.list;
        if let Some(row) = labels.iter().position(|(id, _)| Some(*id) == page.primary()) {
            model.select_row(row);
        }
        let selected = model.selected_row().and_then(|row| labels.get(row)).map(|(i, _)| *i);
        let ids: Vec<_> = labels.iter().map(|(i, _)| *i).collect();
        let list = ColumnListView::new(cx, "draw-stack", model, vec![Column::new("Objects", width).no_sort()], labels.len(), move |_, c, g| c.text(g, labels[c.row].1.clone()))
            .no_header()
            .empty_text("No objects on this layer")
            .on_select(cx.listener(move |v, _, cx| {
                if let Some(&i) = v.inspector.list.selected_row().and_then(|row| ids.get(row)) {
                    if !v.apply_fields(cx) {
                        return;
                    }
                    v.editor.page.selection.clear();
                    v.editor.page.pick(i, false);
                    cx.invalidate();
                }
            }));
        let mut result = section().child(heading("Objects")).child(div().h(px(166.)).w_full().flex_shrink_0().child(list));
        if let Some(idx) = selected {
            let obj = &d.objects[idx];
            let toggle = |label: &'static str, prop: &'static str, on: bool| {
                CheckBox::new(label, on).enabled(!layer.locked).on_toggle(cx.listener(move |v, _, cx| {
                    v.action(&format!("{prop}:{idx}"), cx);
                }))
            };
            result = result.child(row().child(toggle("Show Object", "show-object", !obj.hidden)).child(toggle("Lock Object", "lock-object", obj.locked)));
        }
        result
    }

    fn history(&self, cx: &Cx<Self>) -> Element {
        let (at, names) = self.editor.history();
        self.inspector.history.select_row(at);
        let list = ColumnListView::new(cx, "draw-history", &self.inspector.history, vec![Column::new("History", 160.).no_sort()], names.len() + 1, move |_, c, g| {
            let label = if c.row == 0 { "Start" } else { names[c.row - 1] };
            c.text(g, words::tr(label));
        })
        .no_header()
        .on_select(cx.listener(|v, _, cx| {
            if let Some(i) = v.inspector.history.selected_row() {
                v.action(&format!("history:{i}"), cx);
            }
        }));
        div().flex_1().min_h_0().w_full().child(list)
    }

    fn inspector_control(&mut self, part: &Part, cx: &mut Cx<Self>, width: f32, divider: f32) -> Option<Element> {
        Some(match part.kind.as_str() {
            "VectorGeometry" => self.geometry(cx, divider),
            "VectorColors" => self.colors(cx, divider),
            "VectorEffects" => self.effects(cx, divider),
            "VectorType" => return self.type_controls(cx, divider),
            "VectorLayers" => self.layers(cx, width),
            "VectorLayerOrder" => self.layer_order(cx),
            "VectorObjects" => self.objects(cx, width),
            "ArtboardSize" => self.artboard_size(cx, width),
            "ArtboardOrder" => self.artboard_order(cx),
            "ArtboardGuides" => self.artboard_guides(cx),
            "VectorHistory" => div().h(px(166.)).flex().flex_col().child(self.history(cx)),
            "VectorSymbols" => return library::symbols(cx, part.string("collection"), width, self.editor.page.can_add()),
            "VectorTemplate" => return library::template(cx, part.string("preset"), width, self.editor.page.drawing.pages.len() < MAX_BOARDS),
            _ => return None,
        })
    }

    fn panel(&mut self, inspector: &Part, cx: &mut Cx<Self>, width: f32, trailing: bool) -> Element {
        let choices: Vec<_> = panels(inspector).collect();
        if choices.is_empty() {
            return div();
        }
        let selected = choices.iter().position(|(i, _)| *i == self.inspector.tab).unwrap_or(0);
        let (tab, section) = choices[selected];
        if self.inspector.tab != tab {
            self.inspector.show(tab);
        }
        let indexes: Vec<_> = choices.iter().map(|(id, _)| *id).collect();
        let titles = indexes.iter().map(|i| PANELS[*i].into()).collect();
        let mut top = row().child(div().flex_1().min_w_0().child(MenuField::new("draw-inspector", titles, selected).name("Inspector").on_change(cx.listener(move |v, i: &usize, cx| {
            if let Some(&tab) = indexes.get(*i)
                && v.apply_fields(cx)
            {
                v.inspector.show(tab);
            }
            cx.invalidate();
        }))));
        if self.inspector.pane.alone() {
            top = top.child(button(cx, "Back", "inspector", true));
        }
        let panel = div().flex().flex_col().h_full().min_h_0().w(px(width)).flex_shrink_0().gap(px(m::SPACING)).child(top);
        let panel = if trailing { panel.pl(px(m::SPACING)) } else { panel.pr(px(m::SPACING)) };
        if parts(section).count() == 1 && parts(section).next().is_some_and(|p| p.kind == "VectorHistory") {
            return panel.child(self.history(cx));
        }
        let inner = width - m::SPACING * 2. - olo_kit::widgets::SCROLL_BAR;
        let divider = (2..10).chain(14..16).map(|i| TextControl::label_room(FIELDS[i].1)).fold(0_f32, f32::max);
        let mut content = div().flex().flex_col().gap(px(m::TIGHT)).w_full().flex_shrink_0().pr(px(m::TIGHT));
        let mut first = true;
        for child in parts(section) {
            let element = child.render(&mut |p| self.inspector_control(p, cx, inner, divider));
            if let Some(mut control) = element {
                let heading = matches!(child.kind.as_str(), "VectorGeometry" | "VectorColors" | "VectorType" | "VectorObjects" | "ArtboardSize" | "VectorSymbols");
                if heading && !first {
                    control = control.mt(px(m::SPACING));
                }
                content = content.child(control);
                first = false;
            }
        }
        // Keep the reason above the scroll view so a short pane shows
        // the correction even when the next field is off screen.
        let panel = if let Some(i) = self.inspector.error {
            let why = if i == 15 {
                "Enter a font weight from 1 to 1000."
            } else if matches!(i, 11 | 12) {
                "Enter a page size from 48 to 16384 pt."
            } else {
                "Check the number or enter a color as #RRGGBB."
            };
            panel.child(olo_kit::widgets::inline_error(why))
        } else {
            panel
        };
        let view = ScrollView::new(&self.inspector.scroll).border(false).auto_hide(true).child(content);
        panel.child(div().flex_1().min_h_0().w_full().child(view))
    }

    pub fn work_area(&mut self, desk: &Part, cx: &mut Cx<Self>) -> Element {
        let width = f32::from(self.room.width);
        let inspector = desk.find("VectorInspector").filter(|panel| panels(panel).next().is_some());
        let trailing = parts(desk).take_while(|p| p.kind != "VectorInspector").any(|p| p.kind == "VectorPage");
        let pane = self.inspector.pane.clone().trailing(trailing);
        let panes = if inspector.is_some() { pane.panes(width, 400.) } else { Panes::Rest };
        let mut area = div().relative().flex().w_full().flex_1().min_h_0().overflow_hidden();
        if let Some(panel) = inspector {
            if panes == Panes::Pane {
                return area.child(self.panel(panel, cx, width, false));
            }
            if !trailing && let Panes::Both(w) = panes {
                area = area.child(self.panel(panel, cx, w, false));
            }
        }
        let room = f32::from(self.room.height) - m::TOOLBAR_HEIGHT - m::CONTROL_HEIGHT - m::SPACING;
        for child in parts(desk) {
            let item = child.render(&mut |p| match p.kind.as_str() {
                "VectorPalette" if width - panes.width() >= 394. => self.tool_strip(p, cx, room),
                "VectorPage" => Some(self.page_view(cx)),
                _ => None,
            });
            if let Some(item) = item {
                area = area.child(item);
            }
        }
        if let Some(panel) = inspector
            && !pane.alone()
        {
            if trailing && let Panes::Both(w) = panes {
                area = area.child(self.panel(panel, cx, w, true));
            }
            area = area.child(side_divider_within(&pane, panes.width(), "Inspector", cx.listener(|_, _, cx| cx.invalidate())));
        }
        area
    }

    pub fn panel_action(&mut self, id: &str, cx: &mut Cx<Self>) -> bool {
        let page = &mut self.editor.page;
        let d = &page.drawing;
        let layer = page.layer;
        let n = d.layers.len();
        let active = d.active;
        let pages = d.pages.len();
        let index = |prefix: &str| id.strip_prefix(prefix).and_then(|s| s.parse::<usize>().ok());
        match id {
            "inspector" => {
                self.inspector.pane.toggle();
            }
            "rulers" => {
                self.rulers = !self.rulers;
            }
            "clear-guides" => {
                self.editor.edit("Clear Guides", |p| p.revise().guides.clear());
            }
            _ if let Some(tab) = index("panel:") => self.inspector.show(tab),
            _ if let Some(at) = index("history:") => self.editor.jump(at),
            _ if let Some(i) = index("page:")
                && i < pages =>
            {
                page.set_page(i);
                self.scroll = ScrollHandle::new();
            }
            "page-add" | "page-copy" if pages < MAX_BOARDS => {
                self.editor.edit("Add Page", |p| {
                    let new = if id == "page-copy" { p.drawing.pages[active].clone() } else { Arc::new(Board { width: p.drawing.width, height: p.drawing.height, ..Board::default() }) };
                    p.revise().pages.insert(active + 1, new);
                    p.set_page(active + 1);
                });
            }
            "page-delete" if pages > 1 => {
                self.editor.edit("Delete Page", |p| {
                    p.revise().pages.remove(active);
                    p.set_page(active.min(pages - 2));
                });
            }
            "page-prev" | "page-next" => {
                let target = if id == "page-prev" { active.saturating_sub(1) } else { (active + 1).min(pages - 1) };
                self.editor.edit("Move Page", |p| {
                    p.revise().pages.swap(active, target);
                    p.revise().active = target;
                });
            }
            _ if let Some(i) = index("layer:")
                && i < n =>
            {
                page.layer = i;
                self.inspector.list = ListModel::new(false);
            }
            "layer-add" if n < MAX_LAYERS => {
                self.editor.edit("Add Layer", |p| {
                    p.revise().layers.push(Layer::default());
                    p.layer = n;
                });
                self.inspector.list = ListModel::new(false);
            }
            "layer-delete" if n > 1 && !d.layers[layer].locked => {
                self.editor.edit("Delete Layer", |p| {
                    let order: Vec<_> = (0..p.drawing.objects.len()).filter(|&i| p.drawing.objects[i].layer != layer).collect();
                    p.apply_order(&order);
                    for o in &mut p.revise().objects {
                        if o.layer > layer {
                            o.layer -= 1;
                        }
                    }
                    p.revise().layers.remove(layer);
                    p.layer = layer.min(n - 2);
                });
            }
            "layer-up" | "layer-down" => {
                let target = if id == "layer-up" { (layer + 1).min(n - 1) } else { layer.saturating_sub(1) };
                self.editor.edit("Move Layer", |p| {
                    p.revise().layers.swap(layer, target);
                    for o in &mut p.revise().objects {
                        if o.layer == layer {
                            o.layer = target;
                        } else if o.layer == target {
                            o.layer = layer;
                        }
                    }
                    p.sort_layers();
                    p.layer = target;
                });
            }
            "layer-move" if page.can_add() => {
                self.editor.edit("Move to Layer", |p| {
                    for i in p.selection.clone() {
                        p.revise().objects[i].layer = layer;
                    }
                    p.sort_layers();
                });
            }
            "layer-visible" | "layer-lock" => {
                self.editor.edit("Change Layer", |p| {
                    let l = &mut p.revise().layers[layer];
                    if id == "layer-visible" {
                        l.hidden = !l.hidden;
                    } else {
                        l.locked = !l.locked;
                    }
                    p.selection.retain(|&i| p.drawing.editable(i));
                });
            }
            _ if let Some(i) = index("show-object:").or_else(|| index("lock-object:"))
                && i < d.objects.len()
                && !d.layers[d.objects[i].layer].locked =>
            {
                self.editor.edit("Change Object", |p| {
                    let obj = &mut p.revise().objects[i];
                    if id.starts_with("show") {
                        obj.hidden = !obj.hidden;
                    } else {
                        obj.locked = !obj.locked;
                    }
                    p.selection.retain(|&i| p.drawing.editable(i));
                });
            }
            _ if let Some(i) = index("symbol:") => {
                self.add_symbol(i, cx);
            }
            _ if let Some(i) = index("template:") => {
                self.add_template(i, cx);
            }
            _ => return false,
        }
        true
    }
}
