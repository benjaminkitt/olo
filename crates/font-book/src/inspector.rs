//! Each inspector uses the same pane as the catalog. On a narrow tile
//! the forward arrow returns to the specimen at its previous position.

use crate::{
    Workspace,
    collections::{CLASSES, Edit, LANGUAGES, WEIGHTS},
};
use olo_kit::{
    Cx, Element, ParentElement as _, SharedString, View, div, tr,
    widgets::{Button, CheckBox, MenuField, Slider, StringView, TextControl},
    words,
};

fn heading(name: &'static str) -> Element {
    div().child(StringView::new(name).bold(true).cut(true))
}

impl Workspace {
    pub(super) fn variations(&self, cx: &Cx<Self>, mut body: Element, width: f32) -> Element {
        let Some(font) = &self.selected else {
            return body.child(StringView::new("Select a family.").wrap(true));
        };
        let draft = &self.studio.draft;
        body = body.child(StringView::new(font.family.clone()).bold(true).wrap(true));
        for axis in &font.axes {
            let tag = axis.tag.clone();
            let value = if tag == "wght" { f32::from(draft.weight) } else { draft.options.axes.get(&tag).copied().unwrap_or(axis.default) }.clamp(axis.min, axis.max);
            let step = if axis.max - axis.min < 2. {
                0.01
            } else if axis.max - axis.min < 64. {
                0.1
            } else {
                1.
            };
            let shown = if step == 1. { format!("{value:.0}") } else { format!("{value:.2}") };
            let slider = Slider::new(format!("variation-{tag}"), value, axis.min..=axis.max).label(axis.name.clone()).value_text(shown).width(width).step(step).on_change(cx.listener(
                move |v, &value: &f32, cx| {
                    v.studio.edit("Adjust Axis", Some(&tag), |d| {
                        if tag == "wght" {
                            d.weight = value.round() as u16;
                        } else {
                            d.options.axes.insert(tag.clone(), value);
                        }
                    });
                    cx.invalidate();
                },
            ));
            body = body.child(slider);
        }
        body
    }

    pub(super) fn features(&self, cx: &Cx<Self>, mut body: Element, width: f32) -> Element {
        let Some(font) = &self.selected else {
            return body;
        };
        let draft = &self.studio.draft;
        let supported = |tag: &str| font.features.iter().any(|f| f == tag);
        body = body.child(heading("OpenType")).child(CheckBox::new("Ligatures", draft.options.ligatures).enabled(supported("liga") || supported("clig")).on_toggle(cx.listener(|v, &on, cx| {
            v.studio.edit("Ligatures", None, |d| d.options.ligatures = on);
            cx.invalidate();
        })));
        for numbers in [false, true] {
            let (id, label, selected) = if numbers { ("font-numerals", "Numerals", &draft.options.numerals) } else { ("font-alternates", "Alternates", &draft.options.alternate) };
            let mut keys = vec![String::new()];
            let mut options: Vec<SharedString> = vec!["Default".into()];
            for tag in &font.features {
                let title = match (numbers, tag.as_str()) {
                    (true, "pnum") => "Proportional",
                    (true, "tnum") => "Tabular",
                    (true, "lnum") => "Lining",
                    (true, "onum") => "Oldstyle",
                    (false, "salt") => "Stylistic alternates",
                    (false, "dlig") => "Discretionary ligatures",
                    (false, t) if t.starts_with("ss") || t.starts_with("cv") => t,
                    _ => continue,
                };
                keys.push(tag.clone());
                options.push(title.to_string().into());
            }
            let index = keys.iter().position(|k| k == selected).unwrap_or(0);
            let menu = MenuField::new(id, options, index).name(label).width(width).enabled(keys.len() > 1).on_change(cx.listener(move |v, &i: &usize, cx| {
                if let Some(tag) = keys.get(i) {
                    v.studio.edit(label, None, |d| {
                        if numbers {
                            d.options.numerals = tag.clone();
                        } else {
                            d.options.alternate = tag.clone();
                        }
                    });
                    cx.invalidate();
                }
            }));
            body = body.child(StringView::new(label).dim(true)).child(menu);
        }
        body.child(Button::new("Reset Typography").max_width(width).on_click(cx.listener(|v, _, cx| {
            v.command("font-reset", cx);
        })))
    }

