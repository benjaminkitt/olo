//! Document changes are observed after a window flush. A one-shot timer
//! batches edits, and an in-flight copy holds its own cancellation flag.
//! No timer runs when the documents are idle.

use super::{MAX_TABS, Tab, Tabs, Window, identity};
use crate::{
    bridge::Message,
    native::{self, Card, Permit},
};
use olo_kit::{
    Cx, Element, Menu, MenuItem, ParentElement as _, Styled as _, agent, div,
    files::display_basename,
    metrics as m, px, tr,
    widgets::{Button, StringView, alert::open_protected_alert_over},
};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const DELAY: Duration = Duration::from_millis(1200);

fn saved_at(card: &Card) -> String {
    let now = olo_kit::when::now();
    olo_kit::when::date_and_time(card.saved.min(now.max(0) as u64) as i64, now, olo_kit::when::twenty_four_hour())
}

// A window can lose and regain access before a worker finishes. A new
// grant must not accept the previous grant's open or discard answer.
pub(crate) struct Reply(u64, Outcome);

fn result(turn: u64, outcome: Outcome) -> Message {
    Message::Documents(Reply(turn, outcome))
}

enum Outcome {
    Loaded(bool),
    Recent(bool),
    Reopen(Option<Vec<PathBuf>>),
    Saved(String, u64, bool),
    Review(Card, usize),
    Opened(Reservation, Card, Option<(PathBuf, Value)>),
    Discarded(bool),
}

// Two windows may already be displaying the same recovery question.
// Claim the record before starting either operation. A lost reply
// releases it. Only a successfully recovered tab takes over the claim.
struct Reservation {
    permit: Permit,
    key: Option<String>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            self.permit.files().release(key);
        }
    }
}

pub(super) struct Copy {
    key: String,
    permit: Option<Permit>,
    live: Arc<AtomicBool>,
    written: Option<u64>,
    failed: Option<u64>,
    saving: bool,
    dirty: bool,
}

impl Copy {
    pub(super) fn new(saved: Option<&Value>) -> Self {
        let key = saved.and_then(|s| s.get("copy")?.as_str()).filter(|k| native::valid(k)).map_or_else(native::key, str::to_owned);
        Self { key, permit: None, live: Arc::new(AtomicBool::new(true)), written: None, failed: None, saving: false, dirty: false }
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    fn bind(&mut self, permit: &Permit) {
        if self.permit.is_none() && !permit.files().claim(&self.key, Some(permit.window)) {
            self.key = native::key();
            permit.files().claim(&self.key, None);
        }
        self.permit = Some(permit.clone());
    }

    fn cleanup(&self) -> Option<Retire> {
        let permit = self.permit.clone()?;
        Some(Retire { key: self.key.clone(), live: self.live.clone(), permit, dirty: self.dirty })
    }

    pub(super) fn close(&mut self) {
        self.live.store(false, Ordering::Release);
        if let Some(retire) = self.cleanup() {
            olo_kit::app_kit::pool::run(move || retire.run()).detach();
        }
        self.permit = None;
    }

    pub(super) fn release(&mut self) {
        self.live.store(false, Ordering::Release);
        if let Some(p) = self.permit.take() {
            p.files().release(&self.key);
        }
    }

    fn needs(&self, version: u64) -> bool {
        !self.saving && self.written != Some(version) && self.failed != Some(version)
    }
}

pub(crate) struct Retire {
    key: String,
    live: Arc<AtomicBool>,
    permit: Permit,
    dirty: bool,
}

impl Retire {
    pub(crate) fn run(self) {
        self.live.store(false, Ordering::Release);
        if self.permit.current() {
            let _ = self.permit.save_layout();
        }
        if self.dirty {
            let _ = self.permit.retire(&self.key);
        }
        self.permit.files().release(&self.key);
    }
}

#[derive(Default)]
pub(super) struct Backup {
    permit: Option<Permit>,
    turn: u64,
    question: Option<olo_kit::WindowHandle<olo_kit::widgets::Alert>>,
    timer: bool,
    prompt: bool,
    issue: Option<&'static str>,
    pub(super) reviewing: bool,
}

impl Drop for Backup {
    fn drop(&mut self) {
        if let Some(question) = self.question.take() {
            question.close();
        }
    }
}

impl Backup {
    pub(super) fn file_menu(&self, file: &mut Menu) {
        let Some(permit) = self.permit.as_ref().filter(|p| p.current()) else { return };
        let (recent, cards) = permit.files().list();
        let mut menu = Menu::new("Open Recent");
        for entry in &recent {
            let paths = entry.paths();
            let name = paths.iter().map(|p| display_basename(p.file_name().unwrap_or(p.as_os_str()))).collect::<Vec<_>>().join(" · ");
            let parent = paths[0].parent().and_then(|p| p.file_name()).map(display_basename).unwrap_or_default();
            menu = menu.item(name, format!("document-recent:{}", entry.key)).detail(parent);
        }
        menu = menu.separator().item("Clear Recent Files", "document-clear-recent");
        let mut items = Menu::new("").submenu(menu).enabled(!recent.is_empty());
        if !cards.is_empty() {
            let mut saved = Menu::new("Recover Documents");
            for card in cards.iter().take(32) {
                saved = saved.item(card.name.clone(), format!("document-review:{}", card.key)).detail(saved_at(card));
            }
            items = items.submenu(saved).enabled(!self.reviewing);
        }
        let index = file
            .items
            .iter()
            .position(|item| matches!(item,MenuItem::Action(a) if a.command=="open"))
            .map_or_else(|| file.items.iter().position(|item| matches!(item,MenuItem::Action(a) if a.command=="new-tab")).map_or(0, |i| i + 1), |i| i + 1);
        file.items.splice(index..index, items.items);
    }
}

impl Tabs {
    // Compare when leaving an editor, not on each frame. Closing an
    // untouched window must not overwrite another window's last resize.
    pub(in crate::controls::platform) fn remember_layout(&mut self, cx: &olo_kit::WindowCx) {
        let tab = &mut self.pages[self.selected];
        let layout = tab.editor.layout_preferences(cx);
        if tab.layout != layout {
            if let Some(permit) = self.backup.permit.as_ref().filter(|p| p.current()) {
                permit.files().remember_layout(&layout);
            }
            tab.layout = layout;
        }
    }

