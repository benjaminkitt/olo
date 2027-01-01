//! All disk writes take the same route through a preview and a protected
//! alert. The alert authorizes this plan, once, in this comparison only.

use olo_kit::{
    ClipboardItem, Cx, Menu, WindowCx, clipboard,
    editor::{self, Edit},
    tr, undo,
    widgets::{ListModel, alert::open_protected_alert_over},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

use crate::{
    Event, FilePanel, Mode, Report, Section, Update, Workspace,
    editor::Change,
    engine, files, git,
    merge::{self, Choice},
    patch,
    write::{Goal, Input, Plan, display_path},
};

#[derive(Clone, Copy)]
pub(super) enum Purpose {
    Side(usize),
    Ancestor,
    Git,
    ApplyPatch(usize),
    Save(usize),
    Export,
    SessionOpen,
    SessionSave,
}

impl Purpose {
    pub fn title(self) -> &'static str {
        match self {
            Self::Side(0) => tr!("Choose Left"),
            Self::Side(_) => tr!("Choose Right"),
            Self::Ancestor => tr!("Choose Common Ancestor"),
            Self::Git => tr!("Choose a File in a Git Working Tree"),
            Self::ApplyPatch(_) => tr!("Apply Patch"),
            Self::Save(0) => tr!("Save Left As"),
            Self::Save(1) => tr!("Save Right As"),
            Self::Save(_) => tr!("Save Merge Result"),
            Self::Export => tr!("Export Patch"),
            Self::SessionOpen => tr!("Open Comparison"),
            Self::SessionSave => tr!("Save Comparison"),
        }
    }
}

fn extension(mut path: PathBuf, suffix: &str) -> PathBuf {
    if path.extension().is_none() {
        path.set_extension(suffix);
    }
    path
}

impl Workspace {
    fn can_save_session(&self, cx: &WindowCx) -> bool {
        self.clean(cx) && self.ready() && self.report.is_some() && self.editing.pending.is_none()
    }

    fn choose(&mut self, purpose: Purpose, cx: &mut Cx<Self>) {
        if !self.idle() || self.composing(cx) {
            return;
        }
        if self.editing.dirty() && matches!(purpose, Purpose::Side(_) | Purpose::Ancestor | Purpose::Git | Purpose::SessionOpen) {
            self.notice = Some(tr!("Save or discard your edits before switching comparisons.").into());
            cx.invalidate();
            return;
        }
        let side = match purpose {
            Purpose::Side(s) | Purpose::Save(s) | Purpose::ApplyPatch(s) => s.min(1),
            _ => 0,
        };
        let start = self.paths[side].parent().or_else(|| self.paths[1 - side].parent()).unwrap_or(Path::new("")).to_owned();
        let name = self.paths[side].file_name().unwrap_or_default().to_owned();
        let mode = self.mode;
        self.cancel(cx);
        let task = self.task;
        self.progress = Some(tr!("Opening the file panel…").into());
        self.focus.focus(cx);
        cx.work(
            move || {
                let panel = match purpose {
                    Purpose::Side(_) if mode == Mode::Folders => FilePanel::folder(start),
                    Purpose::Side(_) if mode == Mode::Images => FilePanel::open(start).types(&["png", "jpg", "jpeg", "gif", "bmp", "webp", "tiff", "tif"]),
                    Purpose::Save(2) => {
                        let mut suggested = std::ffi::OsString::from("merged");
                        if name.is_empty() {
                            suggested.push(".txt");
                        } else {
                            suggested.push("-");
                            suggested.push(name);
                        }
                        FilePanel::save(start, suggested)
                    }
                    Purpose::Save(_) => FilePanel::save(start, name),
                    Purpose::Export => FilePanel::save(start, "changes.patch"),
                    Purpose::SessionSave => FilePanel::save(start, "comparison.olocompare"),
                    Purpose::SessionOpen => FilePanel::open(start).types(&["olocompare"]),
                    Purpose::ApplyPatch(_) => FilePanel::open(start).types(&["patch", "diff"]),
                    _ => FilePanel::open(start),
                };
                Box::new(panel.app("olo-compare"))
            },
            move |panel| Update(task, Event::Panel(purpose, panel)),
        );
        cx.invalidate();
    }

