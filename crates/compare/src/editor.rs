//! Native text buffers. Changes are reversible byte edits on UTF-8 boundaries.
//! The aligned list and the editors read the same working copies.

use std::{
    borrow::Cow,
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    Cx, Element, FontWeight, IntoElement as _, ParentElement as _, Styled as _, WindowCx, div,
    editor::{self, Document, Editor, EditorHost, Options, Paragraph, Span},
    metrics as m, palette, style, theme, tr,
    widgets::{ListModel, StringView},
};
use serde::{Deserialize, Serialize};

use crate::{
    Event, Report, Update, Workspace,
    files::{self, Lines, Version},
    merge::{Choice, Merge},
};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Draft {
    pub text: [Arc<String>; 3],
    pub merge: Option<Arc<Merge>>,
    pub versions: [Option<Version>; 3],
    pub modified: [bool; 3],
    pub revisions: [String; 2],
}

impl Draft {
    pub fn pair(&self) -> [Arc<String>; 2] {
        [self.text[0].clone(), self.text[1].clone()]
    }
    pub fn valid(&self) -> bool {
        // A typed line can grow past the comparison limit. It must
        // still be possible to recover the text and save a copy.
        self.text.iter().all(|t| t.len() <= 12 << 20 && !t.contains('\0') && t.split_inclusive('\n').take(150_001).count() <= 150_000)
            && self.merge.as_ref().is_none_or(|m| {
                m.valid(&self.text[2]) && m.conflicts.len() <= 10_000 && m.conflicts.iter().all(|c| (0..2).all(|i| self.text[i].get(c.sources[i].clone()) == Some(c.versions[i].as_str())))
            })
    }
    pub fn editable(&self, side: usize) -> bool {
        if let Some(merge) = &self.merge { side == 2 && merge.remaining() == 0 } else { side < 2 && self.revisions[side].is_empty() }
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) enum Change {
    Typing,
    Cut,
    ApplyPatch,
    CopyLeft,
    CopyRight,
    Resolve,
    Replace,
}

impl Change {
    fn label(self) -> &'static str {
        match self {
            Self::Typing => "Typing",
            Self::Cut => "Cut",
            Self::ApplyPatch => "Apply Patch",
            Self::CopyLeft => "Copy to Left",
            Self::CopyRight => "Copy to Right",
            Self::Resolve => "Resolve Conflict",
            Self::Replace => "Replace Text",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Step {
    name: Change,
    side: usize,
    start: usize,
    before: String,
    after: String,
    prior: u64,
    revision: u64,
    resolution: Option<(usize, usize)>,
}

impl Step {
    fn cost(&self) -> usize {
        self.before.len() + self.after.len()
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct History {
    steps: Vec<Step>,
    pub cursor: usize,
    head: [u64; 3],
    saved: [u64; 3],
    serial: u64,
    #[serde(skip)]
    last_typed: Option<Instant>,
}

impl History {
    pub fn count(&self) -> usize {
        self.steps.len()
    }
    pub fn name(&self, row: usize) -> Option<&'static str> {
        self.steps.get(row).map(|s| s.name.label())
    }
    pub fn undo_name(&self) -> Option<&'static str> {
        self.cursor.checked_sub(1).and_then(|r| self.name(r))
    }
    pub fn redo_name(&self) -> Option<&'static str> {
        self.name(self.cursor)
    }
    pub fn saved(&mut self, side: usize) {
        self.saved[side] = self.head[side];
    }
    pub fn applies_to(&self, previous: &[Option<Version>; 3], draft: &Draft) -> bool {
        self.steps.iter().all(|s| previous[s.side].is_some() && previous[s.side] == draft.versions[s.side])
    }
    pub fn recovered(&mut self, draft: &Draft) {
        for side in 0..3 {
            if draft.modified[side] {
                self.saved[side] = u64::MAX;
            }
        }
    }
    fn limit(draft: &Draft) -> usize {
        // Leave room for both sources and all three conflict alternatives
        // in the private 64 MiB upgrade record.
        if draft.merge.is_some() { 18 << 20 } else { 32 << 20 }
    }

    fn valid(&self, draft: &Draft) -> bool {
        self.steps.len() <= 160
            && self.cursor <= self.steps.len()
            && self.serial < u64::MAX / 2
            && self.steps.iter().map(Step::cost).sum::<usize>() <= Self::limit(draft)
            && (0..3).all(|i| self.head[i] <= self.serial && (self.head[i] != self.saved[i]) == draft.modified[i])
            && self.steps.iter().all(|s| {
                let target = if let Some(merge) = &draft.merge {
                    s.side == 2 && s.resolution.is_none_or(|(a, b)| a < merge.conflicts.len() && b < merge.conflicts.len())
                } else {
                    s.side < 2 && draft.editable(s.side) && s.resolution.is_none()
                };
                target
                    && s.start <= 12 << 20
                    && s.revision <= self.serial
                    && s.prior < s.revision
                    && !s.before.contains('\0')
                    && !s.after.contains('\0')
                    && (s.name == Change::Resolve) == s.resolution.is_some()
            })
    }

    fn apply(&mut self, draft: &mut Draft, side: usize, range: Range<usize>, replacement: &str, name: Change, merge: Option<Arc<Merge>>) {
        let current = &mut draft.text[side];
        let before = current[range.clone()].to_owned();
        if before == replacement && merge.is_none() {
            return;
        }
        Arc::make_mut(current).replace_range(range.clone(), replacement);
        self.steps.truncate(self.cursor);
        let resolution = merge.and_then(|next| {
            let selected = next.selected;
            draft.merge.replace(next).map(|prev| (prev.selected, selected))
        });
        self.serial += 1;
        let previous = std::mem::replace(&mut self.head[side], self.serial);
        draft.modified[side] = true;
        // As in StyledEdit, the first letter typed over a selection
        // starts a word. Undoing it restores the entire selection.
        let letter = name == Change::Typing && replacement.len() <= 4 && replacement.chars().count() == 1 && !replacement.contains(char::is_whitespace);
        if letter
            && before.is_empty()
            && self.last_typed.is_some_and(|at| at.elapsed() < Duration::from_secs(2))
            && let Some(last) = self.steps.last_mut()
            && last.name == name
            && last.side == side
            && last.start + last.after.len() == range.start
            && last.after.len() + replacement.len() <= 1024
            && self.saved[side] != previous
        {
            last.after.push_str(replacement);
            last.revision = self.serial;
        } else {
            self.steps.push(Step { name, side, start: range.start, before, after: replacement.to_owned(), prior: previous, revision: self.serial, resolution });
        }
        self.last_typed = letter.then(Instant::now);
        let mut bytes: usize = self.steps.iter().map(Step::cost).sum();
        while self.steps.len() > 1 && (self.steps.len() > 160 || bytes > Self::limit(draft)) {
            bytes -= self.steps.remove(0).cost();
        }
        self.cursor = self.steps.len();
    }
    fn move_one(&mut self, draft: &mut Draft, redo: bool) -> Option<(usize, Range<usize>, usize)> {
        let index = if redo { self.cursor } else { self.cursor.checked_sub(1)? };
        let step = self.steps.get(index)?;
        let (old, new, revision) = if redo { (&step.before, &step.after, step.revision) } else { (&step.after, &step.before, step.prior) };
        let slot = step.side;
        let text = &mut draft.text[slot];
        let old_range = step.start..step.start.checked_add(old.len())?;
        if text.get(old_range.clone()) != Some(old.as_str()) || text.len() - old.len() + new.len() > 12 << 20 {
            return None;
        }
        if let Some((index, next)) = step.resolution {
            let merge = Arc::make_mut(draft.merge.as_mut()?);
            if !merge.set_resolution(index, &old_range, new.len(), redo) {
                return None;
            }
            merge.selected = if redo { next } else { index };
        }
        Arc::make_mut(text).replace_range(old_range.clone(), new);
        self.head[slot] = revision;
        draft.modified[slot] = self.saved[slot] != revision;
        self.cursor = index + usize::from(redo);
        self.last_typed = None;
        Some((slot, old_range, new.len()))
    }
}

pub(crate) struct Editing {
    pub draft: Option<Draft>,
    pub editors: [Editor; 3],
    pub active: usize,
    pub history: History,
    pub visible: bool,
    pub folded: bool,
    pub unified: bool,
    pub show_numbers: bool,
    pub output: Option<PathBuf>,
    pub ancestor: Option<PathBuf>,
    pub ancestor_version: Option<Version>,
    pub pending: Option<Arc<AtomicBool>>,
    pub generation: u64,
    pub linked: bool,
    sync: [bool; 2],
}

impl Default for Editing {
    fn default() -> Self {
        let editors = [tr!("Left text"), tr!("Right text"), tr!("Merge result")].map(|name| {
            let mut ed = Editor::new();
            ed.set_name(name);
            ed
        });
        Self {
            draft: None,
            editors,
            active: 1,
            history: History::default(),
            visible: false,
            folded: false,
            unified: false,
            show_numbers: true,
            output: None,
            ancestor: None,
            ancestor_version: None,
            pending: None,
            generation: 0,
            linked: true,
            sync: [false; 2],
        }
    }
}

impl Drop for Editing {
    fn drop(&mut self) {
        if let Some(token) = &self.pending {
            token.store(true, Ordering::Relaxed);
        }
    }
}

impl Editing {
    pub fn dirty(&self) -> bool {
        self.draft.as_ref().is_some_and(|d| d.modified.iter().any(|&v| v))
    }
    pub fn merging(&self) -> bool {
        self.draft.as_ref().is_some_and(|d| d.merge.is_some())
    }
    pub fn install(&mut self, draft: Draft) {
        self.history = History::default();
        self.history.recovered(&draft);
        for (ed, text) in self.editors.iter_mut().zip(&draft.text) {
            ed.reset(text);
        }
        self.active = if draft.merge.is_some() {
            2
        } else if draft.revisions[1].is_empty() {
            1
        } else {
            0
        };
        self.draft = Some(draft);
    }
    pub fn handoff(&self) -> serde_json::Value {
        let positions = self.editors.each_ref().map(|ed| {
            let selection = ed.selection();
            let anchor = if ed.caret() == selection.end { selection.start } else { selection.end };
            (anchor, ed.caret(), ed.view())
        });
        serde_json::json!({"active":self.active,"positions":positions,"history":&self.history,"ancestor_version":self.ancestor_version})
    }

