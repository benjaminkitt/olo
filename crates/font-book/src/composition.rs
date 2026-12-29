//! Each control owns its native input and keeps the draft private. The
//! OTalk tree supplies the active controls and their order on each page.

use crate::{
    Mode, Workspace,
    controls::{row, stretch},
    studio::PANELS,
};
use olo_kit::{
    Cx, Element, ParentElement as _, Styled as _, View, div, metrics as m,
    parts::Part,
    px, theme,
    widgets::{ArrowButton, MenuField, Panes, SCROLL_BAR, ScrollView, TextControl, side_divider_within},
};
use std::sync::{Arc, OnceLock};

const PAGES: [&str; 6] = ["families", "typography", "collections", "pins", "history", "filters"];

fn page(part: &Part) -> Option<usize> {
    if part.kind != "FontPanel" || part.flag("hidden") || part.flag("away") {
        return None;
    }
    PAGES.iter().position(|key| *key == part.string("page"))
}

impl Workspace {
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        if self.composition == tree {
            return;
        }
        self.composition = tree;
        if !self.has_panel(self.studio.panel) {
            self.studio.panel = self.tree().find("FontSplit").and_then(|s| s.children.iter().find_map(page)).unwrap_or(0);
        }
        cx.invalidate();
    }

    fn tree(&self) -> &Part {
        self.composition.as_deref().unwrap_or_else(|| legacy())
    }

    pub(super) fn has_part(&self, kind: &str) -> bool {
        self.tree().find(kind).is_some()
    }

    pub(super) fn has_panel(&self, index: usize) -> bool {
        self.tree().find("FontSplit").is_some_and(|s| s.children.iter().any(|c| page(c) == Some(index)))
    }

    pub(super) fn controls(&self, cx: &Cx<Self>) -> Element {
        let width = f32::from(self.room.width);
        if width <= 0. || f32::from(self.room.height) <= 0. {
            return div();
        }
        let root = self.tree();
        if self.studio.clean_view {
            let mut body = div().size_full().min_h_0().min_w_0().flex().flex_col().gap(px(m::TIGHT));
            for kind in ["FontProofActions", "FontProof"] {
                if let Some(control) = root.find(kind).and_then(|part| self.part(part, cx, width, false)) {
                    body = body.child(control);
                }
            }
            return body;
        }
        self.part(root, cx, width, false).unwrap_or_else(div)
    }

    fn part(&self, root: &Part, cx: &Cx<Self>, width: f32, single: bool) -> Option<Element> {
        root.render(&mut |p| {
            let group = || div().w_full().min_w_0().flex().flex_col().gap(px(m::SPACING));
            let height = f32::from(self.room.height);
            let editing = self.selected.is_some() && self.studio.preset.is_none() && !matches!(self.mode, Mode::Glyphs | Mode::Info);
            match p.kind.as_str() {
                "ToolStrip" if height >= 296. => Some(p.toolbar(
                    "Font Tools",
                    width,
                    &self.menus(cx),
                    cx.listener(|v, cmd: &str, cx| {
                        v.command(cmd, cx);
                    }),
                )),
                "FontSplit" => Some(self.font_split(p, cx, width)),
                "FontScope" => Some(self.scope(cx, width, single)),
                "FontSearch" => {
                    let field = div().h(px(m::CONTROL_HEIGHT)).min_w_0().child(&self.search);
                    Some(field.flex_shrink_0())
                }
                "FontList" => Some(self.family_list(cx, width, p.flag("samples"))),
                "VariationAxes" => Some(self.variations(cx, group(), width)),
                "OpenTypeFeatures" => Some(self.features(cx, group(), width)),
                "FontFavorite" => Some(self.favorite(cx, group())),
                "FontCollections" => Some(self.organize(cx, group(), width)),
                "PinnedFaces" => Some(self.pinned(cx, group(), width)),
                "FontHistory" => Some(self.history_panel(cx, group(), width)),
                "FontClassFilter" => Some(self.class_filter(cx, group(), width)),
                "FontWeightFilter" => Some(self.weight_filter(cx, group(), width)),
                "FontLanguageFilter" => Some(self.language_filter(cx, group(), width)),
                "FontGroupFilter" => Some(self.group_filter(cx, group(), width)),
                "FontFacePicker" => self.face_picker(cx, width, single && self.has_panel(0)),
                "SpecimenRole" if editing => Some(self.specimen_role(cx)),
                "SpecimenEditor" if editing => Some(stretch().h(px(m::CONTROL_HEIGHT)).max_h(px(m::CONTROL_HEIGHT)).child(TextControl::new(cx, &self.sample))),
                "SpecimenSize" if editing => Some(self.specimen_size(cx)),
                "FontProofActions" => self.proof_actions(cx),
                "GlyphSearch" if self.selected.is_some() && self.mode == Mode::Glyphs => Some(self.glyph_search(cx, width)),
                "FontFileName" if self.mode == Mode::Info => self.file_name(),
                "FontProof" => {
                    let columns = p.number("columns").unwrap_or(4.).clamp(1., 4.) as usize;
                    Some(self.proof_surface(cx, width, single && self.has_panel(0), columns.max(1)))
                }
                "FontStatus" if height >= 190. || self.can_stop() => Some(self.font_status(cx, width)),
                "FontManagement" if height >= 190. && !self.can_stop() => Some(self.management(cx, width)),
                _ => None,
            }
        })
    }

    fn font_split(&self, split: &Part, cx: &Cx<Self>, width: f32) -> Element {
        let pages = split.children.iter().filter_map(|p| page(p).map(|key| (key, p))).collect::<Vec<_>>();
        let mut body = stretch().flex().relative();
        let panes = if pages.is_empty() { Panes::Rest } else { self.studio.pane.panes(width, 350. + m::SECTION) };
        let single = !pages.is_empty() && self.studio.pane.alone();
        if panes != Panes::Rest {
            let span = match panes {
                Panes::Both(w) => w,
                _ => width,
            };
            let active = pages.iter().position(|(key, _)| *key == self.studio.panel).unwrap_or(0);
            let keys = pages.iter().map(|(key, _)| *key).collect::<Vec<_>>();
            let panel = self.font_panel(pages[active].1, cx, span, single, keys, active);
            body = body.child(div().w(px(span)).flex_shrink_0().min_h_0().child(panel));
        }
        if panes != Panes::Pane {
            let left = panes.width();
            let spacing = if left > 0. { m::SECTION } else { 0. };
            let content = split.children.iter().filter(|p| p.kind != "FontPanel").filter_map(|p| self.part(p, cx, (width - left - spacing).max(1.), single));
            body = body.gap(px(spacing)).child(stretch().flex().flex_col().gap(px(m::TIGHT)).children(content));
            if !single && !pages.is_empty() {
                body = body.child(side_divider_within(&self.studio.pane, left, "Font Inspector", cx.listener(|_, _, cx| cx.invalidate())));
            }
        }
        body
    }

    fn font_panel(&self, p: &Part, cx: &Cx<Self>, width: f32, single: bool, keys: Vec<usize>, active: usize) -> Element {
        let families = p.find("FontList").is_some();
        let mut pane = div().size_full().min_h_0().flex().flex_col().gap(px(m::TIGHT));
        if !families || single && p.find("FontScope").is_none() {
            let mut header = row();
            if keys.contains(&0) && keys[active] != 0 {
                header = header.child(ArrowButton::back("Families").on_click(cx.listener(|v, _, cx| v.show_panel(0, cx))));
            }
            let labels = keys.iter().map(|&i| PANELS[i].into()).collect();
            header = header.child(MenuField::new("font-inspector", labels, active).name("Inspector").on_change(cx.listener(move |v, &i: &usize, cx| {
                if let Some(&key) = keys.get(i) {
                    v.show_panel(key, cx);
                }
            })));
            if single {
                header = header.child(ArrowButton::on("Show Preview").on_click(cx.listener(|v, _, cx| {
                    v.studio.pane.show_rest();
                    cx.invalidate();
                })));
            }
            pane = pane.child(header);
        }
        let inset = if families { 0. } else { 2. * m::SPACING + SCROLL_BAR + m::TIGHT };
        let room = (width - inset).max(1.);
        let parts = p.children.iter().filter_map(|c| self.part(c, cx, room, single));
        if families {
            pane.children(parts)
        } else {
            let column = div().w(px(room)).flex().flex_col().gap(px(m::SPACING)).children(parts);
            pane.child(stretch().child(ScrollView::new(&self.studio.scroll).background(theme::palette().panel_background).child(div().p(px(m::SPACING)).child(column))))
        }
    }
}