    pub(crate) fn begin(&mut self, permit: Permit, cx: &mut Cx<Window>) {
        if permit.options.drafts.is_none() || !permit.current() {
            return;
        }
        if self.backup.permit.as_ref().is_some_and(|p| p.epoch == permit.epoch && p.revision == permit.revision) {
            return;
        }
        if self.backup.permit.is_some() {
            self.pause(false);
        }
        for tab in &mut self.pages {
            tab.copy.bind(&permit);
        }
        self.backup.permit = Some(permit.clone());
        let turn = identity();
        self.backup.turn = turn;
        cx.work(move || permit.load().is_ok(), move |ok| result(turn, Outcome::Loaded(ok)));
    }

    pub(crate) fn forget_cancelled_close(&mut self, cx: &mut Cx<Window>) {
        if self.closing.is_some() && !cx.close_deferred() {
            self.closing = None;
            cx.invalidate();
        }
    }

    pub(crate) fn monitor(&mut self, cx: &mut Cx<Window>) {
        self.forget_cancelled_close(cx);
        let permit = self.backup.permit.as_ref().filter(|p| p.current());
        let mut schedule = false;
        for tab in &mut self.pages {
            let paths = tab.editor.document_paths(cx);
            if paths != tab.paths {
                // Replacing a document invalidates pending agent consent,
                // including consent given before a file picker completed.
                tab.id = identity();
                tab.paths = paths;
                tab.recovered = None;
                if !tab.paths.is_empty()
                    && let Some(p) = permit
                {
                    recent(p.clone(), self.backup.turn, Some(tab.paths.clone()), cx);
                }
                cx.invalidate();
            }
            let revision = tab.editor.recovery_revision(cx);
            if revision.is_some() != tab.changed.is_some() {
                cx.invalidate();
            }
            tab.changed = revision;
            let Some(p) = permit else { continue };
            if tab.copy.permit.is_none() {
                tab.copy.bind(p);
            }
            if let Some(version) = revision {
                tab.copy.dirty = true;
                schedule |= tab.copy.needs(version);
            } else if tab.copy.dirty {
                tab.recovered = None;
                tab.copy.close();
                tab.copy = Copy::new(None);
            }
        }
        if schedule && !self.backup.timer {
            self.backup.timer = true;
            let turn = self.backup.turn;
            cx.after_do(DELAY, move |w, cx| {
                let allowed = w.component_view().is_some();
                if let Some(tabs) = w.controls.platform.tabs_mut()
                    && tabs.backup.turn == turn
                {
                    if allowed {
                        tabs.save(cx);
                    } else {
                        tabs.backup.timer = false;
                    }
                }
            });
        }
    }

