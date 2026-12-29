use crate::{
    Filters, Mode, Report, Workspace,
    write::{Input, display_path},
};
use olo_kit::{
    Child, Cx, Element, IntoElement as _, ParentElement as _, ScrollHandle, Styled as _, WindowCx, div, metrics as m,
    parts::Part,
    px, tr,
    widgets::{CheckBox, Column, ColumnListView, Front, ListModel, MenuField, ScrollView, SidePane, Slider, StringView, TextControl, TextField, TextFieldEvent, heading},
    words,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub(super) enum Section {
    #[default]
    Options,
    History,
    Git,
}

pub(super) struct Inspector {
    pub pane: SidePane,
    pub section: Section,
    pub repo_file: Option<PathBuf>,
    pub branches: Vec<String>,
    list: ListModel,
    scroll: ScrollHandle,
    fields: Vec<Child<TextField>>,
}

impl Inspector {
    pub fn new(cx: &mut Cx<Workspace>) -> Self {
        let fields = [("Ignore pattern", "Regular expression"), ("Include names", "*.rs; *.toml"), ("Exclude names", "target; .git"), ("Left revision", "HEAD"), ("Right revision", "Working tree")]
            .into_iter()
            .enumerate()
            .map(|(i, (name, hint))| {
                let field = cx.new_view(|_| TextField::new().name(name).hint(hint).max_len(if i >= 3 { 256 } else { 1024 }).no_controls().keeps_enter());
                cx.subscribe(&field, move |v, event: &TextFieldEvent, cx| {
                    if matches!(event, TextFieldEvent::Entered) {
                        v.perform(if i >= 3 { "git-compare" } else { "apply-options" }, cx);
                    }
                });
                field
            })
            .collect();
        Self {
            pane: SidePane::new(258., 228.).restored(None, true).first(Front::Rest),
            section: Section::Options,
            repo_file: None,
            branches: vec![],
            list: ListModel::new(false),
            scroll: ScrollHandle::new(),
            fields,
        }
    }
    pub fn composing(&self, cx: &WindowCx) -> bool {
        self.fields.iter().any(|f| f.read(cx).is_composing()) || self.pane.dragging()
    }
    pub fn focused(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        self.fields.iter().find(|f| f.read(cx).is_focused())
    }
    pub fn field_command(&self, cmd: &str, cx: &mut Cx<Workspace>) -> bool {
        let Some(field) = self.focused(cx) else { return false };
        if !matches!(cmd, "undo" | "redo" | "copy" | "paste" | "cut" | "select-all") {
            return false;
        }
        field.update(cx, |f, cx| match cmd {
            "undo" => f.undo_step(cx),
            "redo" => f.redo_step(cx),
            "copy" => f.copy_to_clipboard(),
            "paste" => f.paste_from_clipboard(cx),
            "select-all" => f.select_all_text(cx),
            _ => {
                f.copy_to_clipboard();
                if !f.selection().is_empty() {
                    f.insert("", cx);
                }
            }
        });
        true
    }
    pub fn show(&mut self, s: Section) {
        if self.section != s {
            self.scroll = ScrollHandle::new();
        }
        self.section = s;
        self.pane.show_pane();
    }
    fn set(&self, i: usize, s: &str, cx: &mut Cx<Workspace>) {
        self.fields[i].update(cx, |f, cx| f.set_text(s.to_owned(), cx));
    }
    pub fn set_filters(&self, f: &Filters, cx: &mut Cx<Workspace>) {
        for (i, s) in [&f.pattern, &f.include, &f.exclude].into_iter().enumerate() {
            self.set(i, s, cx);
        }
    }
    pub fn filters(&self, f: &mut Filters, mode: Mode, cx: &WindowCx) {
        if mode == Mode::Files {
            f.pattern = self.fields[0].read(cx).text().to_owned();
        } else if mode == Mode::Folders {
            f.include = self.fields[1].read(cx).text().to_owned();
            f.exclude = self.fields[2].read(cx).text().to_owned();
        }
    }
    pub fn set_revisions(&self, refs: &[String; 2], cx: &mut Cx<Workspace>) {
        for (i, s) in refs.iter().enumerate() {
            self.set(i + 3, s, cx);
        }
    }
    pub fn revisions(&self, cx: &WindowCx) -> [String; 2] {
        [3, 4].map(|i| self.fields[i].read(cx).text().to_owned())
    }
}

fn row() -> Element {
    div().w_full().flex().items_center().gap(px(m::TIGHT)).flex_shrink_0()
}
fn column() -> Element {
    div().w_full().flex().flex_col().gap(px(m::TIGHT)).flex_shrink_0()
}

impl Workspace {
    pub(super) fn panel(&self, tree: &Part, width: f32, cx: &Cx<Self>) -> Element {
        let i = &self.inspector;
        let pages = tree
            .children
            .iter()
            .filter_map(|child| match child.kind.as_str() {
                "ComparisonOptions" => Some((Section::Options, "Options", child)),
                "ComparisonHistory" => Some((Section::History, "History", child)),
                "GitRevisions" => Some((Section::Git, "Git", child)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if pages.is_empty() {
            return div();
        }
        let selected = pages.iter().position(|p| p.0 == i.section).unwrap_or_default();
        let (section, title, content) = pages[selected];
        let switch = if pages.len() == 1 {
            heading(title).into_element()
        } else {
            let tabs = pages.iter().map(|p| p.0).collect::<Vec<_>>();
            MenuField::new("compare-section", pages.iter().map(|p| p.1.into()).collect(), selected)
                .name("Inspector")
                .on_change(cx.listener(move |v, &n: &usize, cx| {
                    if let Some(&s) = tabs.get(n) {
                        v.inspector.show(s);
                        cx.invalidate();
                    }
                }))
                .into_element()
        };
        let top = row().child(div().min_w_0().flex_1().child(switch)).child(self.action(if i.pane.alone() { "Back" } else { "Hide" }, "inspector", cx));
        let panel = div().h_full().min_h_0().flex().flex_col().w(px(width)).flex_shrink_0().gap(px(m::SPACING)).pr(px(m::SPACING)).child(top);
        if section == Section::History {
            let history = &self.editing.history;
            i.list.select_row(history.cursor);
            let list = ColumnListView::new(cx, "comparison-history", &i.list, vec![Column::new("History", width - m::SPACING - 20.).no_sort()], history.count() + 1, |v, c, g| {
                let name = c.row.checked_sub(1).and_then(|n| v.editing.history.name(n)).unwrap_or("Start");
                c.text(g, words::tr(name));
            })
            .no_header()
            .row_key(|v, row| olo_kit::style::key((row, v.revision)))
            .on_select(cx.listener(|v, _, cx| {
                if v.idle()
                    && !v.composing(cx)
                    && let Some(index) = v.inspector.list.selected_row()
                {
                    v.travel(index, cx);
                }
            }));
            return panel.child(div().w_full().min_h_0().flex_1().child(list));
        }
        let mut body = column().pr(px(m::TIGHT));
        for child in &content.children {
            if let Some(control) = child.render(&mut |p| self.inspector_control(p, cx)) {
                body = body.child(control);
            }
        }
        panel.child(div().w_full().flex_1().min_h_0().child(ScrollView::new(&i.scroll).border(false).auto_hide(true).child(body)))
    }

    fn revision_input(&self, side: usize, cx: &Cx<Self>) -> Element {
        let i = &self.inspector;
        let mut names = vec![tr!("Working tree").into()];
        names.extend(i.branches.iter().cloned().map(Into::into));
        let value = i.fields[3 + side].read(cx).text();
        let selected = if value.trim().is_empty() {
            0
        } else if let Some(n) = i.branches.iter().position(|s| s == value) {
            n + 1
        } else {
            names.push(value.to_owned().into());
            names.len() - 1
        };
        let pick = MenuField::new(if side == 0 { "compare-git-left" } else { "compare-git-right" }, names, selected).name(if side == 0 { "Left branch" } else { "Right branch" }).on_change(
            cx.listener(move |v, &index: &usize, cx| {
                let name = if index == 0 {
                    String::new()
                } else if let Some(s) = v.inspector.branches.get(index - 1) {
                    s.clone()
                } else {
                    return;
                };
                v.inspector.set(3 + side, &name, cx);
                cx.invalidate();
            }),
        );
        column().child(heading(if side == 0 { "Left revision" } else { "Right revision" })).child(pick).child(TextControl::new(cx, &i.fields[3 + side]))
    }

    pub(super) fn inspector_control(&self, part: &Part, cx: &Cx<Self>) -> Option<Element> {
        let i = &self.inspector;
        let mode = self.mode;
        let button = |label, cmd, enabled| self.action(label, cmd, cx).enabled(enabled).into_element();
        let field = |index| TextControl::new(cx, &i.fields[index]);
        match part.kind.as_str() {
            "ComparisonSetting" => {
                let (title, command, on) = match part.string("option") {
                    "automatic" => ("Refresh automatically", "automatic", self.auto_refresh),
                    "changes-only" if mode == Mode::Folders => ("Differences only", "changes-only", self.changes_only),
                    _ if mode != Mode::Files => return None,
                    "ignore-spaces" => ("Whitespace", "ignore-spaces", self.filters.spaces),
                    "ignore-case" => ("Letter case", "ignore-case", self.filters.case),
                    "ignore-endings" => ("Line endings", "ignore-endings", self.filters.endings),
                    "words" => ("Highlight whole words", "words", self.filters.words),
                    "syntax" => ("Syntax highlighting", "syntax", !self.filters.plain),
                    "numbers" => ("Show line numbers", "numbers", self.editing.show_numbers),
                    "sync-scroll" => ("Synchronize scrolling", "sync-scroll", self.editing.linked),
                    "fold" => ("Fold Unchanged Lines", "fold", self.editing.folded),
                    _ => return None,
                };
                let enabled = self.idle() && (command != "fold" || (self.editing.draft.is_some() && !self.editing.merging()));
                Some(
                    CheckBox::new(title, on)
                        .enabled(enabled)
                        .on_toggle(cx.listener(move |v, _, cx| {
                            v.perform(command, cx);
                        }))
                        .into_element(),
                )
            }
            "ComparisonSource" if part.string("side") == "base" => {
                let base = self.editing.ancestor.as_ref()?;
                Some(column().child(heading("Common ancestor")).child(StringView::new(display_path(base)).name(true)))
            }
            "ComparisonPattern" => match (mode, part.string("kind")) {
                (Mode::Files, "ignore") => Some(field(0).into_element()),
                (Mode::Folders, "include") => Some(column().child(heading("Include names")).child(field(1))),
                (Mode::Folders, "exclude") => Some(column().child(heading("Exclude files and folders")).child(field(2))),
                _ => None,
            },
            "ApplyPatterns" if mode != Mode::Images => Some(button(if mode == Mode::Files { "Apply Pattern" } else { "Apply Filters" }, "apply-options", self.idle())),
            "FolderCopyPreview" if mode == Mode::Folders => {
                let (label, cmd) = match part.string("side") {
                    "right" => ("Preview Left to Right…", "sync-right"),
                    "left" => ("Preview Right to Left…", "sync-left"),
                    _ => return None,
                };
                Some(button(label, cmd, self.idle() && self.report.is_some()))
            }
            "GitFile" => {
                let mut file = column();
                if let Some(path) = &i.repo_file {
                    file = file.child(StringView::new(display_path(path)).name(true));
                }
                Some(file.child(button("Choose Git File…", "git", self.clean(cx))))
            }
            "GitRevision" if i.repo_file.is_some() => match part.string("side") {
                "left" => Some(self.revision_input(0, cx)),
                "right" => Some(self.revision_input(1, cx)),
                _ => None,
            },
            "GitCompare" if i.repo_file.is_some() => Some(button("Compare", "git-compare", self.clean(cx))),
            "GitMergeBase" if self.editing.draft.as_ref().is_some_and(|d| d.revisions.iter().any(|s| !s.is_empty())) => Some(button("Merge from Git Base", "git-base", self.clean(cx))),
            "ImageThreshold" if mode == Mode::Images => {
                let slider = Slider::new("compare-threshold", self.image.threshold as f32, 0.0..=255.)
                    .name("Threshold")
                    .step(1.)
                    .on_change(cx.listener(|v, &value: &f32, cx| v.threshold(value.round() as u8, cx)));
                Some(column().child(heading("Images")).child(StringView::new(tr!("Threshold · {}", self.image.threshold))).child(slider).child(StringView::new(tr!("Zoom · {}%", self.image.zoom))))
            }
            "ImageRegions" => {
                let Some(report @ Report::Images(images)) = &self.report else {
                    return None;
                };
                Some(column().child(heading(format!("{} · {}", tr!("Changed regions"), images.regions.len())).cut(true)).child(self.navigate(report, cx)?))
            }
            "PixelInspector" => {
                let Some(Report::Images(images)) = &self.report else {
                    return None;
                };
                let (x, y) = self.image.probe?;
                let mut content = column().child(heading("Pixel")).child(StringView::new(format!("({x}, {y})")));
                for (side, p) in images.originals.iter().enumerate() {
                    let label = if side == 0 { tr!("Left") } else { tr!("Right") };
                    let rgba = p.get_pixel_checked(x, y).map(|p| format!("#{:02X}{:02X}{:02X}{:02X}", p[0], p[1], p[2], p[3])).unwrap_or_else(|| tr!("Outside image").to_owned());
                    content = content.child(StringView::new(format!("{label}  {rgba}")).cut(true));
                }
                Some(content)
            }
            _ => None,
        }
    }

    pub(super) fn review_changes(&self, cx: &Cx<Self>, height: f32) -> Element {
        let Some(plan) = &self.review else { return div() };
        let width = f32::from(self.room.width);
        let action = if width < 490. { 115. } else { 202. };
        let size = if width >= 470. { 94. } else { 0. };
        let backup = if width >= 815. && plan.ops.iter().any(|op| op.backup.is_some()) { (width * 0.32).min(390.) } else { 0. };
        let name = (width - action - size - backup - olo_kit::widgets::SCROLL_BAR - m::TIGHT).max(116.);
        let mut columns = vec![Column::new("Action", action).no_sort(), Column::new("Destination", name).no_sort()];
        if size > 0. {
            columns.push(Column::new("Size", size).right().no_sort());
        }
        if backup > 0. {
            columns.push(Column::new("Backup", backup).no_sort());
        }
        let list = ColumnListView::new(cx, "compare-preview", &self.review_list, columns, plan.ops.len(), |v, c, g| {
            if let Some(plan) = &v.review
                && let Some(op) = plan.ops.get(c.row)
            {
                match c.column {
                    0 => c.text(g, if c.bounds.size.width < px(150.) && op.backup.is_some() { tr!("Replace") } else { op.verb() }),
                    1 => {
                        let path = op.to.strip_prefix(&plan.destination).ok().filter(|p| !p.as_os_str().is_empty()).unwrap_or(&op.to);
                        c.name_with(g, display_path(path), olo_kit::style::ui_font(olo_kit::FontWeight::NORMAL), c.text_color);
                    }
                    2 => {
                        if !matches!(op.input, Input::Directory(..)) {
                            c.text(g, olo_kit::files::byte_count(op.size()));
                        }
                    }
                    _ => {
                        if let Some(path) = &op.backup {
                            c.name_with(g, display_path(std::path::Path::new(path.file_name().unwrap_or_default())), olo_kit::style::ui_font(olo_kit::FontWeight::NORMAL), c.text_color);
                        }
                    }
                }
            }
        })
        .on_select(cx.listener(|_, _, cx| cx.invalidate()))
        .on_open(cx.listener(|v, &row: &usize, cx| {
            if let Some(op) = v.review.as_ref().and_then(|p| p.ops.get(row)) {
                let mut lines = Vec::new();
                if let Input::File(path, _) = &op.input {
                    lines.push(tr!("From “{}”", display_path(path)));
                }
                lines.push(tr!("To “{}”", display_path(&op.to)));
                if let Some(path) = &op.backup {
                    lines.push(tr!("Keep original in “{}”", display_path(path)));
                }
                let _ = olo_kit::widgets::open_alert(cx, op.verb(), "info", &lines.join("\n\n"), &["OK"], |_, _| {});
            }
        }));
        let mut body = div().size_full().flex().flex_col().gap(px(m::TIGHT));
        if height >= 150. {
            if plan.goal == crate::write::Goal::Sync {
                // Fit the two paths separately so a long common prefix
                // cannot hide the direction of the copy.
                let source = &self.paths[usize::from(self.paths[0] == plan.destination)];
                let path = |label: String| div().min_w_0().flex_1().child(StringView::new(label).bold(true).name(true));
                body = body.child(row().child(path(tr!("From “{}”", display_path(source)))).child(path(tr!("To “{}”", display_path(&plan.destination)))));
            } else {
                body = body.child(StringView::new(plan.description.clone()).bold(true).name(true));
            }
        }
        body = body.child(div().min_h_0().flex_1().w_full().child(list));
        if let Some(op) = self.review_list.selected_row().and_then(|k| plan.ops.get(k))
            && height >= 240.
        {
            if let Input::File(path, _) = &op.input {
                body = body.child(StringView::new(tr!("From “{}”", display_path(path))).name(true));
            }
            body = body.child(StringView::new(tr!("To “{}”", display_path(&op.to))).name(true));
            if let Some(path) = &op.backup {
                body = body.child(StringView::new(tr!("Keep original in “{}”", display_path(path))).name(true));
            }
        }
        let summary = if plan.ops.len() == 1 { olo_kit::files::byte_count(plan.ops[0].size()) } else { tr!("{} operations", plan.ops.len()) };
        body.child(
            row()
                .child(div().flex_1().min_w_0().child(StringView::new(summary).cut(true)))
                .child(self.action("Cancel", "cancel-preview", cx).enabled(!self.confirming))
                .child(self.action("Apply…", "approve", cx).enabled(!self.confirming)),
        )
    }
}
