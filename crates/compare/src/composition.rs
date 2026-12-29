//! OTalk decides which controls appear and how they are arranged. Its
//! document tree contains no file names, text, pixels or write approvals.

use crate::{Mode, Report, Workspace, images::Display};
use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, Pixels, Styled as _, div, metrics as m,
    parts::Part,
    px,
    widgets::{Panes, side_divider_within},
};
use std::sync::{Arc, OnceLock};

impl Workspace {
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        self.composition = tree;
        cx.invalidate();
    }

    pub(super) fn has_part(&self, kind: &str) -> bool {
        self.composition.as_ref().is_none_or(|tree| tree.find(kind).is_some())
    }

    pub(super) fn controls(&mut self, cx: &mut Cx<Self>) -> Element {
        let mut root = div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .track_focus(&self.focus)
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.room != b.size {
                    v.room = b.size;
                    cx.invalidate();
                }
            }))
            .on_key_down(cx.listener(|v, key: &KeyDownEvent, cx| {
                if key.keystroke.key == "escape" && (v.progress.is_some() || v.review.is_some()) {
                    v.perform(if v.review.is_some() { "cancel-preview" } else { "stop" }, cx);
                    cx.stop_propagation();
                }
            }));

        // No layout can hide an error, cancel button or pending review.
        if self.review.is_some() {
            return root.child(self.review_changes(cx, f32::from(self.room.height)));
        }
        if self.progress.is_none()
            && let Some(note) = &self.notice
        {
            root = root.child(self.notice_bar(note, cx));
        }
        let layout = self.composition.clone();
        let tree = layout.as_deref().unwrap_or_else(|| legacy(self.mode));
        if let Some(parts) = tree.render(&mut |part| self.control(part, cx)) {
            root = root.child(parts.flex_1());
        }
        if let Some(status) = &self.progress {
            root = root.child(self.progress_bar(status, cx));
        }
        root
    }

    fn control(&mut self, part: &Part, cx: &mut Cx<Self>) -> Option<Element> {
        let width = f32::from(self.room.width);
        let height = f32::from(self.room.height);
        let source_height = if self.notice.is_some() && self.progress.is_none() { height - m::CONTROL_HEIGHT - m::TIGHT } else { height };
        let sources = !self.distraction_free && source_height >= 135. && self.paths.iter().any(|p| !p.as_os_str().is_empty());
        match part.kind.as_str() {
            "ToolStrip" if !self.distraction_free && height >= 222. => Some(if self.composition.is_some() {
                part.toolbar(
                    "Comparison tools",
                    width,
                    &self.menus(cx),
                    cx.listener(|v, cmd: &str, cx| {
                        v.perform(cmd, cx);
                    }),
                )
            } else {
                self.legacy_toolbar(cx).into_element()
            }),
            "ComparisonArea" => Some(self.comparison_area(part, width, height, cx)),
            "ComparisonSource" if sources && part.string("side") != "base" => match part.string("side") {
                "left" => Some(self.source(0, cx)),
                "right" => Some(self.source(1, cx)),
                _ => None,
            },
            "FolderReturn" if sources && self.folders.is_some() && self.mode != Mode::Folders => Some(self.action("Folders", "folders", cx).tip("Return to the folder comparison.").into_element()),
            "SwapSources" if sources && width >= 500. => Some(self.action("Swap Sides", "swap", cx).enabled(self.clean(cx) && self.ready()).tip("Exchange the left and right sides.").into_element()),
            "ComparisonStatus" | "ChangeNavigation" | "FolderDifferenceFilter" | "InspectEntry" | "ImageMix" | "ImageZoom" => self.footer_control(&part.kind, cx),
            _ if !self.distraction_free => self.inspector_control(part, cx),
            _ => None,
        }
    }

    fn comparison_area(&mut self, area: &Part, width: f32, height: f32, cx: &mut Cx<Self>) -> Element {
        let mut frame = div().relative().flex().flex_1().min_h_0().min_w_0().overflow_hidden().w_full();
        let panel = area.find("ComparisonInspector").filter(|pane| !self.distraction_free && !pane.children.is_empty());
        let panes = if panel.is_some() { self.inspector.pane.panes(width, 350.) } else { Panes::Rest };
        if let Some(p) = panel {
            match panes {
                Panes::Both(w) => frame = frame.child(self.panel(p, w, cx)),
                Panes::Pane => return frame.child(self.panel(p, width, cx)),
                Panes::Rest => {}
            }
        }

        let content_width = width - panes.width();
        let content_height = if self.surface.height > px(0.) { f32::from(self.surface.height) } else { height };
        let mut content = div().h_full().min_w_0().min_h_0().flex_1().overflow_hidden().flex().flex_col().gap(px(area.number("gap").unwrap_or(m::TIGHT).clamp(0., m::SECTION))).on_bounds_changed(
            cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.surface != b.size {
                    v.surface = b.size;
                    cx.invalidate();
                }
            }),
        );
        if let Some(why) = &self.problem {
            content = content.child(self.problem(why, cx, content_height));
        } else if self.report.is_some() || self.editing.draft.is_some() {
            let first = area.find("ComparedImage").map(|p| p.string("side")).unwrap_or_default();
            for part in &area.children {
                if let Some(view) = part.render(&mut |p| self.surface_control(p, first, content_width, content_height, cx)) {
                    content = content.child(view);
                }
            }
        } else if self.progress.is_none() && self.editing.pending.is_none() {
            content = content.child(self.empty(cx, content_height));
        }
        frame = frame.child(content);
        if panel.is_some() && !self.inspector.pane.alone() {
            frame = frame.child(side_divider_within(&self.inspector.pane, panes.width(), olo_kit::tr!("Inspector"), cx.listener(|_, _, cx| cx.invalidate())));
        }
        frame
    }

    fn surface_control(&mut self, part: &Part, first_image: &str, width: f32, height: f32, cx: &mut Cx<Self>) -> Option<Element> {
        let editors = self.editing.visible && self.editing.draft.is_some();
        match part.kind.as_str() {
            "ComparisonInspector" => None,
            "DiffEditor" if editors => {
                let merge = self.editing.merging();
                let side = match part.string("side") {
                    "result" if merge => 2,
                    "left" if !merge || height > 196. => 0,
                    "right" if !merge || height > 196. => 1,
                    _ => return None,
                };
                Some(self.editor_pane(side, cx))
            }
            "DiffLines" if !editors => Some(self.diff_lines(self.lines()?, width, cx)),
            "MergeProgress" | "MergeChoice" | "SaveMergeResult" if editors => self.merge_control(part, width, cx),
            "FolderEntries" => {
                let Some(Report::Folders(rows)) = &self.report else { return None };
                Some(self.folder_entries(rows, width, cx))
            }
            "ComparedImage" => {
                let Some(Report::Images(images)) = &self.report else {
                    return None;
                };
                let name = part.string("side");
                let side = match (name, self.image.kind) {
                    ("left", Display::Pair) => 0,
                    ("right", Display::Pair) => 1,
                    ("both", kind) if kind != Display::Pair => 0,
                    _ => return None,
                };
                Some(self.image_pane(side, name == first_image || name == "both", images, height, cx))
            }
            _ => self.control(part, cx),
        }
    }
}

