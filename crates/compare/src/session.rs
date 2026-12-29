//! A saved comparison holds references and view settings. A crash copy
//! holds edits without references. A private upgrade keeps both.

use olo_kit::{Cx, WindowCx, tr, widgets::alert::open_protected_alert_over};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::{
    Event, Filters, FolderVisit, Mode, Report, Update, Workspace,
    editor::{Change, Draft},
    engine, images,
    merge::Choice,
};

fn path_name(p: &Path) -> String {
    p.to_str().map_or_else(|| olo_kit::files::file_uri(p), str::to_owned)
}

fn saved_path(value: &Value) -> Option<PathBuf> {
    let s = value.as_str()?;
    if s.len() > 3 * 4096 + 7 || s.contains('\0') {
        return None;
    }
    let p = if s.starts_with("file:///") && !s.contains(['\r', '\n']) { olo_kit::files::uri_list_paths(s).pop()? } else { PathBuf::from(s) };
    (s.is_empty() || (p.is_absolute() && p.as_os_str().len() < 4096 && !p.components().any(|c| c == Component::ParentDir))).then_some(p)
}

fn saved_paths(value: &Value) -> Option<[PathBuf; 2]> {
    Some([saved_path(&value[0])?, saved_path(&value[1])?])
}

fn draft(value: &Value) -> Option<Draft> {
    let d = Draft::deserialize(value).ok()?;
    d.valid().then_some(d)
}

impl Workspace {
    pub fn layout_preferences(&self) -> Value {
        json!({"sidebar":self.inspector.pane.width(),"collapsed":self.inspector.pane.collapsed(),"section":self.inspector.section})
    }

    pub fn restore_layout_preferences(&mut self, state: &Value, cx: &mut Cx<Self>) {
        self.inspector.section = serde_json::from_value(state["section"].clone()).unwrap_or_default();
        let width = state["sidebar"].as_f64().map(|n| (n as f32).clamp(228., 512.));
        self.inspector.pane.clone().restored(width, state["collapsed"] != false);
        cx.invalidate();
    }

    pub fn document_paths(&self) -> Vec<PathBuf> {
        if self.report.is_none() && self.editing.draft.is_none() {
            return vec![];
        }
        let mut paths = self.paths.iter().filter(|p| p.is_absolute()).cloned().collect::<Vec<_>>();
        paths.dedup();
        paths.extend(self.editing.ancestor.iter().cloned());
        paths
    }

    pub fn session_blocked(&self, cx: &WindowCx) -> bool {
        self.writing || self.confirming || self.review.is_some() || self.composing(cx) || self.editing.dirty()
    }

    pub fn distraction_free(&mut self, enabled: bool, cx: &mut Cx<Self>) {
        self.distraction_free = enabled;
        cx.invalidate();
    }

    pub fn recovery_revision(&self, _: &WindowCx) -> Option<u64> {
        self.editing.dirty().then_some(self.revision)
    }

    pub fn recovery(&self, _: &WindowCx) -> Box<dyn FnOnce() -> Value + Send> {
        let d = self.editing.draft.clone();
        Box::new(move || {
            let Some(mut d) = d else { return Value::Null };
            d.versions = [None; 3];
            d.revisions = Default::default();
            json!({"version":1,"copy":d})
        })
    }

    pub fn recover(&mut self, state: &Value, cx: &mut Cx<Self>) -> bool {
        if !self.clean(cx) || state["version"] != 1 {
            return false;
        }
        let Some(mut d) = draft(&state["copy"]) else { return false };
        d.versions = [None; 3];
        d.revisions = Default::default();
        if d.merge.is_some() {
            d.modified = [false, false, true];
        } else if !d.modified[0] && !d.modified[1] {
            d.modified = [true, true, false];
        }
        self.reset(cx);
        self.mode = Mode::Files;
        self.paths = Default::default();
        self.folders = None;
        self.inspector.repo_file = None;
        self.inspector.branches.clear();
        self.editing.install(d);
        self.editing.visible = true;
        self.editing.follow_conflict();
        self.rediff(cx);
        self.publish_mode(cx);
        true
    }