    pub(super) fn favorite(&self, cx: &Cx<Self>, body: Element) -> Element {
        let Some(font) = &self.selected else {
            return body.child(StringView::new("Select a family.").wrap(true));
        };
        let enabled = !self.groups_busy;
        body.child(StringView::new(font.family.clone()).wrap(true).bold(true))
            .child(CheckBox::new("Favorite", self.groups.favorites.contains(&font.family)).enabled(enabled).on_toggle(cx.listener(|v, &on, cx| v.update_groups(Some(Edit::Favorite(on)), cx))))
    }

    pub(super) fn organize(&self, cx: &Cx<Self>, mut body: Element, width: f32) -> Element {
        let Some(font) = &self.selected else {
            return body;
        };
        let enabled = !self.groups_busy;
        body = body.child(TextControl::new(cx, &self.group_name));
        for tag in [false, true] {
            let label = if tag { "Add Tag" } else { "Add to Collection" };
            body = body.child(Button::new(label).max_width(width).enabled(enabled).on_click(cx.listener(move |v, _, cx| {
                let name = v.group_name.read(cx).text().trim().to_owned();
                if name.is_empty() {
                    v.group_name.focus(cx);
                    return;
                }
                v.update_groups(Some(Edit::Group { tag, name, add: true }), cx);
                v.group_name.update(cx, |f, cx| f.set_text("", cx));
            })));
        }
        for (title, tag, groups) in [("Collections", false, &self.groups.collections), ("Tags", true, &self.groups.tags)] {
            if groups.is_empty() {
                continue;
            }
            body = body.child(heading(title));
            for (name, members) in groups {
                let name = name.clone();
                let selected = members.contains(&font.family);
                body = body.child(
                    CheckBox::new(name.clone(), selected)
                        .id(format!("membership-{tag}-{name}"))
                        .enabled(enabled)
                        .wrap()
                        .on_toggle(cx.listener(move |v, &add, cx| v.update_groups(Some(Edit::Group { tag, name: name.clone(), add }), cx))),
                );
            }
        }
        body.child(Button::new("Filter Families").enabled(self.has_panel(5)).max_width(width).on_click(cx.listener(|v, _, cx| v.show_panel(5, cx))))
    }

    pub(super) fn pinned(&self, cx: &Cx<Self>, mut body: Element, width: f32) -> Element {
        let pins = &self.studio.draft.pins;
        let pinned = self.selected.as_ref().is_some_and(|f| pins.contains(&self.studio.draft.pin(f)));
        let label = if pinned { "Unpin Face" } else { "Pin Face" };
        body = body.child(Button::new(label).enabled(self.selected.is_some() && (pinned || pins.len() < 3)).max_width(width).on_click(cx.listener(|v, _, cx| v.toggle_pin(cx))));
        if pins.is_empty() {
            body = body.child(StringView::new("Pin up to three faces, then choose another family to compare. Pair uses the first pin for body text.").dim(true).wrap(true));
        }
        for (i, pin) in pins.iter().enumerate() {
            let name = format!("{} · {}", pin.title, pin.weight);
            body = body.child(StringView::new(name).bold(true).wrap(true)).child(Button::new("Unpin").id(format!("unpin-{i}")).max_width(width).on_click(cx.listener(move |v, _, cx| {
                if i < v.studio.draft.pins.len() {
                    v.studio.edit("Unpin Face", None, |d| {
                        d.pins.remove(i);
                    });
                    cx.invalidate();
                }
            })));
            if i > 0 {
                body = body.child(Button::new("Use for Body").id(format!("pair-{i}")).max_width(width).on_click(cx.listener(move |v, _, cx| {
                    if i < v.studio.draft.pins.len() {
                        v.studio.edit("Use for Body", None, |d| d.pins.swap(0, i));
                        v.command("pair", cx);
                        cx.invalidate();
                    }
                })));
            }
        }
        body.child(Button::new("Compare").max_width(width).on_click(cx.listener(|v, _, cx| {
            v.command("compare", cx);
        })))
        .child(Button::new("Pair").max_width(width).on_click(cx.listener(|v, _, cx| {
            v.command("pair", cx);
        })))
    }