    pub(crate) fn retire(&self) -> Vec<Retire> {
        self.pages.iter().filter_map(|t| t.copy.cleanup()).collect()
    }

    pub(crate) fn pause(&mut self, revoked: bool) {
        self.backup = Backup::default();
        self.current = Arc::new(());
        self.selection_turn = 0;
        for tab in &mut self.pages {
            tab.copy.live.store(false, Ordering::Release);
            tab.copy.live = Arc::new(AtomicBool::new(true));
            tab.copy.saving = false;
            tab.copy.failed = None;
            if revoked {
                tab.copy.close();
                tab.copy = Copy::new(None);
            }
        }
    }

    fn save(&mut self, cx: &mut Cx<Window>) {
        self.backup.timer = false;
        let Some(permit) = self.backup.permit.as_ref().filter(|p| p.current()) else { return };
        for tab in &mut self.pages {
            let Some(version) = tab.editor.recovery_revision(cx).filter(|&v| tab.copy.needs(v)) else { continue };
            let title = tab.basename();
            let capture = tab.editor.recovery(cx);
            let to = tab.copy.key.clone();
            let key = to.clone();
            let live = tab.copy.live.clone();
            let permit = permit.clone();
            tab.copy.saving = true;
            let turn = self.backup.turn;
            cx.work(move || permit.save(&key, &title, &live, capture).is_ok(), move |ok| result(turn, Outcome::Saved(to, version, ok)));
        }
    }

    pub(crate) fn notice(&self, cx: &Cx<Window>) -> Option<Element> {
        let backup = &self.backup;
        let (text, action) = if let Some(issue) = backup.issue {
            (issue, "Retry")
        } else if backup.prompt && backup.permit.as_ref().is_some_and(|p| p.current() && !p.files().list().1.is_empty()) {
            ("Unsaved documents are available.", "Review…")
        } else {
            return None;
        };
        let review = Button::new(action).small().enabled(!backup.reviewing).on_click(cx.listener(|w: &mut Window, _, cx| {
            if let Some(tabs) = w.controls.platform.tabs_mut() {
                tabs.backup_command("document-review", cx);
            }
        }));
        let dismiss = Button::new("Dismiss").small().on_click(cx.listener(|w: &mut Window, _, cx| {
            if let Some(tabs) = w.controls.platform.tabs_mut() {
                tabs.backup.prompt = false;
                tabs.backup.issue = None;
                cx.invalidate();
            }
        }));
        Some(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(m::SPACING))
                .px(px(m::WINDOW_INSET))
                .py(px(m::TIGHT))
                .child(div().flex_1().min_w_0().child(StringView::new(text).small(true).cut(true)))
                .child(dismiss)
                .child(review),
        )
    }

    pub(super) fn backup_command(&mut self, command: &str, cx: &mut Cx<Window>) -> Option<bool> {
        if !command.starts_with("document-") {
            return None;
        }
        let Some(permit) = self.backup.permit.as_ref().filter(|p| p.current()).cloned() else { return Some(false) };
        if agent::invoking() {
            return Some(false);
        }
        let turn = self.backup.turn;
        let (history, cards) = permit.files().list();
        if let Some(key) = command.strip_prefix("document-recent:") {
            let entry = history.iter().find(|e| e.key == key)?.clone();
            cx.work(move || permit.reopen(&entry).ok(), move |paths| result(turn, Outcome::Reopen(paths)));
            return Some(true);
        }
        if command == "document-clear-recent" {
            recent(permit, turn, None, cx);
            return Some(true);
        }
        if command == "document-review" && self.backup.issue.take().is_some() {
            self.pause(false);
            self.begin(permit, cx);
            cx.invalidate();
            return Some(true);
        }
        let card = if command == "document-review" {
            cards.first()
        } else {
            let key = command.strip_prefix("document-review:")?;
            cards.iter().find(|c| c.key == key)
        }?;
        if self.backup.reviewing {
            return Some(false);
        }
        self.backup.reviewing = true;
        let selected = card.clone();
        let to = cx.messenger();
        let question = tr!("Open a copy of “{}” with your unsaved changes? The original file will stay unchanged.", card.name);
        let text = format!("{}\n\n{question}", saved_at(card));
        self.backup.question = Some(open_protected_alert_over(cx.window_id(), "Recover Document", "warning", &text, &["Recover", "Discard Copy", "Cancel"], move |answer| {
            to.send(result(turn, Outcome::Review(selected.clone(), answer.unwrap_or(2))));
        }));
        cx.invalidate();
        Some(true)
    }