    pub fn restore_handoff(&mut self, value: &serde_json::Value) {
        let Some(draft) = &self.draft else {
            return;
        };
        self.ancestor_version = Version::deserialize(&value["ancestor_version"]).ok();
        if let Ok(history) = History::deserialize(&value["history"])
            && history.valid(draft)
        {
            self.history = history;
        }
        if let Some(active) = value["active"].as_u64().filter(|&i| i < 2 || (i == 2 && draft.merge.is_some())) {
            self.active = active as usize;
        }
        let Ok(positions) = <[(usize, usize, (usize, f32)); 3]>::deserialize(&value["positions"]) else {
            return;
        };
        for (i, (anchor, caret, (at, down))) in positions.into_iter().enumerate() {
            let text = &draft.text[i];
            if text.is_char_boundary(anchor) && text.is_char_boundary(caret) {
                self.editors[i].select(text, anchor..caret);
            }
            if text.is_char_boundary(at) && down.is_finite() {
                self.editors[i].set_view(text, (at, down.clamp(0., 65_536.)));
            }
        }
    }
    pub fn from_report(&mut self, lines: &Lines) {
        if let Some(source) = &lines.source {
            self.install(Draft { text: [source[0].clone(), source[1].clone(), Arc::default()], versions: [lines.versions[0], lines.versions[1], None], ..Default::default() });
        }
    }
    pub fn select(&mut self, side: usize, range: Range<usize>) {
        if let Some(d) = &self.draft {
            self.editors[side].select(&d.text[side], range);
        }
    }
    fn follow_scroll(&mut self, side: usize, lines: &Lines) -> bool {
        if !self.visible || !self.linked {
            return false;
        }
        let Some(draft) = &self.draft else {
            return false;
        };
        let (at, down) = self.editors[side].view();
        let other = 1 - side;
        let peer = lines.offset_at(other, lines.row_for(side, at));
        if self.editors[other].view() == (peer, down) {
            return false;
        }
        self.editors[other].set_view(&draft.text[other], (peer, down));
        self.sync[other] = true;
        true
    }
    pub fn focused(&self, cx: &WindowCx) -> usize {
        self.editors.iter().position(|ed| ed.is_focused(cx)).unwrap_or(self.active)
    }
    pub fn change(&mut self, side: usize, range: Range<usize>, replacement: &str, name: Change) -> Result<(), String> {
        let d = self.draft.as_mut().ok_or_else(|| tr!("Open two text files first.").to_owned())?;
        if side > 2 || !d.editable(side) {
            return Err(tr!("This version is read-only.").into());
        }
        check_edit(&self.editors[side], &d.text[side], range.clone(), replacement)?;
        let start = range.start;
        self.history.apply(d, side, range.clone(), replacement, name, None);
        self.editors[side].replaced(&d.text[side], range, replacement.len());
        self.select(side, start..start + replacement.len());
        self.active = side;
        Ok(())
    }
    pub fn resolve(&mut self, choice: Choice) -> Result<(), String> {
        let d = self.draft.as_mut().ok_or_else(|| tr!("Open two text files first.").to_owned())?;
        let mut next = d.merge.as_deref().cloned().ok_or_else(|| tr!("Choose a common ancestor first.").to_owned())?;
        let (range, chosen) = next.resolve(choice, &d.text)?;
        let start = range.start;
        self.history.apply(d, 2, range.clone(), &chosen, Change::Resolve, Some(Arc::new(next)));
        self.editors[2].replaced(&d.text[2], range, chosen.len());
        self.select(2, start..start + chosen.len());
        self.follow_conflict();
        Ok(())
    }
    pub fn follow_conflict(&mut self) {
        if let Some(m) = self.draft.as_ref().and_then(|d| d.merge.as_ref())
            && let Some(c) = m.conflicts.get(m.selected)
            && !c.resolved
        {
            let [left, right] = c.sources.clone();
            let output = c.result.clone();
            self.select(0, left);
            self.select(1, right);
            self.select(2, output);
        }
    }
    pub fn undo_to(&mut self, index: usize) -> bool {
        let Some(d) = &mut self.draft else { return false };
        if index > self.history.count() || index == self.history.cursor {
            return false;
        }
        while self.history.cursor != index {
            let Some((side, range, inserted)) = self.history.move_one(d, index > self.history.cursor) else { return false };
            self.active = side;
            let start = range.start;
            self.editors[side].replaced(&d.text[side], range, inserted);
            self.editors[side].select(&d.text[side], start..start + inserted);
        }
        self.follow_conflict();
        true
    }
}

struct DocumentView<'a, 'lines> {
    side: usize,
    draft: &'a mut Draft,
    history: &'a mut History,
    lines: Option<&'lines Lines>,
    enter: bool,
    rejected: Option<String>,
}

/// The editor already indexes line starts. Only the inserted bytes and
/// the two ends of the selection can add lines or make them longer.
fn check_edit(ed: &Editor, old: &str, range: Range<usize>, text: &str) -> Result<(), String> {
    if old.get(range.clone()).is_none() {
        return Err(tr!("The selection is no longer available.").into());
    }
    if text.len() > files::TEXT_BYTES as usize || old.len() - range.len() + text.len() > files::TEXT_BYTES as usize || text.contains('\0') {
        return Err(tr!("Choose UTF-8 text up to 8 MiB.").into());
    }
    let long = || tr!("Text comparison supports 100,000 lines and 16 KiB per line.").to_owned();
    let start = &old[..range.start];
    let end = &old[range.end..];
    let mut width = start.rsplit('\n').next().unwrap_or_default().len();
    let mut added = 0;
    for part in text.split_inclusive('\n') {
        width += part.len();
        if width > files::LINE_BYTES {
            return Err(long());
        }
        if part.ends_with('\n') {
            width = 0;
            added += 1;
            if added > files::TEXT_LINES {
                return Err(long());
            }
        }
    }
    if width + end.split_inclusive('\n').next().unwrap_or_default().len() > files::LINE_BYTES {
        return Err(long());
    }
    if added > 0 || end.is_empty() {
        let line = |at| ed.line_col(old, at).0;
        let kept = line(old.len()) - 1 - (line(range.end) - line(range.start));
        let tail = if end.is_empty() { if text.is_empty() { start } else { text } } else { end };
        if kept + added + usize::from(!tail.is_empty() && !tail.ends_with('\n')) > files::TEXT_LINES {
            return Err(long());
        }
    }
    Ok(())
}

impl DocumentView<'_, '_> {
    fn row(&self, at: usize) -> Option<(&Lines, usize, usize)> {
        let lines = self.lines?;
        let i = lines.offsets[self.side].binary_search(&at).ok()?;
        Some((lines, i, lines.alignment[self.side][i]))
    }
}

impl Document for DocumentView<'_, '_> {
    fn text(&self) -> &str {
        &self.draft.text[self.side]
    }
    fn key(&mut self, key: editor::EditKey, _: Range<usize>) -> bool {
        // Enter uses the ending the editor chose for the current line.
        // Pasted and composed text still follow the first line.
        self.enter = key == editor::EditKey::Enter;
        false
    }
    fn prepare_edit<'a>(&mut self, ed: &Editor, range: Range<usize>, text: &'a str) -> Option<Cow<'a, str>> {
        let enter = std::mem::take(&mut self.enter);
        let old = self.text();
        let input = if !enter && text.len() <= files::TEXT_BYTES as usize && text.contains('\n') && old.split_inclusive('\n').next().is_some_and(|line| line.ends_with("\r\n")) {
            Cow::Owned(text.replace("\r\n", "\n").replace('\n', "\r\n"))
        } else {
            Cow::Borrowed(text)
        };
        if let Err(why) = check_edit(ed, old, range, &input) {
            self.rejected = Some(why);
            return None;
        }
        Some(input)
    }
    fn spans(&mut self, range: Range<usize>, out: &mut Vec<Span>) {
        let font = style::mono_font(FontWeight::NORMAL);
        if let Some((lines, line, row)) = self.row(range.start)
            && let Some(data) = &lines.rows[row].cells[self.side]
        {
            let text = &self.text()[range];
            let p = theme::palette();
            let marks = data.marks.iter().filter(|r| text.get((*r).clone()).is_some()).cloned().collect::<Vec<_>>();
            let spans = crate::results::colors(lines, self.side, line, text);
            let color = if self.side == 0 { p.failure } else { p.success };
            let bg = style::c(palette::mix(p.document_background, color, 0.36));
            for run in olo_kit::search::runs(text, &font, style::c(p.document_text), &spans, &marks, bg) {
                out.push(Span { color: Some(run.color), background: run.background_color, ..Span::new(run.len, font.clone(), style::PLAIN_SIZE) });
            }
        } else {
            out.push(Span::new(range.len(), font, style::PLAIN_SIZE));
        }
    }
    fn paragraph(&mut self, range: Range<usize>) -> Paragraph {
        let mut p = Paragraph { verbatim: true, ..Default::default() };
        if let Some((lines, i, row)) = self.row(range.start) {
            let before = if i == 0 { 0 } else { lines.alignment[self.side][i - 1] + 1 };
            p.above = (row - before) as f32 * style::line_row(style::PLAIN_SIZE);
            if lines.rows[row].changed {
                let colors = theme::palette();
                let tint = if self.side == 0 { colors.failure } else { colors.success };
                p.shade = Some(style::c(palette::mix(colors.document_background, tint, 0.12)));
            }
        }
        p
    }
    fn replace(&mut self, range: Range<usize>, text: &str, _: Range<usize>) {
        self.lines = None;
        self.history.apply(self.draft, self.side, range, text, Change::Typing, None);
    }
}