    pub(super) fn picked(&mut self, purpose: Purpose, path: PathBuf, cx: &mut Cx<Self>) {
        if !self.idle() || !path.is_absolute() {
            return;
        }
        match purpose {
            Purpose::Side(side) => {
                if let Some(mut refs) = self.git_revisions()
                    && !refs[1 - side].is_empty()
                {
                    let mut pair = self.paths.clone();
                    pair[side] = path;
                    refs[side].clear();
                    self.compare_git(pair, refs, None, cx);
                    return;
                }
                self.paths[side] = path;
                self.folders = None;
                self.editing.ancestor = None;
                self.start(None, cx);
            }
            Purpose::Ancestor => self.begin_merge(Some(path), cx),
            Purpose::Git => self.background(
                tr!("Reading Git branches…"),
                move |stop, _| git::refs(&path, stop).map(|names| (path, names)),
                |v, (path, names), cx| {
                    v.inspector.repo_file = Some(path);
                    v.inspector.branches = names;
                    v.inspector.set_revisions(&["HEAD".into(), String::new()], cx);
                    v.inspector.show(Section::Git);
                },
                cx,
            ),
            Purpose::ApplyPatch(side) => {
                let Some(d) = &self.editing.draft else { return };
                if !d.editable(side) {
                    return;
                }
                let original = d.text[side].clone();
                self.background(
                    tr!("Checking patch context…"),
                    move |stop, _| {
                        let bytes = olo_files::file::read_bounded(engine::open(&path)?, 20 << 20).map_err(|e| e.to_string())?;
                        let patch = String::from_utf8(bytes).map_err(|_| tr!("Choose a UTF-8 patch.").to_owned())?;
                        patch::apply(&original, &patch, stop).map(|text| (original, text))
                    },
                    move |v, (original, text), cx| {
                        if let Err(message) = v.editing.change(side, 0..original.len(), &text, Change::ApplyPatch) {
                            v.notice = Some(message);
                        } else {
                            v.show_changes(cx);
                        }
                    },
                    cx,
                );
            }
            Purpose::Export => {
                let Some(d) = &self.editing.draft else { return };
                let pair = d.pair();
                let name = self.paths[0].clone();
                self.background(
                    tr!("Preparing the patch…"),
                    move |stop, _| {
                        let bytes = patch::export(&pair[0], &pair[1], &name, stop)?;
                        if bytes.is_empty() {
                            return Err(tr!("There are no changes to export.").into());
                        }
                        Plan::save(Goal::Patch, extension(path, "patch"), Arc::new(bytes), None)
                    },
                    Self::offer,
                    cx,
                );
            }
            Purpose::Save(side) => self.plan_save(side, path, cx),
            Purpose::SessionOpen => self.read_session(path, cx),
            Purpose::SessionSave => {
                if !self.can_save_session(cx) {
                    return;
                }
                let value = self.session_data();
                self.background(
                    tr!("Preparing the comparison…"),
                    move |_, _| {
                        let data = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
                        Plan::save(Goal::Session, extension(path, "olocompare"), Arc::new(data), None)
                    },
                    Self::offer,
                    cx,
                );
            }
        }
    }

    fn save(&mut self, side: usize, save_as: bool, cx: &mut Cx<Self>) {
        let Some(d) = self.editing.draft.as_ref().filter(|d| d.editable(side)) else { return };
        if save_as || d.versions[side].is_none() {
            self.choose(Purpose::Save(side), cx);
            return;
        }
        if let Some(path) = self.destination(side) {
            self.plan_save(side, path, cx);
        }
    }

    fn destination(&self, side: usize) -> Option<PathBuf> {
        if side == 2 { self.editing.output.clone() } else { Some(self.paths[side].clone()) }
    }

    fn plan_save(&mut self, side: usize, path: PathBuf, cx: &mut Cx<Self>) {
        let Some(d) = self.editing.draft.as_ref().filter(|d| d.editable(side)) else { return };
        let data = d.text[side].clone();
        let expected = if self.destination(side).as_ref() == Some(&path) { d.versions[side] } else { None };
        if side == 2 && (self.paths.contains(&path) || self.editing.ancestor.as_ref() == Some(&path)) {
            self.notice = Some(tr!("Save the result separately to keep both inputs and the common ancestor.").into());
            return;
        }
        if side < 2 && self.paths[1 - side] == path && self.paths[side] != path {
            self.notice = Some(tr!("Choose a destination other than the opposite file.").into());
            return;
        }
        self.background(tr!("Checking the destination…"), move |_, _| Plan::save(Goal::Save(side), path, data, expected), Self::offer, cx);
    }