    pub(super) fn session_data(&self) -> Value {
        let revisions = self.editing.draft.as_ref().map(|d| &d.revisions);
        json!({
            "format":1,"mode":self.display_mode(),
            "paths":self.paths.each_ref().map(|p|path_name(p)),
            "base":self.editing.ancestor.as_deref().map(path_name),"revisions":revisions,
            "compare":self.report.is_some() || self.progress.is_some(),
            "selection":self.current_row(),"changesOnly":self.changes_only,
            "folded":self.editing.folded,"numbers":self.editing.show_numbers,"linked":self.editing.linked,
            "filters":self.filters,"image":self.image,"auto":self.auto_refresh,
            "sidebar":self.inspector.pane.width(),"collapsed":self.inspector.pane.collapsed(),"section":self.inspector.section,
        })
    }

    pub fn snapshot(&self, _: &WindowCx) -> Value {
        let mut state = self.session_data();
        state["folders"] = json!(self.folders.as_ref().map(|v| v.paths.each_ref().map(|p| path_name(p))));
        if self.editing.dirty() || self.editing.merging() || self.editing.history.count() > 0 {
            state["draft"] = json!(&self.editing.draft);
            state["editing"] = self.editing.handoff();
            state["output"] = json!(self.editing.output.as_deref().map(path_name));
        }
        state
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        if !self.clean(cx) {
            return;
        }
        self.restore_state(state, true, cx);
    }

    fn restore_state(&mut self, state: &Value, private: bool, cx: &mut Cx<Self>) {
        self.reset(cx);
        let mode = state["mode"].as_str().unwrap_or("files");
        self.mode = Mode::parse(mode);
        self.paths = saved_paths(&state["paths"]).unwrap_or_default();
        self.folders = private.then(|| saved_paths(&state["folders"])).flatten().map(|paths| {
            let selected = self.paths.iter().find_map(|p| paths.iter().find_map(|root| p.strip_prefix(root).ok())).map(Path::to_owned);
            FolderVisit { paths, selected }
        });
        self.editing.ancestor = saved_path(&state["base"]).filter(|p| p.is_absolute());
        self.editing.folded = state["folded"] == true;
        self.editing.show_numbers = state["numbers"] != false;
        self.editing.linked = state["linked"] != false;
        self.editing.visible = mode == "edit";
        self.editing.unified = mode == "unified";
        self.merge_requested = mode == "merge";
        self.image = serde_json::from_value(state["image"].clone()).unwrap_or_default();
        self.image.kind = if state["difference"] == true { images::Display::Difference } else { images::Display::parse(mode) };
        self.image.validate();
        self.auto_refresh = state["auto"] != false;
        self.changes_only = state["changesOnly"] == true;
        self.filters = serde_json::from_value::<Filters>(state["filters"].clone()).unwrap_or_default();
        self.inspector.set_filters(&self.filters, cx);
        self.restore_layout_preferences(state, cx);
        let selected = state["selection"].as_u64().and_then(|n| n.try_into().ok());
        if private && !state["draft"].is_null() {
            if let Some(d) = draft(&state["draft"]) {
                self.editing.visible |= d.merge.is_some();
                self.editing.output = saved_path(&state["output"]).filter(|p| p.is_absolute());
                let versions = d.versions;
                self.editing.install(d);
                self.editing.follow_conflict();
                self.editing.restore_handoff(&state["editing"]);
                self.rediff(cx);
                self.watch_inputs(Some(versions), cx);
            } else {
                self.problem = Some(tr!("Couldn’t restore this working copy.").into());
            }
        } else if state["compare"] == true && self.ready() {
            let refs = serde_json::from_value::<[String; 2]>(state["revisions"].clone()).unwrap_or_default();
            if self.mode == Mode::Files && refs.iter().any(|s| !s.is_empty()) {
                self.compare_git(self.paths.clone(), refs, Some(selected.unwrap_or(0)), cx);
            } else {
                self.start(selected, cx);
            }
        }
        // A private restore runs before the host attaches its script. Its
        // selected mode is restored by that same window handoff.
        if !private {
            self.publish_mode(cx);
        }
        cx.invalidate();
    }