impl EditorHost for Workspace {
    fn context_menu(&mut self, key: usize, at: olo_kit::Point<olo_kit::Pixels>, cx: &mut Cx<Self>) {
        self.editing.active = key;
        let Some(d) = &self.editing.draft else { return };
        let selected = !self.editing.editors[key].selection().is_empty();
        let mut menu = olo_kit::Menu::new("Edit")
            .item("Cut", "cut")
            .enabled(d.editable(key) && selected)
            .item("Copy", "copy")
            .enabled(selected)
            .item("Paste", "paste")
            .enabled(d.editable(key) && olo_kit::clipboard::has_text())
            .item("Select All", "select-all");
        if key < 2 && d.merge.is_none() && self.aligned() && self.lines().and_then(|l| l.range_at(self.current_row())).is_some() {
            menu = menu.separator().item("Copy Change to Left", "copy-left").enabled(d.editable(0)).item("Copy Change to Right", "copy-right").enabled(d.editable(1));
        }
        self.context(menu, at, cx);
    }
    fn editor(&mut self, key: usize, cx: &mut Cx<Self>, f: &mut dyn FnMut(&mut Editor, &mut dyn Document, &mut Cx<Self>)) {
        let aligned = self.aligned();
        let Some(draft) = self.editing.draft.as_mut() else { return };
        let ed = &mut self.editing.editors[key];
        let view = ed.view();
        let caret = ed.caret();
        let lines = match &self.report {
            Some(Report::Files(lines)) if key < 2 && aligned => Some(lines),
            _ => None,
        };
        let mut doc = DocumentView { side: key, draft, history: &mut self.editing.history, lines, enter: false, rejected: None };
        f(ed, &mut doc, cx);
        if let Some(reason) = doc.rejected {
            self.notice = Some(reason);
            cx.invalidate();
            return;
        }
        let (at, down) = ed.view();
        if ed.is_focused(cx) {
            self.editing.active = key;
        }
        let Some(lines) = doc.lines else { return };
        if ed.caret() != caret && self.editing.visible && !self.editing.unified {
            let row = lines.row_for(key, ed.caret());
            if row < lines.rows.len() {
                self.list.select_row(row);
            }
        }
        if (at, down) != view && !std::mem::take(&mut self.editing.sync[key]) && self.editing.follow_scroll(key, lines) {
            cx.invalidate();
        }
    }
    fn editor_shown(&self, key: usize) -> Option<(&Editor, &str)> {
        Some((&self.editing.editors[key], &self.editing.draft.as_ref()?.text[key]))
    }
    fn edited(&mut self, key: usize, cx: &mut Cx<Self>) {
        self.editing.active = key;
        self.changed_text(cx);
    }
}