    pub(crate) fn reply(&mut self, Reply(turn, reply): Reply, cx: &mut Cx<Window>) {
        if self.backup.turn != turn {
            return;
        }
        let Some(permit) = self.backup.permit.as_ref().filter(|p| p.current()).cloned() else { return };
        match reply {
            Outcome::Loaded(ok) => {
                if !ok {
                    self.backup.issue = Some("Couldn’t read the recovery folder.");
                } else if !permit.files().list().1.is_empty() && permit.files().prompt() {
                    self.backup.prompt = true;
                }
            }
            Outcome::Recent(false) => self.backup.issue = Some("Couldn’t update recent files."),
            Outcome::Reopen(paths) => {
                if let Some(paths) = paths {
                    self.add(paths, cx);
                } else {
                    self.backup.issue = Some("Couldn’t open this file.");
                }
            }
            Outcome::Saved(key, version, ok) => {
                let Some(tab) = self.pages.iter_mut().find(|t| t.copy.key == key) else { return };
                tab.copy.saving = false;
                if ok {
                    tab.copy.written = Some(version);
                    tab.copy.failed = None;
                } else {
                    tab.copy.failed = Some(version);
                    self.backup.issue = Some("Couldn’t save a recovery copy.");
                }
            }
            Outcome::Review(card, answer) => {
                if self.backup.question.take().is_none() {
                    return;
                }
                self.backup.reviewing = false;
                if answer == 2 {
                    self.backup.prompt = false;
                } else if (answer == 1 || answer == 0 && self.pages.len() < MAX_TABS) && permit.files().claim(&card.key, None) {
                    self.backup.reviewing = true;
                    let held = Reservation { permit: permit.clone(), key: Some(card.key.clone()) };
                    if answer == 1 {
                        cx.work(
                            move || {
                                let ok = permit.discard(&card).is_ok();
                                drop(held);
                                ok
                            },
                            move |ok| result(turn, Outcome::Discarded(ok)),
                        );
                    } else {
                        let load = card.clone();
                        cx.work(move || permit.read(&load).ok(), move |state| result(turn, Outcome::Opened(held, card, state)));
                    }
                }
            }
            Outcome::Opened(mut held, card, state) => {
                self.backup.reviewing = false;
                if let Some((folder, state)) = state
                    && self.pages.len() < MAX_TABS
                    && self.closing.is_none()
                {
                    self.remember_layout(cx);
                    let current = &self.pages[self.selected];
                    let mut tab = Tab::new(self.host, &current.mode, None, Some(&current.layout), cx);
                    if tab.editor.recover(&state, &folder, cx) {
                        held.key = None;
                        tab.copy.key = card.key;
                        tab.recovered = Some(card.name);
                        tab.copy.permit = Some(permit);
                        self.active().suspend(cx);
                        self.selected = self.pages.len();
                        self.pages.push(tab);
                        self.show(cx);
                        return;
                    }
                    tab.editor.close(cx);
                }
                self.backup.issue = Some("Couldn’t recover this document.");
            }
            Outcome::Discarded(ok) => {
                self.backup.reviewing = false;
                if !ok {
                    self.backup.issue = Some("Couldn’t discard the recovery copy.");
                }
            }
            _ => return,
        }
        cx.invalidate();
    }
}

fn recent(permit: Permit, turn: u64, paths: Option<Vec<PathBuf>>, cx: &mut Cx<Window>) {
    let order = permit.files().sequence();
    cx.work(move || permit.recent(order, paths).is_ok(), move |ok| result(turn, Outcome::Recent(ok)));
}