    pub(super) fn read_session(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        if !self.clean(cx) {
            return;
        }
        self.background(
            tr!("Opening comparison…"),
            move |_, _| {
                let data = olo_files::file::read_bounded(engine::open(&path)?, 96 << 10).map_err(|e| e.to_string())?;
                let state: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
                let invalid = || tr!("Choose a valid saved comparison.").to_owned();
                let paths = saved_paths(&state["paths"]).ok_or_else(invalid)?;
                if state["format"] != 1 || !state["compare"].is_boolean() || state["paths"].as_array().is_none_or(|p| p.len() != 2) || paths.iter().any(|p| !p.is_absolute()) {
                    return Err(invalid());
                }
                let mut names = paths.iter().map(|p| crate::write::display_path(p)).collect::<Vec<_>>();
                if !state["base"].is_null() {
                    let base = saved_path(&state["base"]).filter(|p| p.is_absolute()).ok_or_else(invalid)?;
                    names.push(crate::write::display_path(&base));
                }
                let revisions = if state["revisions"].is_null() { Default::default() } else { serde_json::from_value::<[String; 2]>(state["revisions"].clone()).map_err(|_| invalid())? };
                if revisions.iter().any(|s| !s.is_empty()) {
                    if Mode::parse(state["mode"].as_str().unwrap_or("files")) != Mode::Files {
                        return Err(invalid());
                    }
                    for r in revisions {
                        if r.len() > 256 || r.trim() != r || r.chars().any(char::is_control) {
                            return Err(invalid());
                        }
                        names.push(if r.is_empty() { tr!("Working tree").to_owned() } else { format!("Git · {r}") });
                    }
                }
                Ok((state, names.join("\n")))
            },
            |v, (state, names), cx| {
                let owner = cx.doer();
                let task = v.task;
                v.confirming = true;
                open_protected_alert_over(cx.window_id(), tr!("Open these comparison inputs?"), "warning", &names, &["Open", "Cancel"], move |answer| {
                    let mut state = state.clone();
                    owner.run(move |v, cx| {
                        if v.task == task {
                            v.confirming = false;
                            if answer == Some(0) {
                                // Older versions could save both paths after
                                // a failed refresh with compare set to false.
                                // Retry only the pair approved in this window.
                                state["compare"] = Value::Bool(true);
                                v.restore_state(&state, false, cx);
                            }
                            cx.invalidate();
                        }
                    });
                });
            },
            cx,
        );
    }

    pub(super) fn unwatch(&mut self) {
        self.watch_generation += 1;
        self.refresh_pending = false;
        self.watcher = None;
    }

    pub(super) fn watch(&mut self, cx: &mut Cx<Self>) {
        self.watch_inputs(None, cx);
    }

    fn watch_inputs(&mut self, restored: Option<[Option<crate::files::Version>; 3]>, cx: &mut Cx<Self>) {
        self.unwatch();
        if (!self.auto_refresh && restored.is_none()) || !self.ready() || (self.report.is_none() && self.editing.draft.is_none()) {
            return;
        }
        let automatic = self.auto_refresh;
        let generation = self.watch_generation;
        let roots = self.paths.clone();
        let base = self.editing.ancestor.clone();
        let base_version = self.editing.ancestor_version;
        let merging = self.editing.merging();
        let output = self.editing.output.clone();
        let rows = if let Some(Report::Folders(rows)) = &self.report { Some(rows.clone()) } else { None };
        let owner = cx.messenger();
        cx.work(
            move || {
                let mut paths = std::collections::BTreeSet::from(roots.clone());
                if let Some(base) = &base {
                    paths.insert(base.clone());
                }
                if let Some(output) = &output {
                    paths.insert(output.clone());
                }
                if let Some(rows) = rows {
                    for row in rows.iter() {
                        if matches!(row.status, crate::Status::Special | crate::Status::Unreadable | crate::Status::SkippedLink) {
                            continue;
                        }
                        for i in 0..2 {
                            if row.versions[i].is_none() {
                                continue;
                            }
                            let mut p = if row.sizes[i].is_some() { row.path.parent() } else { Some(row.path.as_path()) };
                            while let Some(dir) = p {
                                let path = roots[i].join(dir);
                                if paths.contains(&path) || !engine::pin(&path).and_then(|f| f.metadata()).is_ok_and(|m| m.is_dir()) {
                                    break;
                                }
                                paths.insert(path);
                                p = dir.parent();
                            }
                        }
                    }
                }
                let watch = if automatic {
                    olo_kit::watch::watch(paths, move |_| {
                        owner.send(Update(generation, Event::External));
                    })
                } else {
                    None
                };
                // A file can change while an upgrade has no watchers.
                // Keep the restored edits and both directions of Undo.
                let changed = restored.is_some_and(|versions| {
                    let current = |path: &Path| engine::pin(path).and_then(|f| f.metadata()).ok().filter(|m| m.is_file()).map(|m| crate::files::Version::of(&m));
                    // Older handoffs have no ancestor version. They can still
                    // tell us if the common ancestor has gone missing.
                    let changed_base = merging && base.as_deref().is_some_and(|p| current(p).is_none_or(|now| base_version.is_some_and(|old| old != now)));
                    changed_base || roots.iter().chain(output.iter()).zip(versions).any(|(path, version)| version.is_some_and(|expected| current(path) != Some(expected)))
                });
                (watch, changed)
            },
            move |(watch, changed)| Update(generation, Event::Watching(watch, changed)),
        );
    }