impl Workspace {
    pub(super) fn changed_text(&mut self, cx: &mut Cx<Self>) {
        self.revision = self.revision.wrapping_add(1);
        if !self.stale {
            self.notice = None;
        } else if self.can_auto_refresh(cx) {
            self.changed_on_disk(cx);
        } else if self.notice.is_some() || self.editing.history.redo_name().is_some() {
            self.warn_disk_change();
        }
        if self.editing.merging() {
            cx.invalidate();
            return;
        }
        self.rediff(cx);
    }

    pub(super) fn rediff(&mut self, cx: &mut Cx<Self>) {
        if self.editing.draft.is_none() {
            return;
        }
        if let Some(old) = self.editing.pending.take() {
            old.store(true, Ordering::Relaxed);
        }
        self.editing.generation += 1;
        let (generation, task) = (self.editing.generation, self.task);
        let stop = Arc::new(AtomicBool::new(false));
        self.editing.pending = Some(stop.clone());
        let paths = self.paths.clone();
        let filters = self.filters.clone();
        cx.after_do(Duration::from_millis(90), move |v, cx| {
            if task != v.task || stop.load(Ordering::Relaxed) {
                return;
            }
            let Some(pair) = v.editing.draft.as_ref().map(Draft::pair) else { return };
            cx.work(move || files::analyze(pair, &paths, &filters, &stop), move |result| Update(task, Event::Analyzed(generation, result)));
        });
        cx.invalidate();
    }