    fn sync(&mut self, source: usize, cx: &mut Cx<Self>) {
        let Some(Report::Folders(rows)) = &self.report else { return };
        let roots = self.paths.clone();
        let entries = rows.clone();
        self.background(tr!("Preparing folder changes…"), move |stop, _| Plan::sync(roots, &entries, source, stop), Self::offer, cx);
    }

    fn offer(&mut self, plan: Plan, cx: &mut Cx<Self>) {
        if matches!(plan.goal, Goal::Patch | Goal::Session)
            && (self.paths.contains(&plan.destination) || self.editing.ancestor.as_ref() == Some(&plan.destination) || self.editing.output.as_ref() == Some(&plan.destination))
        {
            self.notice = Some(tr!("Choose a destination other than the opposite file.").into());
            return;
        }
        self.review_list = ListModel::new(false);
        self.review_list.select_row(0);
        self.review = Some(Arc::new(plan));
        self.review_list.focus(cx);
    }

    fn approve(&mut self, cx: &mut Cx<Self>) {
        let Some(plan) = &self.review else { return };
        if self.confirming || self.writing {
            return;
        }
        let changes = plan.ops.iter().filter(|o| o.previous.is_some()).count();
        let message = if plan.ops.len() == 1 {
            let op = &plan.ops[0];
            let mut message = format!("{}\n\n{} · {}", plan.description, op.verb(), display_path(&op.to));
            if let Some(path) = &op.backup {
                message.push('\n');
                message.push_str(&tr!("Keep original in “{}”", display_path(path)));
            }
            message
        } else {
            tr!("{}\n\n{} operations will run. Compare will keep backups for all {} files it replaces. Stopping leaves completed operations in place.", plan.description, plan.ops.len(), changes)
        };
        let owner = cx.messenger();
        let task = self.task;
        self.confirming = true;
        open_protected_alert_over(cx.window_id(), tr!("Apply these changes?"), "warning", &message, &["Apply Changes", "Cancel"], move |answer| {
            owner.send(Update(task, Event::Approval(answer == Some(0))));
        });
        cx.invalidate();
    }

    pub(super) fn commit(&mut self, cx: &mut Cx<Self>) {
        let Some(plan) = self.review.take() else { return };
        if let Goal::Save(side) = plan.goal
            && let Input::Text(data) = &plan.ops[0].input
            && !self.editing.draft.as_ref().is_some_and(|d| d.editable(side) && Arc::ptr_eq(data, &d.text[side]))
        {
            self.notice = Some(tr!("This comparison changed. Read it again.").into());
            return;
        }
        let approved_revision = self.revision;
        self.unwatch();
        self.background(
            tr!("Writing…"),
            move |stop, progress| Ok(plan.commit(stop, |i, bytes| progress(tr!("Writing {} of {} · {}", i + 1, plan.ops.len(), olo_kit::files::byte_count(bytes))))),
            move |v, done, cx| {
                let done = match done {
                    Ok(done) => done,
                    Err(why) => {
                        v.stale = true;
                        v.notice = Some(why);
                        v.watch(cx);
                        return;
                    }
                };
                match done.goal {
                    Goal::Save(side) => {
                        if let Some(d) = &mut v.editing.draft {
                            d.versions[side] = done.version;
                            if v.revision == approved_revision {
                                d.modified[side] = false;
                            }
                        }
                        if v.revision == approved_revision {
                            v.editing.history.saved(side);
                        }
                        if side < 2 {
                            v.paths[side] = done.destination.clone();
                        } else {
                            v.editing.output = Some(done.destination.clone());
                        }
                        v.revision += 1;
                        v.watch(cx);
                    }
                    Goal::Sync => v.start(None, cx),
                    _ => v.watch(cx),
                }
                v.notice = Some(if let Some(path) = done.backup {
                    tr!("Saved. Backup in “{}”.", path.display())
                } else if done.goal == Goal::Sync && done.count > 1 {
                    tr!("{} operations completed.", done.count)
                } else {
                    tr!("Saved “{}”.", done.destination.display())
                });
            },
            cx,
        );
        self.writing = true;
    }