    pub(super) fn can_auto_refresh(&self, cx: &WindowCx) -> bool {
        // Undo can leave the only copy of an edit in Redo. Only an
        // explicit Compare Again may replace that text with disk contents.
        self.auto_refresh && self.clean(cx) && !self.editing.merging() && self.editing.history.redo_name().is_none()
    }

    pub(super) fn warn_disk_change(&mut self) {
        let message = if self.editing.history.redo_name().is_some() {
            tr!("The files changed on disk. Use Redo, then Save As before Compare Again.")
        } else {
            tr!("The files changed on disk. Save a copy before refreshing.")
        };
        if self.notice.as_deref() != Some(message) {
            self.notice = Some(message.into());
        }
    }

    pub(super) fn changed_on_disk(&mut self, cx: &mut Cx<Self>) {
        if self.refresh_pending {
            return;
        }
        self.refresh_pending = true;
        self.stale = true;
        let generation = self.watch_generation;
        cx.after_do(Duration::from_millis(180), move |v, cx| {
            if generation != v.watch_generation {
                return;
            }
            v.refresh_pending = false;
            if !v.stale {
                return;
            }
            if v.can_auto_refresh(cx) {
                v.refresh(cx);
            } else {
                v.warn_disk_change();
                cx.invalidate();
            }
        });
    }

    /// A user can switch panes or navigate to another conflict while an
    /// approval is on screen. Bind it to the current comparison and ranges.
    pub fn agent_revision(&self, cx: &WindowCx) -> u64 {
        let job = (self.task, self.revision, self.idle(), self.stale, self.editing.generation, self.editing.pending.is_some());
        let draft = self.editing.draft.as_ref();
        let inputs = (&self.paths, &self.editing.ancestor, draft.map(|d| &d.revisions));
        let selection = (self.editing.focused(cx), self.editing.active, self.editing.editors.each_ref().map(|e| e.selection()));
        let conflict = draft.and_then(|d| d.merge.as_ref()).map(|m| m.selected);
        let view = (self.display_mode(), self.list.selected_row(), self.current_row(), self.lines().map(|l| l.page), self.changes_only);
        let image = (self.image.threshold, self.image.region, self.image.probe);
        olo_kit::style::key((job, inputs, selection, conflict, view, image)) & ((1_u64 << 53) - 1)
    }