/// Old ComparisonView scripts use the same individual parts. Keep these
/// three trees for the lifetime of the process, including during typing.
fn legacy(mode: Mode) -> &'static Part {
    static TREES: OnceLock<[Part; 3]> = OnceLock::new();
    fn part(kind: &str) -> Part {
        Part { kind: kind.to_owned(), ..Default::default() }
    }
    fn prop(kind: &str, name: &str, value: &str) -> Part {
        let mut p = part(kind);
        p.props.insert(name.into(), value.into());
        p
    }
    fn group(kind: &str, children: Vec<Part>) -> Part {
        Part { children, ..part(kind) }
    }
    fn fill(mut p: Part) -> Part {
        p.props.insert("grow".into(), 1.into());
        p
    }
    let trees = TREES.get_or_init(|| {
        [Mode::Files, Mode::Folders, Mode::Images].map(|mode| {
            let source = |name| fill(prop("ComparisonSource", "side", name));
            let setting = |name| prop("ComparisonSetting", "option", name);
            let mut options = match mode {
                Mode::Files => vec![
                    prop("Text", "content", "Ignore"),
                    setting("ignore-spaces"),
                    setting("ignore-case"),
                    setting("ignore-endings"),
                    prop("ComparisonPattern", "kind", "ignore"),
                    part("ApplyPatterns"),
                    prop("Text", "content", "Text"),
                    setting("words"),
                    setting("syntax"),
                    setting("numbers"),
                    setting("sync-scroll"),
                    prop("ComparisonSource", "side", "base"),
                ],
                Mode::Folders => vec![
                    prop("ComparisonPattern", "kind", "include"),
                    prop("ComparisonPattern", "kind", "exclude"),
                    part("ApplyPatterns"),
                    setting("changes-only"),
                    prop("FolderCopyPreview", "side", "right"),
                    prop("FolderCopyPreview", "side", "left"),
                ],
                Mode::Images => vec![part("ImageThreshold"), part("ImageRegions"), part("PixelInspector")],
            };
            options.push(setting("automatic"));
            let inspector = group(
                "ComparisonInspector",
                vec![
                    group("ComparisonOptions", options),
                    part("ComparisonHistory"),
                    group("GitRevisions", vec![part("GitFile"), prop("GitRevision", "side", "left"), prop("GitRevision", "side", "right"), part("GitCompare"), part("GitMergeBase")]),
                ],
            );
            let editors = fill(group("Row", vec![fill(prop("DiffEditor", "side", "left")), fill(prop("DiffEditor", "side", "right"))]));
            let choices = group(
                "Row",
                vec![
                    fill(part("MergeProgress")),
                    prop("MergeChoice", "choice", "left"),
                    prop("MergeChoice", "choice", "right"),
                    prop("MergeChoice", "choice", "both"),
                    prop("MergeChoice", "choice", "base"),
                    part("SaveMergeResult"),
                ],
            );
            let images = fill(group("Row", vec![fill(prop("ComparedImage", "side", "left")), fill(prop("ComparedImage", "side", "right")), fill(prop("ComparedImage", "side", "both"))]));
            let mut footer = vec![fill(part("ComparisonStatus"))];
            match mode {
                Mode::Files => footer.push(part("ChangeNavigation")),
                Mode::Folders => footer.extend([part("FolderDifferenceFilter"), part("InspectEntry")]),
                Mode::Images => footer.extend([part("ImageMix"), part("ImageZoom")]),
            }
            group(
                "DocumentModel",
                vec![
                    part("ToolStrip"),
                    group("Row", vec![part("FolderReturn"), source("left"), part("SwapSources"), source("right")]),
                    fill(group("ComparisonArea", vec![inspector, fill(part("DiffLines")), editors, choices, fill(prop("DiffEditor", "side", "result")), fill(part("FolderEntries")), images])),
                    group("Row", footer),
                ],
            )
        })
    });
    &trees[mode as usize]
}