    pub(super) fn git_revisions(&self) -> Option<[String; 2]> {
        let refs = &self.editing.draft.as_ref()?.revisions;
        refs.iter().any(|r| !r.is_empty()).then(|| refs.clone())
    }

    pub(super) fn compare_git(&mut self, pair: [PathBuf; 2], refs: [String; 2], selection: Option<usize>, cx: &mut Cx<Self>) {
        if !self.clean(cx) {
            return;
        }
        let refs = refs.map(|s| s.trim().to_owned());
        let Some(historical) = refs.iter().position(|r| !r.is_empty()) else {
            self.notice = Some(tr!("Enter a branch, tag or commit.").into());
            return;
        };
        let filters = self.filters.clone();
        self.background(
            tr!("Comparing Git revisions…"),
            move |stop, _| {
                let d = git::compare(&pair, refs, stop)?;
                let branches = git::refs(&pair[historical], stop)?;
                let lines = files::analyze(d.pair(), &pair, &filters, stop)?;
                Ok((pair, d, lines, branches))
            },
            move |v, (pair, d, lines, branches), cx| {
                // Install content, paths and edit permissions together only
                // after both reads succeed. A failed swap keeps the old pair.
                if selection.is_some() {
                    v.reset_for_refresh(cx);
                } else {
                    v.reset(cx);
                }
                v.mode = Mode::Files;
                v.folders = None;
                v.paths = pair;
                v.inspector.repo_file = Some(v.paths[historical].clone());
                v.inspector.branches = branches;
                v.inspector.set_revisions(&d.revisions, cx);
                let first = selection.filter(|&row| row < lines.rows.len()).or_else(|| lines.hunks.first().copied()).unwrap_or(0);
                v.editing.install(d);
                v.report = Some(Report::Files(lines));
                v.go(first, cx);
                v.watch(cx);
                v.publish_mode(cx);
                if v.merge_requested {
                    v.begin_merge(v.editing.ancestor.clone(), cx);
                }
            },
            cx,
        );
    }

    pub(super) fn begin_merge(&mut self, ancestor: Option<PathBuf>, cx: &mut Cx<Self>) {
        if !self.clean(cx) || !self.aligned() {
            return;
        }
        let Some(mut d) = self.editing.draft.clone() else { return };
        let path = self.paths[usize::from(d.revisions[0].is_empty())].clone();
        if ancestor.is_none() && d.revisions.iter().all(String::is_empty) {
            return;
        }
        self.background(
            tr!("Merging changes…"),
            move |stop, _| {
                let (base, version) = match ancestor.as_ref() {
                    Some(path) => {
                        let (text, version) = files::load(path, stop)?;
                        (text, Some(version))
                    }
                    None => (git::base(&path, &d.revisions, stop)?, None),
                };
                let (text, m) = merge::three_way(&base, [d.text[0].as_str(), d.text[1].as_str()], stop)?;
                d.text[2] = Arc::new(text);
                d.merge = Some(Arc::new(m));
                d.modified[2] = true;
                Ok((d, ancestor, version))
            },
            |v, (draft, ancestor, version), cx| {
                v.editing.install(draft);
                v.editing.visible = true;
                v.editing.unified = false;
                v.editing.ancestor = ancestor;
                v.editing.ancestor_version = version;
                v.editing.output = None;
                v.merge_requested = true;
                v.editing.follow_conflict();
                v.editing.editors[2].focus(cx);
                v.revision += 1;
                v.publish_mode(cx);
                v.watch(cx);
            },
            cx,
        );
    }

    fn show_changes(&mut self, cx: &mut Cx<Self>) {
        self.editing.visible = true;
        self.editing.unified = false;
        self.editing.editors[self.editing.active].focus(cx);
        self.publish_mode(cx);
        self.changed_text(cx);
    }

    pub(super) fn copy_change(&mut self, to: usize, row: usize, cx: &mut Cx<Self>) -> Result<(), String> {
        if !self.aligned() || to > 1 {
            return Err(tr!("Wait for Compare to finish aligning the text.").into());
        }
        let ranges = self.lines().and_then(|l| l.range_at(row)).cloned().ok_or_else(|| tr!("No change selected.").to_owned())?;
        let d = self.editing.draft.as_ref().unwrap();
        let source = d.text[1 - to].clone();
        self.editing.change(to, ranges[to].clone(), &source[ranges[1 - to].clone()], if to == 0 { Change::CopyLeft } else { Change::CopyRight })?;
        self.show_changes(cx);
        Ok(())
    }