    /// Only the permission-checked host calls this. It never forwards a
    /// command name to a menu, opens a path or accepts a write preview.
    pub fn agent_document(&mut self, request: &Value, cx: &mut Cx<Self>) -> Result<Value, String> {
        let invalid = || tr!("Choose a valid operation and text range.").to_owned();
        let index = |k: &str| request[k].as_u64().and_then(|n| usize::try_from(n).ok());
        if request["action"] == "edit" {
            if !self.idle() || self.composing(cx) {
                return Err(tr!("Finish the current operation first.").into());
            }
            if request.get("revision").is_some_and(|n| n.as_u64() != Some(self.agent_revision(cx))) {
                return Err(tr!("This comparison changed. Read it again.").into());
            }
            if request.get("side").is_some() && !index("side").is_some_and(|s| s <= 2) {
                return Err(invalid());
            }
            let side = || index("side").filter(|&s| s <= 2).ok_or_else(invalid);
            match request["op"].as_str().ok_or_else(invalid)? {
                "undo" | "redo" => {
                    let at = self.editing.history.cursor;
                    let target = if request["op"] == "undo" { at.saturating_sub(1) } else { at + 1 };
                    if !self.travel(target, cx) {
                        return Err(invalid());
                    }
                }
                "copy-change" => {
                    let hunk = index("change").ok_or_else(invalid)?;
                    let row = self.lines().and_then(|l| l.hunks.get(hunk)).copied().ok_or_else(invalid)?;
                    self.copy_change(side()?, row, cx)?;
                }
                "replace" => {
                    let text = request["text"].as_str().filter(|s| s.len() <= 64 << 10).ok_or_else(invalid)?;
                    let range = index("start").ok_or_else(invalid)?..index("end").ok_or_else(invalid)?;
                    self.editing.change(side()?, range, text, Change::Replace)?;
                    self.changed_text(cx);
                }
                "resolve" => {
                    let choice = match request["choice"].as_str() {
                        Some("left") => Choice::Left,
                        Some("right") => Choice::Right,
                        Some("both") => Choice::Both,
                        Some("base") => Choice::Base,
                        _ => return Err(invalid()),
                    };
                    let merge = self.editing.draft.as_mut().and_then(|d| d.merge.as_mut()).ok_or_else(invalid)?;
                    let conflict = index("conflict").filter(|&n| merge.conflicts.get(n).is_some_and(|c| !c.resolved)).ok_or_else(invalid)?;
                    Arc::make_mut(merge).selected = conflict;
                    self.editing.resolve(choice)?;
                    self.changed_text(cx);
                }
                _ => return Err(invalid()),
            }
        } else if request["action"] != "inspect" {
            return Err(invalid());
        }
        let start = index("start").unwrap_or(0);
        let n = index("count").unwrap_or(12).clamp(1, 64);
        let mut out = json!({"mode":self.display_mode(),"revision":self.agent_revision(cx),"dirty":self.editing.dirty(),
            "busy":!self.idle() || self.editing.pending.is_some(),"undo":self.editing.history.undo_name(),"redo":self.editing.history.redo_name()});
        if let Some(d) = &self.editing.draft {
            let side = index("side").unwrap_or(self.editing.active);
            if side > 2 {
                return Err(invalid());
            }
            let text = &d.text[side];
            out["side"] = json!(side);
            out["bytes"] = json!(text.len());
            let lo = text.floor_char_boundary(start.min(text.len()));
            let hi = text.floor_char_boundary(lo.saturating_add(index("bytes").unwrap_or(4096).min(16 << 10)).min(text.len()));
            out["start"] = json!(lo);
            out["text"] = json!(&text[lo..hi]);
            out["writable"] = json!([0, 1, 2].map(|i| d.editable(i)));
            out["operations"] = json!(["replace", "copy-change", "resolve", "undo", "redo"]);
            if let Some(m) = &d.merge {
                out["conflicts"] = json!(
                    m.conflicts
                        .iter()
                        .enumerate()
                        .skip(index("conflict").unwrap_or(0))
                        .take(n)
                        .map(|(index, c)| json!({
                            "index":index,"start":c.result.start,"end":c.result.end,"resolved":c.resolved
                        }))
                        .collect::<Vec<_>>()
                );
                out["remaining"] = json!(m.remaining());
            }
            if let Some(l) = self.lines().filter(|_| self.aligned()) {
                out["totalChanges"] = json!(l.ranges.len());
                out["changes"] = json!(l.ranges.iter().enumerate().skip(index("change").unwrap_or(0)).take(n).map(|(index, r)| json!({"index":index,"left":r[0],"right":r[1]})).collect::<Vec<_>>());
            }
        } else {
            match &self.report {
                Some(Report::Files(lines)) => {
                    out["firstDifference"] = json!(lines.first_byte);
                    out["page"] = json!(lines.page);
                    out["rows"] = json!(lines.rows.iter().skip(start).take(n).map(|row| row.cells.each_ref().map(|c| c.as_ref().map(|c| c.text.as_str()))).collect::<Vec<_>>());
                }
                Some(Report::Folders(rows)) => {
                    out["count"] = json!(rows.len());
                    out["items"] = json!(
                        rows.iter()
                            .skip(start)
                            .take(n)
                            .map(|e| json!({"path":e.path.to_string_lossy().chars().take(512).collect::<String>(),"status":format!("{:?}",e.status),"sizes":e.sizes}))
                            .collect::<Vec<_>>()
                    );
                }
                Some(Report::Images(images)) => {
                    out["dimensions"] = json!(images.extent);
                    out["changed"] = json!(images.changed);
                    out["regions"] = json!(images.regions.iter().skip(start).take(n).collect::<Vec<_>>());
                    if let (Some(x), Some(y)) = (index("x"), index("y"))
                        && x < images.extent.0 as usize
                        && y < images.extent.1 as usize
                    {
                        out["rgba"] = json!(images.originals.each_ref().map(|p| p.get_pixel_checked(x as u32, y as u32).map(|p| p.0)));
                    }
                }
                None => {}
            }
        }
        Ok(out)
    }
}