    pub(super) fn editor_pane(&mut self, side: usize, cx: &mut Cx<Self>) -> Element {
        let editable = self.idle() && self.editing.draft.as_ref().is_some_and(|d| d.editable(side));
        let opts =
            Options { editable, wrap: false, background: Some(theme::palette().document_background), line_numbers: self.editing.show_numbers.then_some(style::DETAIL_SIZE), ..Default::default() };
        div().size_full().min_w_0().min_h_0().child(editor::view(self, side, opts, cx))
    }

    pub(super) fn merge_control(&self, part: &olo_kit::parts::Part, width: f32, cx: &Cx<Self>) -> Option<Element> {
        let merge = self.editing.draft.as_ref()?.merge.as_ref()?;
        let remaining = merge.remaining();
        match part.kind.as_str() {
            "MergeProgress" => {
                let caption = if remaining == 0 {
                    tr!("Merge result").to_owned()
                } else if width < 450. {
                    format!("{} {}/{}", tr!("Conflict"), merge.selected + 1, merge.conflicts.len())
                } else {
                    tr!("Conflict {} of {} · {} unresolved", merge.selected + 1, merge.conflicts.len(), remaining)
                };
                Some(div().min_w_0().flex_1().child(StringView::new(caption).bold(true).cut(true)))
            }
            "MergeChoice" if remaining > 0 => {
                let (label, cmd) = match part.string("choice") {
                    "left" => ("Left", "resolve-left"),
                    "right" => ("Right", "resolve-right"),
                    "both" if width >= 590. => ("Both", "resolve-both"),
                    "base" if width >= 590. => ("Base", "resolve-base"),
                    _ => return None,
                };
                Some(self.action(label, cmd, cx).min_width(if width < 400. { 54. } else { m::BUTTON_MIN_WIDTH }).into_element())
            }
            "SaveMergeResult" if remaining == 0 => Some(self.action("Save Result…", "save-result", cx).into_element()),
            _ => None,
        }
    }

    pub(super) fn accept_analysis(&mut self, generation: u64, result: Result<Lines, String>, cx: &mut Cx<Self>) {
        if generation != self.editing.generation {
            return;
        }
        self.editing.pending = None;
        match result {
            Ok(lines) => {
                let side = self.editing.active.min(1);
                // Typing can bring the caret into view before the new line
                // pairs are ready. Catch the other editor up once they are.
                self.editing.sync = [false; 2];
                self.editing.follow_scroll(side, &lines);
                let row = lines.row_for(side, self.editing.editors[side].caret()).min(lines.rows.len().saturating_sub(1));
                self.list = ListModel::new(false);
                if !lines.rows.is_empty() {
                    self.list.select_row(row);
                    self.list.reveal(cx, row);
                }
                self.report = Some(Report::Files(lines));
                for ed in &mut self.editing.editors {
                    ed.relayout();
                }
            }
            Err(why) => self.notice = Some(why),
        }
        cx.invalidate();
    }
}
