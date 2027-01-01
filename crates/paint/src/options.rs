//! Dimension and lettering fields live in the window so a draft can
//! travel with its painting during an in-place upgrade.

use olo_kit::{
    Child, Cx, Element, IntoElement as _, ParentElement as _, Styled as _, WindowCx, div, metrics as m, px,
    widgets::{Button, CheckBox, MenuField, PasteAsked, Slider, TextControl, TextField, TextFieldEvent, heading, text_field},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(super) const LONG_TEXT: &str = "This text is too long for one layer. Split it into shorter sections.";

use super::{
    Document, Filter, Lettering, Workspace,
    bitmap::{MAX_SLOTS, SIDE, TOO_LARGE},
    files::After,
    transform::Transform,
};

#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Page {
    #[default]
    Layers,
    Brush,
    Color,
    Effects,
    History,
    Navigator,
}
impl Page {
    pub fn from_section(name: &str) -> Option<Self> {
        match name {
            "layers" => Some(Self::Layers),
            "brush" => Some(Self::Brush),
            "color" => Some(Self::Color),
            "effects" => Some(Self::Effects),
            "history" => Some(Self::History),
            "navigator" => Some(Self::Navigator),
            _ => None,
        }
    }

    pub fn title(self) -> &'static str {
        Self::ALL.iter().find(|(kind, _)| *kind == self).unwrap().1
    }

    pub const ALL: [(Self, &'static str); 6] =
        [(Self::Layers, "Layers"), (Self::Brush, "Tool Options"), (Self::Color, "Color"), (Self::Effects, "Adjustments"), (Self::History, "History"), (Self::Navigator, "Navigator")];
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum SizeKind {
    New,
    Image,
    Canvas,
    Selection,
}

pub enum Form {
    Size { kind: SizeKind, width: Child<TextField>, height: Child<TextField> },
    Text { field: Child<TextField>, size: Child<TextField>, fonts: Vec<String>, text: Lettering, new: bool, scroll: olo_kit::ScrollHandle },
}

impl Form {
    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        match self {
            Self::Size { kind, width, height } => json!({"kind":kind,"width":width.read(cx).text(),"height":height.read(cx).text()}),
            Self::Text { field, size, text, new, .. } => {
                let mut run = text.clone();
                run.text = field.read(cx).text().to_owned();
                run.size = size.read(cx).text().parse().unwrap_or(run.size);
                json!({"text":run,"new":new,"size":size.read(cx).text()})
            }
        }
    }
}

fn entry(name: &'static str, initial: String, max: usize, cx: &mut Cx<Workspace>) -> Child<TextField> {
    let field = text_field(cx, |f| f.keeps_enter().no_controls().name(name).max_len(max).with_text(initial));
    cx.subscribe(&field, |v, event: &TextFieldEvent, cx| match event {
        TextFieldEvent::Entered => {
            v.form_command("paint-apply", cx);
        }
        TextFieldEvent::Changed => cx.invalidate(),
        _ => {}
    });
    field
}

impl Workspace {
    pub(super) fn restore_draft(&mut self, state: &Value, cx: &mut Cx<Self>) {
        if let Some(text) = state["draft"].as_str().filter(|text| super::bitmap::Layer::valid_label(text)) {
            self.start_name(text.to_owned(), cx);
            return;
        }
        let value = &state["options"];
        if let Ok(kind) = serde_json::from_value::<SizeKind>(value["kind"].clone()) {
            self.size_form(kind, cx);
            if let Some(Form::Size { width, height, .. }) = &self.options {
                for (key, field) in [("width", width), ("height", height)] {
                    if let Some(n) = value[key].as_str().filter(|s| s.len() <= 4 && s.bytes().all(|b| b.is_ascii_digit())) {
                        field.update(cx, |f, cx| f.set_text(n.to_owned(), cx));
                    }
                }
            }
        } else if let Ok(text) = serde_json::from_value::<Lettering>(value["text"].clone())
            && text.text.len() <= 4 * Lettering::MAX_BYTES
            && text.text.chars().count() <= Lettering::MAX_BYTES
            && text.family.len() <= 256
            && text.inverse().is_some()
        {
            let new = value["new"].as_bool().unwrap_or(true);
            // Keep the actual draft while the font list loads. A second
            // handoff or cancelling the font lookup must keep it too.
            self.text_form(Vec::new(), text.clone(), new, cx);
            if let Some(Form::Text { size, .. }) = &self.options
                && let Some(raw) = value["size"].as_str().filter(|s| s.chars().count() <= 3 && !s.chars().any(char::is_control))
            {
                size.update(cx, |field, cx| field.set_text(raw.to_owned(), cx));
            }
            self.work("Loading fonts…", cx, move |_| Ok(super::Outcome::Fonts(olo_font_book::text::families(), text, new)));
        }
    }

    pub(super) fn size_form(&mut self, kind: SizeKind, cx: &mut Cx<Self>) {
        let area = if kind == SizeKind::Selection { self.doc.bounds() } else { self.doc.area() };
        let width = entry("Width", area.width().to_string(), 4, cx);
        let height = entry("Height", area.height().to_string(), 4, cx);
        width.update(cx, TextField::select_all_text);
        width.focus(cx);
        self.options = Some(Form::Size { kind, width, height });
    }

    pub(super) fn text_form(&mut self, mut fonts: Vec<String>, mut text: Lettering, new: bool, cx: &mut Cx<Self>) {
        if text.family.is_empty() {
            text.family = fonts.iter().find(|f| matches!(f.as_str(), "Noto Sans" | "Inter" | "DejaVu Sans")).or_else(|| fonts.first()).cloned().unwrap_or_default();
        }
        if !fonts.contains(&text.family) {
            fonts.insert(0, text.family.clone());
        }
        if let Some(Form::Text { fonts: choices, field, .. }) = &mut self.options {
            *choices = fonts;
            field.focus(cx);
            return;
        }
        let scroll = olo_kit::ScrollHandle::new();
        // TextField counts characters. Valid ASCII layers can use the
        // full byte allowance. Retain a draft with multibyte characters
        // until Apply validates its size.
        let field = text_field(cx, |field| field.name("Text").max_len(Lettering::MAX_BYTES).multiline(true).owner_pastes().scrolled_by(&scroll).with_text(text.text.clone()));
        cx.subscribe(&field, |v, _: &PasteAsked, cx| v.paste_text(cx));
        cx.subscribe(&field, |v, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Entered if v.job.is_none() => {
                v.form_command("paint-apply", cx);
            }
            TextFieldEvent::Changed => cx.invalidate(),
            _ => {}
        });
        let size = entry("Font size", text.size.to_string(), 3, cx);
        field.update(cx, TextField::select_all_text);
        field.focus(cx);
        self.options = Some(Form::Text { field, size, fonts, text, new, scroll });
    }

    pub(super) fn form_command(&mut self, cmd: &str, cx: &mut Cx<Self>) -> bool {
        if self.job.is_some() || !matches!(cmd, "paint-apply" | "paint-cancel") {
            return false;
        }
        let Some(form) = self.options.take() else {
            return false;
        };
        if cmd == "paint-apply" {
            match &form {
                Form::Size { kind, width, height } => {
                    let w = width.read(cx).text().parse::<usize>().unwrap_or_default();
                    let h = height.read(cx).text().parse::<usize>().unwrap_or_default();
                    let planes = match kind {
                        SizeKind::Selection => 1,
                        SizeKind::New => 2,
                        _ => self.doc.planes(),
                    };
                    if !Document::fits(w, h, 1) || w.div_ceil(SIDE) * h.div_ceil(SIDE) * planes > MAX_SLOTS {
                        self.options = Some(form);
                        self.error(TOO_LARGE, cx);
                        return true;
                    }
                    match kind {
                        SizeKind::New => self.confirm(After::New(w, h), cx),
                        SizeKind::Canvas => self.transform(Transform::Canvas(w, h), false, cx),
                        _ => self.transform(Transform::Resize(w, h, self.smooth), *kind == SizeKind::Selection, cx),
                    }
                }
                Form::Text { field, size, text, new, .. } => {
                    let mut text = text.clone();
                    text.text = field.read(cx).text().to_owned();
                    text.size = size.read(cx).text().parse().unwrap_or(0);
                    if !text.valid() {
                        self.options = Some(form);
                        self.error(if Lettering::fits(&text.text) { "Enter text, a font and a size from 1 to 512 pixels." } else { LONG_TEXT }, cx);
                        return true;
                    }
                    let new = *new;
                    self.perform("Text", cx, move |doc, stop| doc.text_layer(text, new, stop));
                    // Keep the draft through cancellation, missing fonts
                    // and errors from placing a glyph outside the image.
                    self.options = Some(form);
                }
            }
        }
        self.canvas_focus.focus(cx);
        cx.invalidate();
        true
    }

    pub(super) fn form_bar(&self, form: &Form, width: f32, cx: &mut Cx<Self>) -> Element {
        let row = || div().w_full().flex().items_center().gap(px(m::TIGHT)).flex_shrink_0();
        let mut stack = div().w_full().flex().flex_col().gap(px(m::STACK)).flex_shrink_0();
        let mut end = row();
        match form {
            Form::Size { kind, width: w, height: h } => {
                let title = match kind {
                    SizeKind::New => "New Canvas",
                    SizeKind::Image => "Image Size",
                    SizeKind::Canvas => "Canvas Size",
                    SizeKind::Selection => "Resize Selection",
                };
                if width > 620. {
                    end = end.child(heading(title));
                }
                let x = div().flex_1().min_w_0().child(TextControl::new(cx, w).label("Width:"));
                let y = div().flex_1().min_w_0().child(TextControl::new(cx, h).label("Height:"));
                if width > 660. {
                    end = end.child(x).child(y);
                } else {
                    stack = stack.child(row().child(x).child(y));
                }
                if matches!(kind, SizeKind::Image | SizeKind::Selection) {
                    let modes = MenuField::new("paint-resample", vec!["Nearest neighbor".into(), "Bilinear".into()], usize::from(self.smooth))
                        .name("Resampling")
                        .width((width - 160.).clamp(90., 176.))
                        .on_change(cx.listener(|v, i: &usize, cx| {
                            v.smooth = *i == 1;
                            cx.invalidate();
                        }));
                    end = end.child(div().flex_1().min_w_0().child(modes));
                }
            }
            Form::Text { field, size, fonts, text, scroll, .. } => {
                let selected = fonts.iter().position(|f| f == &text.family).unwrap_or(0);
                let family = MenuField::new("paint-family", fonts.iter().cloned().map(Into::into).collect(), selected).name("Font family").width((width - 112.).clamp(100., 260.)).on_change(
                    cx.listener(|v, i: &usize, cx| {
                        if let Some(Form::Text { fonts, text, .. }) = &mut v.options
                            && let Some(family) = fonts.get(*i)
                        {
                            text.family = family.clone();
                            cx.invalidate();
                        }
                    }),
                );
                let size = div().w(px(74.)).child(TextControl::new(cx, size));
                let height = if self.available.height < px(196.) { 30. } else { 56. };
                let field = div().flex_1().min_w_0().h(px(height)).child(
                    olo_kit::widgets::ScrollView::new(scroll)
                        .auto_hide(true)
                        .focused(field.is_focused(cx))
                        .background(olo_kit::theme::palette().document_background)
                        .child(div().w_full().flex().flex_col().px(px(m::TIGHT)).py(px(m::TIGHT / 2.)).child(field.element())),
                );
                if width >= 574. {
                    stack = stack.child(row().child(field).child(family).child(size));
                } else {
                    stack = stack.child(row().child(field)).child(row().child(family).child(size));
                }
                for (label, on, bold) in [("Bold", text.bold, true), ("Italic", text.italic, false)] {
                    end = end.child(CheckBox::new(label, on).on_toggle(cx.listener(move |v, _, cx| {
                        if let Some(Form::Text { text, .. }) = &mut v.options {
                            if bold {
                                text.bold = !text.bold;
                            } else {
                                text.italic = !text.italic;
                            }
                            cx.invalidate();
                        }
                    })));
                }
                if width >= 470. {
                    end = end.child(Button::new("Use Color").on_click(cx.listener(|v, _, cx| {
                        if let Some(Form::Text { text, .. }) = &mut v.options {
                            let [r, g, b] = v.rgb;
                            text.ink = [r, g, b, 255];
                            cx.invalidate();
                        }
                    })));
                }
            }
        }
        stack.child(
            end.child(div().flex_1().min_w_0())
                .child(Button::new("Cancel").min_width(56.).on_click(cx.listener(|v, _, cx| {
                    v.form_command("paint-cancel", cx);
                })))
                .child(Button::new("Apply").min_width(56.).on_click(cx.listener(|v, _, cx| {
                    v.form_command("paint-apply", cx);
                }))),
        )
    }

    pub(super) fn brush_option(&self, kind: &str, width: f32, cx: &Cx<Self>) -> Option<Element> {
        let brush = self.brush;
        let (name, value, min, max) = match kind {
            "BrushHardness" => ("Hardness", brush.hardness, 0, 100),
            "BrushSpacing" => ("Spacing", brush.spacing, 1, 200),
            "BrushOpacity" => ("Opacity", brush.opacity, 1, 100),
            "BrushSmoothing" => ("Smoothing", brush.smoothing, 0, 95),
            "ColorTolerance" => ("Tolerance", brush.tolerance, 0, 255),
            "BrushPressure" => {
                return Some(
                    CheckBox::new("Tablet pressure", brush.pressure)
                        .enabled(self.ready())
                        .on_toggle(cx.listener(|v, _, cx| {
                            v.brush.pressure = !v.brush.pressure;
                            cx.invalidate();
                        }))
                        .into_element(),
                );
            }
            "CloneSource" => {
                return Some(
                    Button::new("Reset Clone Source")
                        .enabled(self.ready() && self.clone_source.is_some())
                        .on_click(cx.listener(|v, _, cx| {
                            v.clone_source = None;
                            cx.invalidate();
                        }))
                        .into_element(),
                );
            }
            _ => return None,
        };
        let suffix = if name == "Tolerance" { "" } else { "%" };
        Some(
            Slider::new(format!("paint-{name}"), f32::from(value), min as f32..=max as f32)
                .step(1.)
                .label(name)
                .width(width)
                .value_text(format!("{value}{suffix}"))
                .enabled(self.ready())
                .on_change(cx.listener(move |v, amount: &f32, cx| {
                    let amount = amount.round() as u8;
                    match name {
                        "Hardness" => v.brush.hardness = amount,
                        "Spacing" => v.brush.spacing = amount,
                        "Opacity" => v.brush.opacity = amount,
                        "Smoothing" => v.brush.smoothing = amount,
                        _ => v.brush.tolerance = amount,
                    }
                    cx.invalidate();
                }))
                .into_element(),
        )
    }

    pub(super) fn effect_option(&self, kind: &str, width: f32, cx: &Cx<Self>) -> Option<Element> {
        match kind {
            "BitmapFilter" => {
                let active = Filter::ALL.iter().position(|f| f.name() == self.effect.name()).unwrap_or_default();
                let menu = MenuField::new("paint-effect", Filter::ALL.iter().map(|f| f.name().into()).collect(), active).name("Adjustment").width(width).enabled(self.ready()).on_change(cx.listener(
                    |v, i: &usize, cx| {
                        if let Some(&effect) = Filter::ALL.get(*i) {
                            v.effect = effect;
                            cx.invalidate();
                        }
                    },
                ));
                Some(menu.into_element())
            }
            "FilterCurve" => {
                let Filter::Curve(values) = self.effect else {
                    return None;
                };
                Some(
                    olo_kit::canvas(move |g, b| {
                        let p = olo_kit::theme::palette();
                        let well = olo_kit::style::inset(g, b, 2.);
                        olo_kit::style::fill_rect(g, b, olo_kit::style::c(p.list_background));
                        olo_kit::style::sunken(g, b, &p, false);
                        let samples = Filter::Curve(values).table();
                        let at = |x: usize| olo_kit::point(well.left() + well.size.width * (x as f32 / 255.), well.bottom() - well.size.height * (f32::from(samples[x]) / 255.));
                        for i in 1..256 {
                            g.paint_segment(at(i - 1), at(i), px(1.5), false, olo_kit::style::c(p.panel_text));
                        }
                    })
                    .paint_key(olo_kit::style::key(values))
                    .w_full()
                    .h(px(96.)),
                )
            }
            "FilterSettings" => {
                let controls = self.effect.controls();
                if controls.is_empty() {
                    return None;
                }
                let mut options = div().flex().flex_col().gap(px(m::SPACING));
                for (i, (name, value, min, max)) in controls.into_iter().enumerate() {
                    options = options.child(
                        Slider::new(format!("paint-adjust-{i}"), value as f32, min as f32..=max as f32)
                            .step(1.)
                            .label(name)
                            .width(width)
                            .value_text(value.to_string())
                            .enabled(self.ready())
                            .on_change(cx.listener(move |v, value: &f32, cx| {
                                v.effect.set(i, value.round() as i16);
                                cx.invalidate();
                            })),
                    );
                }
                Some(options)
            }
            "ApplyFilter" => Some(Button::new("Apply").enabled(self.ready() && self.doc.current().editable()).on_click(cx.listener(|v, _, cx| v.apply_filter(v.effect, cx))).into_element()),
            _ => None,
        }
    }
}