/// Older packages supply only a browser mode. Use the same controls with
/// their original arrangement until the package supplies its own view.
fn legacy() -> &'static Part {
    fn group(kind: &str, children: Vec<Part>) -> Part {
        Part { kind: kind.into(), children, ..Part::default() }
    }
    fn leaf(kind: &str) -> Part {
        group(kind, Vec::new())
    }
    fn panel(key: &str, children: Vec<Part>) -> Part {
        let mut page = group("FontPanel", children);
        page.props.insert("page".into(), key.into());
        page
    }
    static TREE: OnceLock<Part> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut list = leaf("FontList");
        list.props.insert("samples".into(), true.into());
        let mut tools = group("ToolStrip", Vec::new());
        tools.key = "font-tools".into();
        for (command, icon, toggle) in [
            ("font-families", "font", true),
            ("font-filters", "query", true),
            ("font-typeset", "format-bold", true),
            ("font-collections", "folder", true),
            ("font-pins", "windows", true),
            ("Line", "", false),
            ("font-pin", "copy", false),
            ("font-favorite", "idea", false),
            ("Line", "", false),
            ("undo", "undo", false),
            ("redo", "redo", false),
            ("font-history", "datetime", true),
            ("Line", "", false),
            ("copy-specimen", "text", false),
            ("export-pdf", "pdf", false),
            ("print", "printer", false),
            ("Space", "", false),
            ("open", "folder-open", false),
            ("install", "installer", false),
        ] {
            let mut tool = leaf(if icon.is_empty() { command } else { "ToolButton" });
            if !icon.is_empty() {
                tool.props.insert("command".into(), command.into());
                tool.props.insert("icon".into(), icon.into());
                tool.props.insert("toggle".into(), toggle.into());
            }
            tools.children.push(tool);
        }
        group(
            "DocumentModel",
            vec![
                tools,
                group(
                    "FontSplit",
                    vec![
                        panel("families", vec![leaf("FontScope"), leaf("FontSearch"), list]),
                        panel("typography", vec![leaf("VariationAxes"), leaf("OpenTypeFeatures")]),
                        panel("collections", vec![leaf("FontFavorite"), leaf("FontCollections")]),
                        panel("pins", vec![leaf("PinnedFaces")]),
                        panel("history", vec![leaf("FontHistory")]),
                        panel("filters", vec![leaf("FontClassFilter"), leaf("FontWeightFilter"), leaf("FontLanguageFilter"), leaf("FontGroupFilter")]),
                        leaf("FontFacePicker"),
                        leaf("FontProofActions"),
                        group("Row", vec![leaf("SpecimenRole"), leaf("SpecimenEditor"), leaf("SpecimenSize")]),
                        leaf("GlyphSearch"),
                        leaf("FontFileName"),
                        leaf("FontProof"),
                    ],
                ),
                group("Row", vec![leaf("FontStatus"), leaf("FontManagement")]),
            ],
        )
    })
}