    pub(super) fn history_panel(&self, cx: &Cx<Self>, mut body: Element, width: f32) -> Element {
        let mut history = self.studio.history.clone();
        if !history.can_undo() && !history.can_redo() {
            return body.child(StringView::new("Specimen edits appear here.").dim(true).wrap(true));
        }
        for redo in [false, true] {
            let mut n = 0;
            while let Some(step) = if redo { history.take_redo() } else { history.take_undo() } {
                if n == 0 {
                    body = body.child(heading(if redo { "Redo" } else { "Undo" }));
                }
                n += 1;
                let label = format!("{n}. {}", words::of_text(&step.name));
                body = body.child(Button::new(label).id(format!("font-history-{redo}-{n}")).max_width(width).on_click(cx.listener(move |v, _, cx| v.history_steps(redo, n, cx))));
            }
        }
        body
    }

    pub(super) fn class_filter(&self, cx: &Cx<Self>, body: Element, width: f32) -> Element {
        let query = &self.query;
        body.child(heading("Class")).child(MenuField::new("font-class", CLASSES.into_iter().map(Into::into).collect(), query.class).name("Class").width(width).on_change(cx.listener(|v, &i, cx| {
            v.query.class = i;
            v.filter(cx);
        })))
    }

    pub(super) fn weight_filter(&self, cx: &Cx<Self>, body: Element, width: f32) -> Element {
        let query = &self.query;
        let weights = WEIGHTS.map(|w| if w == 0 { SharedString::from("All weights") } else { w.to_string().into() });
        body.child(heading("Weight")).child(MenuField::new("font-weight-filter", weights.to_vec(), query.weight).name("Weight").width(width).on_change(cx.listener(|v, &i, cx| {
            v.query.weight = i;
            v.filter(cx);
        })))
    }

    pub(super) fn language_filter(&self, cx: &Cx<Self>, body: Element, width: f32) -> Element {
        let query = &self.query;
        body.child(heading("Language sample")).child(
            MenuField::new("font-language", LANGUAGES.iter().map(|l| l.0.into()).collect(), query.language).name("Language sample").width(width).tip(LANGUAGES[query.language].1).on_change(
                cx.listener(|v, &i, cx| {
                    v.query.language = i;
                    v.filter(cx);
                }),
            ),
        )
    }

    pub(super) fn group_filter(&self, cx: &Cx<Self>, mut body: Element, width: f32) -> Element {
        let query = &self.query;
        for (label, first, tag, current, groups) in [("Collection", "All collections", false, &query.collection, &self.groups.collections), ("Tag", "All tags", true, &query.tag, &self.groups.tags)] {
            if groups.is_empty() {
                continue;
            }
            let mut names = vec![String::new()];
            names.extend(groups.keys().cloned());
            let i = names.iter().position(|s| s == current).unwrap_or(0);
            let mut options: Vec<SharedString> = names.iter().cloned().map(Into::into).collect();
            options[0] = first.into();
            body = body.child(heading(label)).child(MenuField::new(format!("groups-{tag}"), options, i).name(label).width(width).on_change(cx.listener(move |v, &i: &usize, cx| {
                if let Some(name) = names.get(i) {
                    if tag {
                        v.query.tag = name.clone();
                    } else {
                        v.query.collection = name.clone();
                    }
                    v.filter(cx);
                }
            })));
        }
        let show = if self.families.len() == 1 { tr!("Show 1 family").to_owned() } else { tr!("Show {} families", self.families.len()) };
        body.child(Button::new(show).enabled(self.has_panel(0)).max_width(width).on_click(cx.listener(|v, _, cx| v.show_panel(0, cx))))
            .child(Button::new("Clear Filters").max_width(width).on_click(cx.listener(|v, _, cx| v.clear_filters(cx))))
    }

    pub(super) fn clear_filters(&mut self, cx: &mut Cx<Self>) {
        self.query = Default::default();
        self.filter = 0;
        self.search.update(cx, |field, cx| field.set_text("", cx));
        self.filter(cx);
    }
}
