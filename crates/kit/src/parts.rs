//! A checked layout for views backed by a live model. A model supplies
//! the interactive controls and keeps their input, focus and file handles.
//! The app arranges those controls and selects the commands on each bar.

use crate::{
    Element, IntoElement as _, Menu, ParentElement as _, Styled as _, WindowCx, canvas, div, icons, metrics as m, px, style,
    widgets::{StringView, ToolBar, separator},
};
use serde_json::Value;
use std::collections::BTreeMap;

/// One evaluated component. Reuse the tree while only model data changes.
/// The caller validates the allowed parts, nesting and commands when it
/// translates the source. No handler crosses into the layout description.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Part {
    pub kind: String,
    pub key: String,
    pub props: BTreeMap<String, Value>,
    pub children: Vec<Part>,
}

impl Part {
    pub fn string(&self, key: &str) -> &str {
        self.props.get(key).and_then(Value::as_str).unwrap_or_default()
    }

    pub fn flag(&self, key: &str) -> bool {
        self.props.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn number(&self, key: &str) -> Option<f32> {
        self.props.get(key).and_then(Value::as_f64).map(|v| v.clamp(-1_000_000., 1_000_000.) as f32)
    }

    pub fn find(&self, kind: &str) -> Option<&Self> {
        if self.flag("away") || self.flag("hidden") {
            return None;
        }
        if self.kind == kind {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(kind))
    }

    /// Render the groups a model shares with other models. A missing
    /// component leaves no spacer. The model can handle a named group
    /// itself and render each of its children into a resizable pane.
    pub fn render(&self, leaf: &mut impl FnMut(&Part) -> Option<Element>) -> Option<Element> {
        if self.flag("away") || self.flag("hidden") {
            return None;
        }
        let item = match self.kind.as_str() {
            "DocumentModel" | "Column" | "Row" => {
                let row = self.kind == "Row";
                let mut group = div().flex().min_w_0().min_h_0().gap(px(self.number("gap").unwrap_or(m::TIGHT).clamp(0., m::SECTION)));
                group = if row { group.items_center() } else { group.flex_col() };
                if row && self.flag("wrap") {
                    group = group.flex_wrap();
                }
                let mut any = false;
                for part in &self.children {
                    if let Some(child) = part.render(leaf) {
                        group = group.child(child);
                        any = true;
                    }
                }
                if !any {
                    return None;
                }
                if self.kind == "DocumentModel" { group.size_full().overflow_hidden() } else { group }
            }
            "Space" => div().min_h_0().min_w_0().flex_1(),
            "Line" => separator().into_element(),
            "Text" => StringView::new(self.string("content").to_owned()).bold(self.flag("emphasis")).dim(self.flag("dim")).cut(true).into_element(),
            "Icon" => {
                let name = self.string("icon");
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
                    return None;
                }
                let key = style::key(name);
                let name = name.to_owned();
                canvas(move |g, b| {
                    icons::paint(g, b, &name);
                })
                .paint_key(key)
                .size(px(m::LABEL_ROW))
                .flex_shrink_0()
            }
            _ => leaf(self)?,
        };
        Some(if self.number("grow").is_some_and(|v| v > 0.) { item.flex_1().min_w_0().min_h_0() } else { item })
    }

    /// Add commands before any model-specific pickers. Only a real press
    /// on a tool can dispatch the corresponding enabled menu item.
    pub fn append_toolbar(&self, bar: ToolBar) -> ToolBar {
        let mut bar = bar.dynamic_commands();
        for item in &self.children {
            if item.flag("away") || item.flag("hidden") {
                continue;
            }
            bar = match item.kind.as_str() {
                "ToolButton" => {
                    let command = item.string("command").to_owned();
                    let icon = item.string("icon").to_owned();
                    if item.flag("toggle") { bar.toggle(command, icon) } else { bar.command(command, icon) }
                }
                "Space" => bar.space(),
                "Line" => bar.separator(),
                _ => continue,
            };
        }
        bar
    }

    pub fn toolbar(&self, fallback_name: &str, width: f32, menus: &[Menu], on_command: impl Fn(&str, &mut WindowCx) + 'static) -> Element {
        let name = self.string("name");
        let label = if name.is_empty() { fallback_name } else { name };
        let bar = ToolBar::new(self.key.clone(), label.to_owned(), on_command).length(width.max(0.)).rows(1);
        self.append_toolbar(bar).menus(menus).into_element()
    }
}