    pub(super) fn travel(&mut self, index: usize, cx: &mut Cx<Self>) -> bool {
        if self.editing.undo_to(index) {
            self.show_changes(cx);
            true
        } else {
            false
        }
    }

    pub(super) fn refresh(&mut self, cx: &mut Cx<Self>) {
        if !self.clean(cx) || !self.ready() {
            return;
        }
        if let Some(refs) = self.git_revisions() {
            self.compare_git(self.paths.clone(), refs, Some(self.current_row()), cx);
        } else {
            self.start(Some(self.current_row()), cx);
        }
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let idle = self.idle();
        let clean = self.clean(cx);
        let side = self.editing.focused(cx);
        let d = self.editing.draft.as_ref();
        let editable = |s| idle && d.is_some_and(|d| d.editable(s));
        let active = if self.editing.merging() { 2 } else { side };
        let text = d.is_some() && !self.editing.merging();
        let file = Menu::new("File")
            .app_items(None)
            .item("New Window", "new-window")
            .keyed_as("new")
            .separator()
            .item("Choose Left…", "choose-left")
            .keyed_as("open")
            .enabled(clean)
            .item("Choose Right…", "choose-right")
            .enabled(clean)
            .item("Swap Sides", "swap")
            .enabled(clean && self.ready())
            .item("Compare Git Revisions…", "git")
            .enabled(clean && self.has_part("GitRevisions"))
            .item("Compare Again", "refresh")
            .key("r")
            .enabled(clean && self.ready())
            .item("Stop", "stop")
            .enabled(self.progress.is_some() || self.editing.pending.is_some())
            .separator()
            .item("Save", "save")
            .key("s")
            .enabled(editable(active) && d.is_some_and(|d| d.modified[active]))
            .item("Save As…", "save-as")
            .shift_key("s")
            .enabled(editable(active))
            .item("Save Left", "save-left")
            .enabled(editable(0) && d.is_some_and(|d| d.modified[0]))
            .item("Save Right", "save-right")
            .enabled(editable(1) && d.is_some_and(|d| d.modified[1]))
            .item("Discard Changes…", "discard")
            .enabled(idle && self.editing.dirty())
            .separator()
            .item("Open Comparison…", "session-open")
            .enabled(clean)
            .item("Save Comparison…", "session-save")
            .enabled(self.can_save_session(cx))
            .close_quit();

        let field = self.inspector.focused(cx).map(|f| f.read(cx));
        let history = &self.editing.history;
        let edit = if let Some(f) = field {
            Menu::new("Edit").item("Undo", "undo").key("z").enabled(f.can_undo()).item("Redo", "redo").shift_key("z").enabled(f.can_redo())
        } else {
            undo::edit_items_named(Menu::new("Edit"), history.undo_name().filter(|_| idle), history.redo_name().filter(|_| idle))
        };
        let selected = field.map_or_else(|| self.editing.visible && !self.editing.editors[side].selection().is_empty(), |f| !f.selection().is_empty());
        let edit = edit
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(idle && selected && (field.is_some() || editable(side)))
            .item("Copy", "copy")
            .key("c")
            .enabled(idle && (selected || matches!(self.report, Some(Report::Images(_)))))
            .item("Paste", "paste")
            .key("v")
            .enabled(idle && (field.is_some() || (self.editing.visible && editable(side))) && clipboard::has_text())
            .item("Select All", "select-all")
            .key("a")
            .enabled(idle && (field.is_some() || d.is_some()))
            .separator()
            .item("History", "history")
            .enabled(d.is_some() && self.has_part("ComparisonHistory"));
        let mut view = Menu::new("View")
            .item("Files", "files")
            .checked(self.mode == Mode::Files)
            .item("Folders", "folders")
            .checked(self.mode == Mode::Folders)
            .item("Images", "images")
            .checked(self.mode == Mode::Images)
            .separator();
        match self.mode {
            Mode::Files => {
                let changes = idle && self.lines().is_some_and(|l| !l.hunks.is_empty());
                view = view
                    .item("Side by Side", "files")
                    .checked(self.display_mode() == "files")
                    .item("Edit Both Sides", "edit")
                    .checked(self.editing.visible)
                    .enabled(text)
                    .item("Unified Diff", "unified")
                    .checked(self.editing.unified)
                    .enabled(text)
                    .item("Previous Change", "previous")
                    .keyed_as("find-previous")
                    .enabled(changes)
                    .item("Next Change", "next")
                    .keyed_as("find-again")
                    .enabled(changes)
                    .item("Previous Page", "page-prev")
                    .enabled(self.lines().is_some_and(|l| l.binary && l.page > 0))
                    .item("Next Page", "page-next")
                    .enabled(self.lines().is_some_and(|l| l.binary && l.page + files::PAGE < l.sizes[0].max(l.sizes[1])))
                    .separator()
                    .item("Show Line Numbers", "numbers")
                    .checked(self.editing.show_numbers)
                    .item("Fold Unchanged Lines", "fold")
                    .checked(self.editing.folded)
                    .enabled(text)
                    .item("Synchronize Scrolling", "sync-scroll")
                    .checked(self.editing.linked)
                    .item("Syntax Highlighting", "syntax")
                    .checked(!self.filters.plain)
                    .item("Highlight Whole Words", "words")
                    .checked(self.filters.words)
                    .item("Ignore Whitespace", "ignore-spaces")
                    .checked(self.filters.spaces)
                    .item("Ignore Case", "ignore-case")
                    .checked(self.filters.case)
                    .item("Ignore Line Endings", "ignore-endings")
                    .checked(self.filters.endings);
            }
            Mode::Folders => {
                let inspect = idle && self.selected().is_some_and(|r| r.can_open());
                view = view
                    .item("Differences Only", "changes-only")
                    .checked(self.changes_only)
                    .item("Compare as Files", "inspect-files")
                    .enabled(inspect)
                    .item("Compare as Images", "inspect-images")
                    .enabled(inspect);
            }
            Mode::Images => {
                for (name, cmd) in [("Side by Side", "images"), ("Reveal", "reveal"), ("Overlay", "overlay"), ("Blink", "blink"), ("Difference", "difference")] {
                    view = view.item(name, cmd).checked(self.display_mode() == cmd);
                }
                view = view
                    .separator()
                    .item("Zoom In", "zoom-in")
                    .item("Zoom Out", "zoom-out")
                    .item("Fit Images", "zoom-fit")
                    .item("Previous Region", "previous")
                    .keyed_as("find-previous")
                    .item("Next Region", "next")
                    .keyed_as("find-again")
                    .item("Copy Left Image", "copy-image-left")
                    .item("Copy Right Image", "copy-image-right");
            }
        }
        view = view
            .separator()
            .item("Inspector", "inspector")
            .checked(self.has_part("ComparisonInspector") && self.inspector.pane.showing())
            .enabled(self.has_part("ComparisonInspector"))
            .item("Refresh Automatically", "automatic")
            .checked(self.auto_refresh);
        let merge = if self.mode == Mode::Folders {
            Menu::new("Synchronize")
                .item("Preview Left to Right…", "sync-right")
                .enabled(idle && self.report.is_some())
                .item("Preview Right to Left…", "sync-left")
                .enabled(idle && self.report.is_some())
        } else {
            let change = idle && self.aligned() && self.lines().and_then(|l| l.range_at(self.current_row())).is_some();
            let pending = idle && d.and_then(|d| d.merge.as_ref()).is_some_and(|m| m.remaining() > 0);
            Menu::new("Merge")
                .item("Copy Change to Left", "copy-left")
                .enabled(change && editable(0))
                .item("Copy Change to Right", "copy-right")
                .enabled(change && editable(1))
                .separator()
                .item("Choose Common Ancestor…", "choose-base")
                .enabled(clean && text)
                .item("Merge from Git Base", "git-base")
                .enabled(clean && text && d.is_some_and(|d| d.revisions.iter().any(|s| !s.is_empty())))
                .item("Use Left", "resolve-left")
                .enabled(pending)
                .item("Use Right", "resolve-right")
                .enabled(pending)
                .item("Use Both", "resolve-both")
                .enabled(pending)
                .item("Use Base", "resolve-base")
                .enabled(pending)
                .item("Save Result…", "save-result")
                .enabled(editable(2))
                .separator()
                .item("Apply Patch…", "patch")
                .enabled(editable(side))
                .item("Export Patch…", "export")
                .enabled(idle && text)
        };
        let menus = if self.mode == Mode::Images { vec![file, edit, view] } else { vec![file, edit, view, merge] };
        olo_kit::menu::with_command_profile(menus, "olo.compare")
    }

    fn edit_clipboard(&mut self, command: &str, cx: &mut Cx<Self>) {
        let side = self.editing.focused(cx);
        let Some(d) = &self.editing.draft else { return };
        if matches!(command, "cut" | "paste") && !(self.editing.visible && d.editable(side)) {
            return;
        }
        match command {
            "copy" | "cut" => {
                let range = self.editing.editors[side].selection();
                let Some(text) = d.text[side].get(range.clone()).filter(|s| !s.is_empty()) else { return };
                let html = format!("<pre>{}</pre>", text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"));
                clipboard::write(ClipboardItem::new_string(text.to_string()).and_data("text/html", html.into_bytes()));
                if command == "cut" && self.editing.change(side, range, "", Change::Cut).is_ok() {
                    self.show_changes(cx);
                }
            }
            "paste" => editor::edit(self, side, Edit::Paste, cx),
            _ => {
                self.select_view("edit", cx);
                self.publish_mode(cx);
                editor::edit(self, side, Edit::SelectAll, cx);
            }
        }
    }

    pub(super) fn perform(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if matches!(command, "new-window" | "new" | "close" | "quit") {
            return false;
        }
        if command == "stop" && !self.confirming {
            if self.writing {
                self.stop.store(true, Ordering::Relaxed);
                self.progress = Some(tr!("Stopping…").into());
            } else {
                let partial = self.progress.is_some() && self.mode == Mode::Folders && self.watcher.is_none();
                self.cancel(cx);
                if partial {
                    self.report = None;
                }
                self.notice = Some(tr!("Stopped").into());
            }
            cx.invalidate();
            return true;
        }
        if self.review.is_some() {
            if command == "approve" {
                self.approve(cx);
            } else if command == "cancel-preview" && !self.confirming {
                self.review = None;
                if self.editing.draft.is_some() && !self.aligned() {
                    self.rediff(cx);
                }
                cx.invalidate();
            }
            return true;
        }
        if !self.idle() {
            return false;
        }
        if self.inspector.field_command(command, cx) {
            return true;
        }
        if self.composing(cx) {
            return false;
        }
        let side = self.editing.focused(cx);
        let active = if self.editing.merging() { 2 } else { side };
        match command {
            "files" | "folders" | "edit" | "merge" | "unified" | "images" | "overlay" | "reveal" | "blink" | "difference" => {
                self.select_view(command, cx);
                self.publish_mode(cx);
            }
            "choose-left" | "open" => self.choose(Purpose::Side(0), cx),
            "choose-right" => self.choose(Purpose::Side(1), cx),
            "swap" if self.clean(cx) && self.ready() => {
                if let Some(mut refs) = self.git_revisions() {
                    let mut pair = self.paths.clone();
                    pair.swap(0, 1);
                    refs.swap(0, 1);
                    self.compare_git(pair, refs, Some(self.current_row()), cx);
                } else {
                    self.paths.swap(0, 1);
                    self.refresh(cx);
                }
            }
            "refresh" => self.refresh(cx),
            "git" => self.choose(Purpose::Git, cx),
            "git-compare" => {
                if let Some(path) = self.inspector.repo_file.clone() {
                    self.compare_git([path.clone(), path], self.inspector.revisions(cx), None, cx);
                }
            }
            "git-base" => self.begin_merge(None, cx),
            "choose-base" if self.aligned() => self.choose(Purpose::Ancestor, cx),
            "patch" => self.choose(Purpose::ApplyPatch(side), cx),
            "export" => self.choose(Purpose::Export, cx),
            "session-open" => self.choose(Purpose::SessionOpen, cx),
            "session-save" if self.can_save_session(cx) => self.choose(Purpose::SessionSave, cx),
            "save" | "save-as" => self.save(active, command == "save-as", cx),
            "save-left" => self.save(0, false, cx),
            "save-right" => self.save(1, false, cx),
            "save-result" => self.save(2, true, cx),
            "discard" if self.editing.dirty() => self.discard(false, cx),
            "history" => self.inspector.show(Section::History),
            "options" => self.inspector.show(Section::Options),
            "dismiss" => self.notice = None,
            "inspector" => self.inspector.pane.toggle(),
            "hide-inspector" => self.inspector.pane.set_collapsed(true),
            "automatic" => {
                self.auto_refresh = !self.auto_refresh;
                self.watch(cx);
            }
            "undo" => {
                self.travel(self.editing.history.cursor.saturating_sub(1), cx);
            }
            "redo" => {
                self.travel(self.editing.history.cursor + 1, cx);
            }
            "copy" if self.mode == Mode::Images => self.copy_image(0, cx),
            "copy-image-left" | "copy-image-right" => self.copy_image(usize::from(command.ends_with("right")), cx),
            "cut" | "copy" | "paste" | "select-all" => self.edit_clipboard(command, cx),
            "copy-left" | "copy-right" => {
                if let Err(why) = self.copy_change(usize::from(command == "copy-right"), self.current_row(), cx) {
                    self.notice = Some(why);
                }
            }
            "resolve-left" | "resolve-right" | "resolve-base" | "resolve-both" => {
                let choice = match command {
                    "resolve-left" => Choice::Left,
                    "resolve-right" => Choice::Right,
                    "resolve-base" => Choice::Base,
                    _ => Choice::Both,
                };
                if let Err(why) = self.editing.resolve(choice) {
                    self.notice = Some(why);
                } else {
                    self.changed_text(cx);
                }
            }
            "previous" | "next" if self.mode == Mode::Images => self.region(command == "next", cx),
            "zoom-in" | "zoom-out" | "zoom-fit" => self.zoom(command, cx),
            "previous" | "next" => self.step(command == "next", cx),
            "page-prev" | "page-next" => {
                if let Some(lines) = self.lines().filter(|l| l.binary) {
                    let page = if command == "page-prev" { lines.page.saturating_sub(files::PAGE) } else { lines.page + files::PAGE };
                    if page < lines.sizes[0].max(lines.sizes[1]) {
                        self.read(None, Some(page), cx);
                    }
                }
            }
            "numbers" => self.editing.show_numbers = !self.editing.show_numbers,
            "fold" => {
                let row = self.current_row();
                self.select_view("files", cx);
                self.editing.folded = !self.editing.folded;
                self.go(row, cx);
                self.publish_mode(cx);
            }
            "sync-scroll" => self.editing.linked = !self.editing.linked,
            "apply-options" if self.mode == Mode::Files => {
                // Keep the current comparison and its settings until we
                // have a valid pattern and the new alignment is ready.
                let mut next = self.filters.clone();
                self.inspector.filters(&mut next, self.mode, cx);
                let pair = self.editing.draft.as_ref().map(crate::editor::Draft::pair);
                let paths = self.paths.clone();
                self.background(
                    tr!("Aligning lines…"),
                    move |stop, _| {
                        let lines = if let Some(pair) = pair {
                            Some(files::analyze(pair, &paths, &next, stop)?)
                        } else {
                            next.expression()?;
                            None
                        };
                        Ok((next, lines))
                    },
                    |v, (filters, lines), cx| {
                        v.filters = filters;
                        if let Some(lines) = lines {
                            v.accept_analysis(v.editing.generation, Ok(lines), cx);
                        }
                    },
                    cx,
                );
            }
            "syntax" | "words" | "ignore-spaces" | "ignore-case" | "ignore-endings" | "apply-options" => {
                match command {
                    "syntax" => self.filters.plain = !self.filters.plain,
                    "words" => self.filters.words = !self.filters.words,
                    "ignore-spaces" => self.filters.spaces = !self.filters.spaces,
                    "ignore-case" => self.filters.case = !self.filters.case,
                    "ignore-endings" => self.filters.endings = !self.filters.endings,
                    _ => self.inspector.filters(&mut self.filters, self.mode, cx),
                }
                if self.mode == Mode::Folders {
                    self.refresh(cx);
                } else {
                    self.rediff(cx);
                }
            }
            "changes-only" => {
                self.changes_only = !self.changes_only;
                if self.changes_only && self.selected().is_some_and(|row| row.status == crate::Status::Same) {
                    self.list = ListModel::new(false);
                }
            }
            "inspect" => self.inspect(None, cx),
            "inspect-files" => self.inspect(Some(Mode::Files), cx),
            "inspect-images" => self.inspect(Some(Mode::Images), cx),
            "sync-left" | "sync-right" => self.sync(usize::from(command == "sync-left"), cx),
            _ => return false,
        }
        cx.invalidate();
        true
    }
}
