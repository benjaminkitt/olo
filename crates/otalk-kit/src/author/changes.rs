//! Ask saves a local question. The terminal and its proposed edits stay
//! separate from the control that accepts a reviewed reply.

use anyhow::{Context as _, Result, ensure};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, Menu, ParentElement as _, Proxy, Styled as _, div, metrics as m, px, style, watch,
    widgets::{Button, EmptyState, RadioButton, StringView},
};
use otalk_tools::{Operation, Request, Response, VERSION};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::{Author, Kind, Msg, describe, preview_lines, preview_text, request_id};
use crate::{
    ChangeRequest, HubEvent, TrustedHost, agent,
    editor::{Edited, Page},
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Question {
    request: ChangeRequest,
    #[serde(rename = "sent")]
    saved: bool,
    #[serde(default)]
    local: bool,
}

pub(crate) struct Actions {
    pub(crate) host: Arc<dyn TrustedHost>,
    pub(crate) hub: Proxy,
}

struct Screen {
    name: String,
    draft: String,
    host: Arc<dyn TrustedHost>,
}

impl Drop for Screen {
    fn drop(&mut self) {
        if !self.name.is_empty() {
            let (name, host) = (std::mem::take(&mut self.name), self.host.clone());
            olo_kit::app_kit::pool::run(move || {
                let _ = host.stop_preview(&name);
            })
            .detach();
        }
    }
}

enum Answer {
    Unsent(String),
    Pending,
    Picker(Result<Option<Box<agent::Request>>, String>),
    CompareFailed(String),
    Reply { review: Option<Box<Review>>, description: String },
    Screen(Screen),
    Stopped,
    Applied(Box<Response>),
}

struct Review {
    id: String,
    draft: String,
    token: String,
    changed: Arc<AtomicBool>,
    _watch: Option<watch::Watch>,
    files: String,
    sample: [String; 2],
    details_at: usize,
}

pub(crate) struct Finish {
    id: String,
    result: Result<Answer, String>,
}

#[derive(Default, PartialEq)]
enum Mode {
    #[default]
    Hidden,
    Editing,
    Waiting,
    Reply,
}

pub(super) struct Changes {
    actions: Option<Actions>,
    pub(super) page: Child<Page>,
    pub(super) open_after_load: bool,
    original: Option<Question>,
    mode: Mode,
    answer: Option<Box<Review>>,
    compared: bool,
    workspace: Option<agent::Workspace>,
    session: Option<String>,
    watching: Option<watch::Watch>,
    check_again: bool,
    show_question: bool,
    screen: Option<Screen>,
    running: Option<Arc<AtomicBool>>,
}

impl Changes {
    pub(super) fn new(actions: Option<Actions>, open_after_load: bool, cx: &mut Cx<Author>) -> Self {
        let page = cx.new_view(|_| Page::new(String::new(), style::PLAIN_SIZE, false, true).named("Requested change"));
        cx.subscribe(&page, |a: &mut Author, _: &Edited, cx| {
            if a.changes.editing()
                && let Some(question) = &mut a.work.question
                && !question.saved
            {
                let text = a.changes.page.read(cx).text();
                if question.request.text != text {
                    question.request.id = request_id();
                    question.request.text = text.to_owned();
                }
                a.status.clear();
                a.schedule_save(cx);
                cx.invalidate();
            }
        });
        Self {
            actions,
            page,
            open_after_load,
            original: None,
            mode: Mode::Hidden,
            answer: None,
            compared: false,
            workspace: None,
            session: None,
            watching: None,
            check_again: false,
            show_question: false,
            screen: None,
            running: None,
        }
    }
    pub(super) fn active(&self) -> bool {
        self.mode != Mode::Hidden
    }
    pub(super) fn embedded(&self) -> bool {
        self.workspace.is_some()
    }
    pub(super) fn editing(&self) -> bool {
        self.mode == Mode::Editing
    }
    pub(super) fn hide(&mut self) {
        self.detach();
        self.mode = Mode::Hidden;
        self.original = None;
        self.answer = None;
    }
    pub(super) fn detach(&mut self) {
        self.workspace = None;
        self.session = None;
        self.watching = None;
        self.check_again = false;
        self.show_question = false;
    }

    fn current(&self) -> Option<&Review> {
        self.answer.as_deref().filter(|review| !review.changed.load(Ordering::Acquire))
    }

    fn visible(&self, cx: &Cx<Author>) -> bool {
        self.workspace.as_ref().is_none_or(|w| w.companion_visible(cx))
    }
    pub(super) fn retire_preview(&mut self) {
        self.screen = None;
    }
    pub(super) fn cancel(&self) -> bool {
        if let Some(cancel) = &self.running {
            cancel.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }
}

// Keep the comparison above the detailed report even when a sample
// window has dozens of controls or the request spans several pages.
fn short(s: &str) -> String {
    let first = s.lines().next().unwrap_or_default();
    let end = first.char_indices().nth(40).map_or(first.len(), |(i, _)| i);
    if end < s.len() { format!("{}…", &first[..end]) } else { first.to_owned() }
}

fn sample(draft: &serde_json::Value, lines: &super::PreviewLines) -> [String; 2] {
    let plan = &draft["summary"]["layers_plan"];
    let layers = |k: &str| {
        let names = super::items(&plan[k]).filter_map(serde_json::Value::as_str).collect::<Vec<_>>();
        if names.is_empty() { "Base app".to_owned() } else { short(&names.join(", ")) }
    };
    let [before, after] = lines.each_ref().map(|side| side.as_deref().unwrap_or_default());
    let (old, new) = if plan["before"] != plan["after"] {
        (layers("before"), layers("after"))
    } else if before != after {
        let at = before.iter().zip(after).take_while(|(a, b)| a == b).count();
        (before.get(at).map_or_else(|| "Absent".into(), |s| short(s)), after.get(at).map_or_else(|| "Removed".into(), |s| short(s)))
    } else {
        ("Current app".into(), "Same sample summary".into())
    };
    [old, new]
}

// Put new and missing text in reach even if both windows start with a
// long toolbar or list. The full examples keep row order and duplicates.
fn changed_text(text: &mut String, lines: &super::PreviewLines) {
    let [Some(before), Some(after)] = lines else { return };
    if before == after || before.len() + after.len() <= 12 {
        return;
    }
    for (title, side, opposite) in [("Only before", before, after), ("Only after", after, before)] {
        let mut seen: std::collections::HashSet<_> = opposite.iter().collect();
        let mut unique = side.iter().filter(|line| seen.insert(*line));
        let mut changed = unique.by_ref().take(6).map(|s| short(s)).collect::<Vec<_>>();
        if !changed.is_empty() {
            if unique.next().is_some() {
                changed.push("…".into());
            }
            text.push_str(&format!("{title}\n{}\n\n", changed.join("\n")));
        }
    }
}

fn comparison(question: &str, draft: &serde_json::Value, lines: &super::PreviewLines, files: &str) -> (String, usize, [String; 2]) {
    let [old, new] = sample(draft, lines);
    let first = short(question);
    let mut text = format!("{first}\n{files}\n\nInstalled    {old}\nProposed    {new}\n\n");
    let details_at = text.len();
    changed_text(&mut text, lines);
    if first != question {
        text.push_str(question);
        text.push_str("\n\n");
    }
    text.push_str(&preview_text(lines, ["Before", "After"]));
    text.push_str("\n\n");
    text.push_str(&describe(draft));
    (text, details_at, [old, new])
}

impl Author {
    fn can_ask(&self) -> bool {
        self.changes.actions.is_some() && self.work.base.is_some() && !self.dirty() && !self.manager.pending() && self.request.is_none()
    }

    fn compare_target(&self) -> Option<&str> {
        if self.changes.active() {
            self.changes.current().map(|review| review.draft.as_str())
        } else if self.valid {
            self.draft.as_deref()
        } else {
            None
        }
    }

    pub(super) fn retire_stale_preview(&mut self) {
        if self.changes.screen.as_ref().is_some_and(|s| Some(s.draft.as_str()) != self.compare_target()) {
            self.changes.retire_preview();
        }
    }

    pub(super) fn change_menu(&self) -> Option<Menu> {
        self.changes.actions.as_ref()?;
        let can_ask = self.can_ask();
        let screen = self.changes.screen.is_some();
        let caption = if self.work.question.is_some() { "Resume Request…" } else { "Ask for a Change…" };
        Some(
            Menu::new("Change")
                .item(caption, "ask-change")
                .enabled(can_ask && !self.changes.active())
                .item("Edit as New Request…", "revise-request")
                .enabled(can_ask && !self.changes.editing() && self.work.question.as_ref().is_some_and(|q| q.saved))
                .item("Check for Reply", "check-reply")
                .enabled(can_ask && self.work.question.as_ref().is_some_and(|q| q.saved))
                .item("Defer", "defer-change")
                .enabled(self.request.is_none() && self.changes.active())
                .separator()
                .item("Compare Windows", "compare-windows")
                .enabled(!screen && self.request.is_none() && self.compare_target().is_some())
                .item("Stop Preview", "stop-preview")
                .enabled(screen && self.request.is_none())
                .separator()
                .item("Review Access…", "review-access"),
        )
    }

    fn edit_question(&mut self, cx: &mut Cx<Self>) {
        let Some(base) = self.work.base.clone() else { return };
        self.changes.detach();
        let rule = (self.tab == 1).then(|| self.rules.get(self.choose[1]).cloned()).flatten();
        let question = self.work.question.get_or_insert_with(|| Question { request: ChangeRequest { id: request_id(), base: base.clone(), rule, text: String::new() }, saved: false, local: false });
        if question.request.base != base {
            question.request.base = base;
            question.request.id = request_id();
            question.saved = false;
            self.status = "The app changed since you asked. Review your request before asking again.".into();
        } else {
            self.status.clear();
        }
        self.changes.mode = Mode::Editing;
        self.changes.retire_preview();
        self.tab = 3;
        self.changes.page.update(cx, |page, cx| {
            page.set(&question.request.text, style::PLAIN_SIZE, true, cx);
            page.labels("Requested change", "Describe what should change and how to check it.", cx);
        });
        self.changes.page.focus(cx);
        cx.invalidate();
    }

    fn trusted_job(&mut self, status: &str, cx: &mut Cx<Self>, job: impl FnOnce(String, Arc<AtomicBool>) -> Result<Answer> + Send + 'static) {
        let id = request_id();
        self.request = Some(id.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        self.changes.running = Some(cancel.clone());
        self.status = status.into();
        cx.work(
            move || {
                let result = job(id.clone(), cancel).map_err(|e| e.to_string());
                Finish { id, result }
            },
            Msg::Host,
        );
        cx.invalidate();
    }

    fn attach(&mut self, agent: agent::Request, cx: &mut Cx<Self>) {
        let serial = request_id();
        let current = serial.clone();
        self.changes.workspace = Some(agent::Workspace::new(
            agent,
            "Review",
            move |a: &mut Author, cx| {
                if a.changes.session.as_ref() == Some(&current) {
                    a.changes.detach();
                    a.refresh(cx);
                }
            },
            cx,
        ));
        self.follow_question(serial, cx);
    }

    fn follow_question(&mut self, serial: String, cx: &mut Cx<Self>) {
        let Some(question) = self.work.question.as_ref() else { return };
        let id = question.request.id.clone();
        let base = question.request.base.clone();
        self.changes.session = Some(serial.clone());
        let app = self.work.app.clone();
        let client = self.client.clone();
        let to = cx.messenger();
        let notice = serial.clone();
        cx.work(
            move || {
                let watch = client.question_paths(&app, &id).ok().and_then(|paths| {
                    watch::watch(paths, move |_| {
                        to.send(Msg::QuestionChanged(notice.clone()));
                    })
                });
                let changed = !client.still_waiting(&app, &id, &base).unwrap_or(false);
                (watch, changed)
            },
            move |(watch, changed)| Msg::QuestionWatch(serial, watch, changed),
        );
    }

    pub(super) fn watching_question(&mut self, serial: &str, watch: Option<watch::Watch>, changed: bool, cx: &mut Cx<Self>) {
        if self.changes.session.as_deref() == Some(serial) {
            self.changes.watching = watch;
            // Preserve a picker error until the reply actually changes.
            if changed {
                self.question_changed(serial, cx);
            }
        }
    }

    pub(super) fn question_changed(&mut self, serial: &str, cx: &mut Cx<Self>) {
        if self.changes.session.as_deref() != Some(serial) || self.changes.mode != Mode::Waiting {
            return;
        }
        if self.request.is_some() {
            self.changes.check_again = true;
        } else {
            self.change_command("check-reply", cx);
        }
    }

    fn check_reply(&mut self, host: Arc<dyn TrustedHost>, choose: bool, cx: &mut Cx<Self>) -> bool {
        let Some(question) = self.work.question.as_mut() else {
            return false;
        };
        if question.request.text.trim().is_empty() || question.request.text.len() > 16 * 1024 {
            self.status = "Write a request of up to 16 KiB.".into();
            cx.invalidate();
            return true;
        }
        let saved = question.saved;
        let request = question.request.clone();
        if request.base != self.work.base.as_deref().unwrap_or_default() {
            self.edit_question(cx);
            return true;
        }
        // Reopening during the worker call must retry this same question,
        // even if Rex never opens. Only a failed local save permits edits.
        question.saved = true;
        self.keep(cx);
        self.changes.mode = Mode::Waiting;
        self.changes.answer = None;
        self.changes.compared = false;
        self.tab = 3;
        self.results = request.text.clone();
        self.refresh(cx);
        let app = self.work.app.clone();
        let client = self.client.clone();
        let notify = cx.messenger();
        let status = if choose {
            "Preparing the request…"
        } else if saved {
            "Checking for a reply…"
        } else {
            "Saving the request…"
        };
        self.trusted_job(status, cx, move |id, cancel| {
            let draft = match host.ask(&request) {
                Ok(None) if choose && !cancel.load(Ordering::Acquire) => return Ok(Answer::Picker(host.agent_request(&request, &cancel).map(|r| r.map(Box::new)).map_err(|e| e.to_string()))),
                Ok(None) => return Ok(Answer::Pending),
                Ok(Some(draft)) => draft,
                Err(error) if !saved => return Ok(Answer::Unsent(error.to_string())),
                Err(error) => return Err(error),
            };
            ensure!(!cancel.load(Ordering::Relaxed), "Check cancelled.");
            let changed = Arc::new(AtomicBool::new(false));
            let current = id.clone();
            let dirty = changed.clone();
            let files = client.review_paths(&app, &draft)?;
            let paths = files.into_iter().chain(client.question_paths(&app, &request.id)?);
            let watcher = watch::watch(paths, move |_| {
                if !dirty.swap(true, Ordering::AcqRel) {
                    notify.send(Msg::ReviewChanged(current.clone()));
                }
            });
            let review = client.review_reply(&app, &draft, &request.base, &host.review_example()?, cancel.clone())?;
            ensure!(!cancel.load(Ordering::Relaxed), "Check cancelled.");
            ensure!(host.ask(&request)?.as_deref() == Some(&draft), "The reply changed. Refresh the review.");
            let files = if review.files.is_empty() { "No source files changed.".to_owned() } else { format!("Changed files    {}", review.files.join(", ")) };
            let Some(preview) = review.preview else {
                let description = format!("{}\n{files}\n\n{}", request.text, describe(&review.checked));
                return Ok(Answer::Reply { review: None, description });
            };
            let lines = preview_lines(&preview);
            let (description, details_at, sample) = comparison(&request.text, &review.checked, &lines, &files);
            let reviewed = Review { id, draft, token: review.token, changed, _watch: watcher, files, sample, details_at };
            Ok(Answer::Reply { review: Some(Box::new(reviewed)), description })
        });
        true
    }

    pub(super) fn change_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let Some(actions) = &self.changes.actions else { return false };
        if command == "review-access" {
            actions.hub.send(HubEvent::Author(crate::drafts::Owner::Author, "otalk-access".into()));
            return true;
        }
        if command == "defer-change" && self.changes.embedded() && self.changes.mode == Mode::Waiting && self.changes.cancel() {
            self.request = None;
            self.changes.running = None;
        }
        if self.request.is_some() {
            if command == "ask-change" && !self.changes.active() {
                self.changes.open_after_load = true;
                return true;
            }
            return false;
        }
        let host = actions.host.clone();
        match command {
            "ask-change" if self.changes.editing() => self.changes.page.focus(cx),
            "view-question" if self.changes.embedded() && self.changes.mode == Mode::Waiting => {
                self.changes.show_question = !self.changes.show_question;
                cx.invalidate();
            }
            "revise-request" if self.can_ask() && !self.changes.editing() => {
                let Some(question) = self.work.question.as_mut().filter(|q| q.saved) else { return false };
                self.changes.original = Some(question.clone());
                question.saved = false;
                question.request.id = request_id();
                self.changes.answer = None;
                self.changes.compared = false;
                self.edit_question(cx);
                self.keep(cx);
            }
            "ask-change" if self.can_ask() => {
                self.changes.original = self.work.question.clone();
                if self.work.question.as_ref().is_some_and(|q| q.saved) {
                    return self.check_reply(host, false, cx);
                }
                self.edit_question(cx);
            }
            "ask-change" => {
                self.status = "Finish the current edit before asking for a change.".into();
                cx.invalidate();
            }
            "ask-rex" | "ask-local" if self.changes.editing() => {
                if let Some(question) = self.work.question.as_mut() {
                    question.local = command == "ask-local";
                    self.schedule_save(cx);
                }
            }
            "send-request" if self.can_ask() && self.changes.editing() => return self.check_reply(host, false, cx),
            "choose-agent" if self.can_ask() && !self.changes.embedded() && self.changes.mode == Mode::Reply => {
                let Some(question) = self.work.question.as_ref().filter(|q| q.saved && !q.local) else { return false };
                // A reply can arrive while the editor is closed. Going
                // back to its terminal must keep the reviewed draft.
                let request = question.request.clone();
                self.trusted_job("Opening the agent picker…", cx, move |_, cancel| Ok(Answer::Picker(host.agent_request(&request, &cancel).map(|r| r.map(Box::new)).map_err(|e| e.to_string()))));
            }
            "choose-agent"
                if self.can_ask() && self.changes.workspace.is_none() && (self.changes.mode == Mode::Waiting || self.changes.editing() && self.work.question.as_ref().is_some_and(|q| !q.local)) =>
            {
                return self.check_reply(host, true, cx);
            }
            "check-reply" if self.can_ask() && self.work.question.as_ref().is_some_and(|q| q.saved) => return self.check_reply(host, false, cx),
            "defer-change" | "cancel-change" if self.changes.active() => {
                let cancelled = command == "cancel-change" && self.changes.editing();
                if cancelled {
                    self.work.question = self.changes.original.take();
                }
                self.changes.hide();
                self.changes.screen = None;
                let empty = self.work.question.as_ref().is_some_and(|q| !q.saved && q.request.text.trim().is_empty());
                if empty {
                    self.work.question = None;
                }
                self.keep(cx);
                self.results.clear();
                self.tab = 1;
                self.status = if cancelled {
                    "Edit cancelled."
                } else if empty {
                    "Request cleared."
                } else {
                    "Request saved."
                }
                .into();
                self.refresh(cx);
            }
            "compare-windows" if self.changes.screen.is_none() => {
                let Some(draft) = self.compare_target().map(str::to_owned) else { return false };
                self.trusted_job("Opening the preview windows…", cx, move |_, cancel| {
                    let name = match host.compare(&draft) {
                        Ok(name) => name,
                        Err(error) => return Ok(Answer::CompareFailed(error.to_string())),
                    };
                    let screen = Screen { name, draft, host };
                    ensure!(!cancel.load(Ordering::Relaxed), "Preview cancelled.");
                    Ok(Answer::Screen(screen))
                });
            }
            "stop-preview" => {
                let Some(mut screen) = self.changes.screen.take() else { return false };
                self.trusted_job("Closing the preview…", cx, move |_, _| {
                    host.stop_preview(&screen.name)?;
                    screen.name.clear();
                    Ok(Answer::Stopped)
                });
            }
            _ => return false,
        }
        true
    }

    fn can_accept(&self, cx: &Cx<Self>) -> bool {
        self.changes.mode == Mode::Reply && self.changes.compared && self.changes.current().is_some() && self.can_ask() && self.changes.visible(cx)
    }

    fn accept_review(&mut self, id: &str, cx: &mut Cx<Self>) {
        if !self.can_accept(cx) {
            return;
        }
        let Some(review) = self.changes.current().filter(|r| r.id == id) else { return };
        let Some(question) = self.work.question.clone().filter(|q| q.saved) else { return };
        let Some(actions) = &self.changes.actions else { return };
        let (draft, token, changed) = (review.draft.clone(), review.token.clone(), review.changed.clone());
        let host = actions.host.clone();
        let app = self.work.app.clone();
        let client = self.client.clone();
        self.trusted_job("Applying the reply…", cx, move |id, cancel| {
            let current = host.ask(&question.request)?.context("The reply is no longer available.")?;
            ensure!(draft == current && !changed.load(Ordering::Acquire), "The reply changed. Refresh the review.");
            ensure!(!cancel.load(Ordering::Relaxed), "Apply cancelled.");
            let request = Request { version: VERSION, app, id, window: None, base: Some(question.request.base), operation: Operation::Apply { draft } };
            Ok(Answer::Applied(Box::new(client.apply_reviewed(request, &token, cancel))))
        });
    }

    pub(super) fn finished(&mut self, finish: Finish, cx: &mut Cx<Self>) {
        if self.request.as_deref() != Some(&finish.id) {
            return;
        }
        let cancelled = self.changes.running.take().is_some_and(|flag| flag.load(Ordering::Relaxed));
        match finish.result {
            Ok(Answer::Applied(response)) => {
                if response.error.is_none() {
                    self.work.question = None;
                    self.changes.hide();
                    self.changes.screen = None;
                } else {
                    self.changes.answer = None;
                    self.changes.compared = false;
                }
                self.done(Kind::Apply, self.generation, *response, None, cx);
                return;
            }
            Ok(Answer::Screen(screen)) if !cancelled && self.compare_target() == Some(screen.draft.as_str()) => {
                self.status = "Preview open".into();
                self.changes.screen = Some(screen);
                self.tab = 3;
            }
            Ok(Answer::Screen(_)) => self.status = "Preview cancelled.".into(),
            Ok(Answer::CompareFailed(error)) => {
                self.status = format!("Couldn’t open the preview windows. {error}");
            }
            Ok(Answer::Stopped) => self.status = "Preview closed.".into(),
            Ok(Answer::Unsent(error)) => {
                if let Some(question) = self.work.question.as_mut() {
                    question.saved = false;
                }
                self.edit_question(cx);
                self.keep(cx);
                self.status = format!("Request not saved. {error}");
            }
            Ok(Answer::Picker(result)) if self.changes.mode == Mode::Reply => {
                self.status = match result {
                    _ if cancelled => "The review is still open.".into(),
                    Ok(Some(agent)) => {
                        self.changes.compared = false;
                        self.attach(*agent, cx);
                        "Review the reply before accepting it.".into()
                    }
                    Ok(None) => "Choose an agent in Rex.".into(),
                    Err(reason) => reason.replace(['\n', '\r'], " "),
                };
            }
            Ok(answer @ (Answer::Pending | Answer::Picker(_))) => {
                self.changes.mode = Mode::Waiting;
                let question = self.work.question.as_ref().unwrap();
                self.results = question.request.text.clone();
                self.status = match answer {
                    _ if cancelled => "Request saved here.".into(),
                    Answer::Picker(Ok(Some(agent))) => {
                        self.attach(*agent, cx);
                        String::new()
                    }
                    Answer::Picker(Ok(None)) => "Choose an agent in Rex. Your request is saved here.".into(),
                    Answer::Picker(Err(error)) => {
                        self.results.push_str(&format!("\n\n{error}"));
                        "Rex couldn’t open. Your request is saved here.".into()
                    }
                    _ if self.changes.embedded() => String::new(),
                    _ => "No reply yet. Your request is saved here.".into(),
                };
                // The agent can answer a saved request from any local client.
                // Watch the question even when this window has no terminal.
                if !cancelled && self.changes.session.is_none() {
                    self.follow_question(request_id(), cx);
                }
            }
            Ok(Answer::Reply { .. }) | Err(_) if cancelled && self.changes.mode == Mode::Waiting => self.status = "Check cancelled.".into(),
            Ok(Answer::Reply { review, description }) => {
                self.changes.mode = Mode::Reply;
                self.changes.answer = review;
                self.results = description;
                self.status = if self.changes.answer.is_none() {
                    "The reply failed its checks. The app is unchanged."
                } else if self.changes.current().is_none() {
                    "The reply changed. Refresh the review."
                } else {
                    "Reply checked. Review the changes."
                }
                .into();
            }
            Err(error) => {
                if self.changes.mode == Mode::Reply {
                    self.changes.answer = None;
                    self.changes.compared = false;
                }
                self.status = "Review the results.".into();
                self.results = error;
                self.tab = 3;
            }
        }
        self.request = None;
        self.refresh(cx);
        if std::mem::take(&mut self.changes.check_again)
            && !cancelled
            && let Some(serial) = self.changes.session.clone()
        {
            self.question_changed(&serial, cx);
        }
    }

    pub(super) fn compared(&mut self, id: &str, cx: &mut Cx<Self>) {
        if self.changes.current().is_some_and(|review| review.id == id) && !self.changes.compared && self.changes.visible(cx) {
            self.changes.compared = true;
            cx.invalidate();
        }
    }

    pub(super) fn review_changed(&mut self, id: &str, cx: &mut Cx<Self>) {
        if self.changes.answer.as_ref().is_some_and(|review| review.id == id) {
            self.changes.compared = false;
            self.changes.retire_preview();
            if self.request.is_none() {
                self.status = "The reply changed. Refresh the review.".into();
            }
            cx.invalidate();
        }
    }

    pub(super) fn change_description(&self) -> String {
        // The split view pins the file list and comparison above the report.
        let report = self.changes.current().filter(|_| self.changes.embedded()).and_then(|r| self.results.get(r.details_at..)).unwrap_or(&self.results);
        if let Some(screen) = &self.changes.screen { format!("Preview screen “{}”\nThe two windows use sample records.\n\n{report}", screen.name) } else { report.to_owned() }
    }

    fn note_visible_review(&self, cx: &mut Cx<Self>) {
        if !self.changes.compared
            && self.changes.visible(cx)
            && let Some(review) = self.changes.current()
        {
            let id = review.id.clone();
            let to = cx.messenger();
            cx.after_flush(move |_| {
                to.send(Msg::Compared(id));
            });
        }
    }

    fn accept_button(&self, cx: &mut Cx<Self>) -> Button {
        let id = self.changes.current().filter(|_| self.can_accept(cx)).map(|review| review.id.clone());
        Button::new("Accept").height(m::CONTROL_HEIGHT + 4.).enabled(id.is_some()).on_click(cx.listener(move |author: &mut Author, _: &olo_kit::ClickEvent, cx| {
            // Check the origin while the kit is still dispatching the click.
            if !olo_kit::agent::invoking()
                && cx.is_window_active()
                && let Some(id) = &id
            {
                author.accept_review(id, cx);
            }
        }))
    }

    pub(super) fn agent_view(&self, cx: &mut Cx<Self>) -> Element {
        let workspace = self.changes.workspace.as_ref().unwrap();
        self.note_visible_review(cx);
        let button = |name: &'static str, command: &'static str| Button::new(name).height(m::CONTROL_HEIGHT + 4.).min_width(0.).on_click(cx.msg_with(move |_| Msg::Command(command)));
        let ready = self.request.is_none();
        let text = self.work.question.as_ref().map_or("", |q| q.request.text.as_str());
        let heading = div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap(px(m::TIGHT))
            .child(div().flex_1().min_w_0().child(StringView::new(short(text)).bold(true).cut(true)))
            .child(button("Edit", "revise-request").enabled(ready));
        let mut companion = div().flex().flex_col().flex_1().min_h_0().min_w_0().gap(px(m::TIGHT));
        let waiting = self.changes.mode == Mode::Waiting && self.results == text;
        if waiting {
            let mut title = div().flex().flex_shrink_0().items_center().h(px(m::CONTROL_HEIGHT + 4.)).child(div().flex_1().child(StringView::new("Review").bold(true).height(m::CONTROL_HEIGHT + 4.)));
            if text != short(text) {
                let label = if self.changes.show_question { "Hide Request" } else { "Show Request" };
                title = title.child(button(label, "view-question").enabled(ready));
            }
            companion = companion.child(title);
        } else if let Some(review) = self.changes.current() {
            let mut pair = div().flex().gap(px(m::TIGHT)).flex_shrink_0();
            let stack = workspace.companion_width(cx) < 480.;
            if stack {
                pair = pair.flex_col();
            }
            for (label, value) in ["Installed", "Proposed"].into_iter().zip(&review.sample) {
                let item = div().min_w_0().child(StringView::new(format!("{label}    {value}")).cut(true));
                pair = pair.child(if stack { item } else { item.flex_1() });
            }
            companion = companion.child(StringView::new(review.files.clone()).height(m::CONTROL_HEIGHT + 4.).cut(true)).child(pair);
        }
        companion = if waiting && !self.changes.show_question {
            let well = olo_kit::canvas(|g, b| {
                let palette = olo_kit::theme::palette();
                let b = style::snap(g, b);
                style::fill_rect(g, b, style::c(palette.document_background));
                style::sunken(g, b, &palette, false);
            })
            .absolute()
            .inset_0();
            let empty = EmptyState::new("Waiting for a reply").detail("The agent’s checked draft and examples will appear here.");
            companion.child(div().relative().flex_1().min_h_0().child(well).child(div().absolute().inset_0().child(empty)))
        } else {
            companion.child(div().flex_1().min_h_0().child(&self.details))
        };
        let mut narrow_status = None;
        let mut footer = div().flex().flex_shrink_0().items_center().justify_end().gap(px(m::TIGHT));
        if !self.status.is_empty() {
            let status = StringView::new(self.status.clone()).wrap(true);
            if f32::from(cx.viewport_size().width) >= 720. {
                footer = footer.child(div().flex_1().min_w_0().child(status));
            } else {
                narrow_status = Some(status);
            }
        }
        footer = footer.child(button("Defer", "defer-change").enabled(ready || self.changes.mode == Mode::Waiting));
        footer = if !ready {
            footer.child(button("Cancel", "cancel"))
        } else if self.changes.current().is_some() {
            let compare = if self.changes.screen.is_some() { button("Close Preview", "stop-preview") } else { button("Compare", "compare-windows") };
            footer.child(compare).child(self.accept_button(cx))
        } else if self.changes.mode == Mode::Reply {
            footer.child(button("Refresh Review", "check-reply"))
        } else {
            footer.child(button("Check for Reply", "check-reply"))
        };
        let mut body = div().size_full().flex().flex_col().p(px(m::SPACING)).gap(px(m::TIGHT)).child(heading).child(workspace.body(companion, cx));
        if let Some(status) = narrow_status {
            body = body.child(status);
        }
        body.child(footer)
    }

    fn change_key(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &event.keystroke;
        if key.composing || event.is_held || self.changes.page.read(cx).composing() {
            return;
        }
        let mods = key.modifiers;
        let command = match key.key.as_str() {
            "escape" if self.request.is_some() => "cancel",
            "escape" => "defer-change",
            "enter" if mods.control && !mods.alt && !mods.shift && self.changes.editing() => {
                if self.work.question.as_ref().is_some_and(|q| q.local) {
                    "send-request"
                } else {
                    "choose-agent"
                }
            }
            _ => return,
        };
        if self.operation(command, cx) {
            cx.stop_propagation();
        }
    }

    pub(super) fn change_view(&self, cx: &mut Cx<Self>) -> Element {
        let app = self.info["manifest"]["name"].as_str().unwrap_or(&self.work.app);
        let title = if self.changes.editing() {
            format!("What should change in {app}?")
        } else {
            self.work.question.as_ref().and_then(|q| q.request.rule.as_ref()).map_or_else(|| format!("Request for {app}"), |rule| format!("Request for {rule}"))
        };
        let gap = px(m::WINDOW_INSET / 2.);
        let local = self.work.question.as_ref().is_some_and(|q| q.local);
        let mut heading = div().flex().items_center().flex_shrink_0().gap(gap).child(div().flex_1().min_w_0().child(StringView::new(title).bold(true).cut(true)));
        if !local && self.changes.mode == Mode::Reply {
            heading = heading.child(Button::new("Choose Agent…").enabled(self.request.is_none()).on_click(cx.msg_with(|_| Msg::Command("choose-agent"))));
        }
        let mut body = div().flex().flex_col().flex_1().min_h_0().p(px(m::SPACING)).gap(gap).child(heading);
        if self.changes.editing() {
            let choices = div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(m::WINDOW_INSET))
                .child(RadioButton::new("Ask with Rex", !local).on_select(cx.msg_with(|_| Msg::Command("ask-rex"))))
                .child(RadioButton::new("Save here for later", local).on_select(cx.msg_with(|_| Msg::Command("ask-local"))));
            body = body.child(div().flex_1().min_h_0().child(&self.changes.page)).child(choices).child(StringView::new("Your records and notes stay out of the prompt.").wrap(true));
        } else {
            body = body.child(div().flex_1().min_h_0().child(&self.details));
            self.note_visible_review(cx);
        }
        if !self.status.is_empty() {
            body = body.child(StringView::new(self.status.clone()).wrap(true));
        }
        let compact = f32::from(cx.viewport_size().width) < 480.;
        let button = |name: &'static str, command: &'static str| {
            Button::new(name).min_width(if compact { 0. } else { m::BUTTON_MIN_WIDTH }).height(m::CONTROL_HEIGHT + 4.).on_click(cx.msg_with(move |_| Msg::Command(command)))
        };
        let mut footer = div().flex().flex_shrink_0().items_center().justify_end().gap(gap);
        if self.request.is_some() {
            footer = footer.child(button("Cancel", "cancel"));
        } else {
            if self.changes.editing() {
                footer = footer.child(button("Cancel", "cancel-change"));
            } else if self.changes.mode == Mode::Waiting {
                footer = footer.child(button("Choose Agent…", "choose-agent"));
            } else if self.changes.current().is_some() {
                footer = if self.changes.screen.is_some() { footer.child(button("Stop Preview", "stop-preview")) } else { footer.child(button("Compare", "compare-windows")) };
            }
            footer = footer.child(button("Defer", "defer-change"));
            footer = match self.changes.mode {
                Mode::Editing => {
                    let valid = self.work.question.as_ref().is_some_and(|q| !q.request.text.trim().is_empty());
                    let action = if local { button("Ask", "send-request") } else { button("Choose Agent…", "choose-agent") };
                    footer.child(action.enabled(valid))
                }
                Mode::Reply if self.changes.current().is_some() => footer.child(self.accept_button(cx)),
                Mode::Reply => footer.child(button("Refresh Review", "check-reply")),
                _ => footer.child(button("Check for Reply", "check-reply")),
            };
        }
        body.child(footer).capture_key_down(cx.listener(|author: &mut Author, event: &KeyDownEvent, cx| author.change_key(event, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Permission;
    use olo_kit::{
        TextInputEvent, View as _,
        lint::{self, Lint},
    };
    use otalk_package::{Package, Proof, Registry};
    use otalk_tools::{Client, requests};
    use serde_json::json;
    use std::sync::mpsc;

    #[test]
    fn a_long_example_shows_the_change_above_the_shared_controls() {
        let entries = |name: &str| Some([vec!["Same".into(); 20], vec![name.to_owned(); 2]].concat());
        let lines = [entries("Monday"), entries("Atlas")];
        let (text, start, _) = comparison("Group by project.", &json!({}), &lines, "app.otalk");
        assert!(text[start..].starts_with("Only before\nMonday\n\nOnly after\nAtlas\n\nBefore\nSame"));
        assert!(text.contains("Monday\nMonday\n\nAfter\nSame"));
        assert!(text.contains("Atlas\nAtlas"));
    }

    #[test]
    fn the_comparison_includes_changed_checks_and_skips_hidden_controls() {
        use otalk_runtime::{Node, View};
        let sample = |label: &str| {
            let check = Node { kind: "Check".into(), props: [("label".to_owned(), json!(label))].into(), ..Default::default() };
            let mut nodes = vec![check];
            for property in ["secret", "hidden", "away"] {
                let child = Node { kind: "Text".into(), props: [("content".into(), json!("private"))].into(), ..Default::default() };
                nodes.push(Node { kind: "Column".into(), props: [(property.into(), json!(true))].into(), children: vec![child], ..Default::default() });
            }
            json!({"view":View { nodes, ..Default::default() }})
        };
        let result = json!({"before":sample("Marked"),"after":sample("Paid")});
        let (review, details_at, _) = comparison("Rename the check.", &json!({}), &preview_lines(&result), "app.otalk");
        assert!(review.starts_with("Rename the check.\napp.otalk\n\nInstalled    Marked    unchecked\nProposed    Paid    unchecked"), "{review}");
        assert!(review[details_at..].starts_with("Before\nMarked    unchecked\n\nAfter\nPaid    unchecked"));
        assert_eq!(review.matches("Installed").count(), 1);
        assert_eq!(review.matches("Proposed").count(), 1);
        assert_eq!(review.matches("Paid").count(), 2);
        assert!(!review.contains("private"));
    }

    #[test]
    fn named_controls_still_compare_the_words_on_screen() {
        use otalk_runtime::{Node, View};
        let sample = |kind: &str, mut props: serde_json::Value| {
            props["name"] = json!("Status");
            let control = Node { kind: kind.into(), props: serde_json::from_value(props).unwrap(), ..Default::default() };
            json!({"view":View { nodes: vec![control], ..Default::default() }})
        };
        for (kind, before, after) in [
            ("Check", json!({"label":"Marked"}), json!({"label":"Paid"})),
            ("Switch", json!({"label":"Marked"}), json!({"label":"Paid"})),
            ("Field", json!({"text":"","hint":"Marked"}), json!({"text":"","hint":"Paid"})),
            ("Editor", json!({"hint":"Marked"}), json!({"hint":"Paid"})),
            ("Choices", json!({"options":["All","Marked"]}), json!({"options":["All","Paid"]})),
            ("Text", json!({"content":"Marked","value":"State"}), json!({"content":"Paid","value":"State"})),
        ] {
            let rendered = json!({"before":sample(kind, before),"after":sample(kind, after)});
            let (output, _, _) = comparison("Rename it.", &json!({}), &preview_lines(&rendered), "app.otalk");
            assert_eq!(output.matches("Marked").count(), 2, "{kind} {output}");
            assert_eq!(output.matches("Paid").count(), 2, "{kind} {output}");
        }
    }

    #[test]
    fn preview_distinguishes_a_missing_proposal_from_an_empty_screen() {
        let blank = json!({"view":otalk_runtime::View::default()});
        let preview = super::super::preview;
        assert!(!preview(&json!({"before":blank,"after":null})).contains("Proposed view"));
        assert!(preview(&json!({"before":blank,"after":blank})).contains("Proposed view"));
    }

    struct Local {
        registry: Registry,
        changes: mpsc::Sender<String>,
        unavailable: AtomicBool,
    }

    impl TrustedHost for Local {
        fn compare(&self, draft: &str) -> Result<String> {
            ensure!(!self.unavailable.load(Ordering::Acquire), "No preview screen.");
            self.changes.send(draft.into())?;
            Ok("preview-one".into())
        }

        fn stop_preview(&self, screen: &str) -> Result<()> {
            self.changes.send(screen.into())?;
            Ok(())
        }

        fn permissions(&self) -> Result<Vec<Permission>> {
            Ok(vec![Permission { label: "Read entries".into(), operation: "selected".into() }])
        }

        fn review(&self, operation: &str, revoke: bool, _: crate::ReviewWindow) -> Result<()> {
            self.changes.send(format!("Confirm {operation} {revoke}"))?;
            Ok(())
        }

        fn ask(&self, request: &ChangeRequest) -> Result<Option<String>> {
            requests::ask(&self.registry, "counter", &request.id, &request.base, request.rule.as_deref(), &request.text)
        }

        fn choose_agent(&self, request: &ChangeRequest, cancel: &AtomicBool) -> Result<()> {
            let pending = requests::pending(&self.registry, "counter")?;
            let saved = &pending["requests"][0];
            ensure!(saved["id"] == request.id && saved["base"] == request.base && saved["text"] == request.text && saved["rule"] == json!(request.rule));
            ensure!(!cancel.load(Ordering::Acquire));
            self.changes.send(request.id.clone())?;
            ensure!(!self.unavailable.swap(false, Ordering::AcqRel), "Rex is unavailable.");
            Ok(())
        }
    }

    #[test]
    fn cancelling_a_check_ignores_a_late_reply_and_its_queued_recheck() -> Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        otalk_tools::activate(&registry, &registry.propose(Package::create("counter", "Counter", "local")?)?, "install")?;
        let (send, _observe) = mpsc::channel();
        let host = Arc::new(Local { registry, changes: send, unavailable: true.into() });
        let actions = Actions { host, hub: Proxy::new(|_| {}) };
        let editor = super::super::open(root.path(), "counter", "Counter", "otalk-ask", None, Some(actions));
        lint::until_drawn(&editor, "the empty request", |a, _| a.changes.editing());
        lint::drawn(&editor, |cx| cx.headless_text_input(TextInputEvent::Insert("Explain each press.".into())));
        lint::until_drawn(&editor, "the requested text", |a, _| a.work.question.as_ref().is_some_and(|q| q.request.text == "Explain each press."));
        assert!(lint::drawn(&editor, |cx| cx.update_main_view(|a: &mut Author, cx| a.command("send-request", cx)).unwrap()));
        lint::until_drawn(&editor, "the saved question", |a, _| a.request.is_none() && a.changes.mode == Mode::Waiting);
        lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                let question = a.work.question.as_ref().unwrap().request.id.clone();
                let review =
                    Review { id: "check".into(), draft: "draft".into(), token: "test".into(), changed: Arc::default(), _watch: None, files: String::new(), sample: Default::default(), details_at: 0 };
                let checked = Answer::Reply { review: Some(Box::new(review)), description: "Late reply".into() };
                for result in [Ok(checked), Ok(Answer::Pending), Err("Check cancelled.".to_owned())] {
                    // Hold the worker's reply while a change notification and Cancel arrive.
                    a.request = Some("check".into());
                    a.changes.running = Some(Arc::default());
                    a.changes.session = Some("session".into());
                    a.question_changed("session", cx);
                    assert!(a.changes.check_again);
                    assert!(a.changes.cancel());
                    a.message(Msg::Host(Finish { id: "check".into(), result }), cx);
                    assert!(a.request.is_none() && a.changes.running.is_none() && !a.changes.check_again);
                    assert!(a.changes.mode == Mode::Waiting && a.changes.current().is_none() && !a.changes.compared);
                    assert_eq!(a.work.question.as_ref().unwrap().request.id, question);
                    assert_eq!(a.results, "Explain each press.");
                }
            })
            .unwrap();
        });
        editor.close();
        Ok(())
    }

    #[test]
    fn choosing_an_agent_retries_the_same_saved_question_after_reopening() -> Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        otalk_tools::activate(&registry, &registry.propose(Package::create("counter", "Counter", "local")?)?, "install")?;
        let (send, observe) = mpsc::channel();
        let host = Arc::new(Local { registry: registry.clone(), changes: send, unavailable: true.into() });
        let open = || {
            let actions = Actions { host: host.clone(), hub: Proxy::new(|_| {}) };
            super::super::open(root.path(), "counter", "Counter", "otalk-ask", None, Some(actions))
        };
        let command = |w: &olo_kit::WindowHandle<Author>, key: &'static str| lint::drawn(w, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        let wait = |w: &olo_kit::WindowHandle<Author>| lint::until_drawn(w, "the saved question", |a, _| a.request.is_none() && a.changes.mode == Mode::Waiting);
        let editor = open();
        lint::until_drawn(&editor, "the empty request", |a, _| a.changes.editing());
        lint::drawn(&editor, |cx| cx.headless_text_input(TextInputEvent::Insert("Explain each press.".into())));
        lint::until_drawn(&editor, "the requested text", |a, _| a.work.question.as_ref().is_some_and(|q| q.request.text == "Explain each press."));
        assert_eq!(requests::pending(&registry, "counter")?["requests"], json!([]));
        assert!(observe.try_recv().is_err());
        lint::drawn(&editor, |cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("ctrl-enter").unwrap(), is_held: false }));
        wait(&editor);
        let id = observe.try_recv()?;
        lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, _| {
                assert!(a.work.question.as_ref().unwrap().saved);
                assert!(a.results.contains("Rex is unavailable."), "{}", a.results);
                assert!(a.status.contains("saved"), "{}", a.status);
            })
            .unwrap()
        });
        assert!(command(&editor, "defer-change"));
        editor.close();
        let reopened = open();
        wait(&reopened);
        assert!(command(&reopened, "check-reply"));
        wait(&reopened);
        assert!(observe.try_recv().is_err());
        assert!(command(&reopened, "choose-agent"));
        wait(&reopened);
        assert_eq!(observe.try_recv()?, id);
        let pending = requests::pending(&registry, "counter")?;
        assert_eq!(pending["requests"].as_array().unwrap().len(), 1);
        assert_eq!(pending["requests"][0]["id"], id);
        assert!(command(&reopened, "revise-request"));
        lint::until_drawn(&reopened, "a separate editable copy", move |a, _| {
            a.changes.editing() && a.work.question.as_ref().is_some_and(|q| !q.saved && q.request.id != id && q.request.text == "Explain each press.")
        });
        assert!(command(&reopened, "cancel-change"));
        assert_eq!(requests::pending(&registry, "counter")?, pending);
        reopened.close();
        Ok(())
    }

    #[test]
    fn editing_a_draft_retires_its_comparison_before_another_can_open() -> Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let package = Package::create("counter", "Counter", "local")?;
        let source = String::from_utf8(package.files["app.otalk"].clone())?;
        otalk_tools::activate(&registry, &registry.propose(package)?, "install")?;
        let (send, observe) = mpsc::channel();
        let host = Arc::new(Local { registry, changes: send, unavailable: false.into() });
        let actions = Actions { host: host.clone(), hub: Proxy::new(|_| {}) };
        let editor = super::super::open(root.path(), "counter", "Counter", "otalk-source", None, Some(actions));
        let wait = || lint::until_drawn(&editor, "the checked draft", |a, _| a.request.is_none());
        let command = |key: &'static str| lint::drawn(&editor, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        let edit = |note: &str| {
            let text = format!("{source}\n// {note}\n");
            lint::drawn(&editor, move |cx| {
                cx.update_main_view(|a: &mut Author, cx| {
                    a.work.files.insert("app.otalk".into(), text);
                    a.changed(cx);
                    assert!(a.changes.screen.is_none());
                    assert!(!a.change_description().contains("Preview screen"));
                })
                .unwrap()
            })
        };
        wait();
        edit("First");
        assert!(command("check"));
        wait();
        assert!(command("compare-windows"));
        wait();
        let first = observe.try_recv()?;
        edit("Second");
        assert_eq!(observe.recv_timeout(std::time::Duration::from_secs(5))?, "preview-one");
        assert!(command("check"));
        wait();
        // A reply that arrives after the edit must not claim the second draft.
        lint::drawn(&editor, move |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                assert_ne!(a.compare_target(), Some(first.as_str()));
                let screen = Screen { name: "late".into(), draft: first, host };
                a.request = Some("late".into());
                a.finished(Finish { id: "late".into(), result: Ok(Answer::Screen(screen)) }, cx);
                assert!(a.changes.screen.is_none());
            })
            .unwrap()
        });
        assert_eq!(observe.recv_timeout(std::time::Duration::from_secs(5))?, "late");
        assert!(command("compare-windows"));
        wait();
        assert!(!observe.try_recv()?.is_empty());
        assert!(command("stop-preview"));
        wait();
        editor.close();
        Ok(())
    }

    #[test]
    fn a_failed_first_save_can_be_deferred_edited_and_sent() -> Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        otalk_tools::activate(&registry, &registry.propose(Package::create("counter", "Counter", "local")?)?, "install")?;
        let blocked = registry.active_path("counter")?.with_file_name("questions");
        std::fs::write(&blocked, "Unavailable")?;
        let (send, observe) = mpsc::channel();
        let host = Arc::new(Local { registry: registry.clone(), changes: send, unavailable: false.into() });
        let actions = Actions { host, hub: Proxy::new(|_| {}) };
        let editor = super::super::open(root.path(), "counter", "Counter", "otalk-rules", None, Some(actions));
        let wait = || lint::until_drawn(&editor, "the request editor", |a, _| a.request.is_none());
        let command = |key: &'static str| lint::drawn(&editor, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        wait();
        assert!(command("ask-change"));
        lint::drawn(&editor, |cx| cx.headless_text_input(TextInputEvent::Insert("First wording".into())));
        lint::until_drawn(&editor, "the first wording", |a, _| a.work.question.as_ref().is_some_and(|q| q.request.text == "First wording"));
        assert!(command("choose-agent"));
        wait();
        lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, _| {
                assert!(a.changes.editing() && !a.work.question.as_ref().unwrap().saved);
                assert!(a.status.contains("not saved"), "{}", a.status);
            })
            .unwrap()
        });
        assert!(command("defer-change"));
        assert!(command("ask-change"));
        assert!(command("select-all"));
        lint::drawn(&editor, |cx| cx.headless_text_input(TextInputEvent::Insert("Show the next count.".into())));
        lint::until_drawn(&editor, "the amended wording", |a, _| a.work.question.as_ref().is_some_and(|q| q.request.text == "Show the next count."));
        std::fs::remove_file(blocked)?;
        assert!(command("ask-local"));
        assert!(!command("choose-agent"));
        assert!(command("send-request"));
        wait();
        let pending = requests::pending(&registry, "counter")?;
        assert_eq!(pending["requests"].as_array().unwrap().len(), 1);
        assert_eq!(pending["requests"][0]["text"], "Show the next count.");
        assert!(observe.try_recv().is_err());
        editor.close();
        Ok(())
    }

    #[test]
    fn a_permission_review_always_goes_through_the_host() -> Result<()> {
        use crate::permissions;
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let (send, observe) = mpsc::channel();
        let host = Arc::new(Local { registry: Registry::new(root.path()), changes: send, unavailable: false.into() });
        let access = permissions::open("Counter", host, crate::drafts::Owner::Author, None, Default::default());
        let wait = || lint::until_drawn(&access, "the available review actions", |w, _| w.available());
        wait();
        assert!(observe.try_recv().is_err());
        assert!(!lint::nodes(&access).iter().any(|n| n.value.as_deref() == Some("selected")));
        for revoke in [true, false] {
            access.messenger().send(permissions::Msg::Confirm(revoke));
            assert_eq!(observe.recv_timeout(std::time::Duration::from_secs(5))?, format!("Confirm selected {revoke}"));
            wait();
        }
        access.close();
        Ok(())
    }

    #[test]
    fn a_watched_question_checks_the_reply_and_rejects_a_later_edit() -> Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let receipt = otalk_tools::activate(&registry, &registry.propose(Package::create("counter", "Counter", "local")?)?, "install")?;
        let (send, observe) = mpsc::channel();
        let host = Arc::new(Local { registry: registry.clone(), changes: send, unavailable: false.into() });
        let actions = Actions { host, hub: Proxy::new(|_| {}) };
        let editor = super::super::open(root.path(), "counter", "Counter", "otalk-ask", None, Some(actions));
        lint::until_drawn(&editor, "the question", |a, _| a.changes.editing());
        lint::drawn(&editor, |cx| cx.headless_text_input(TextInputEvent::Insert("Name the number.".into())));
        lint::until_drawn(&editor, "the typed question", |a, _| a.work.question.as_ref().is_some_and(|q| q.request.text == "Name the number."));
        lint::drawn(&editor, |cx| cx.update_main_view(|a: &mut Author, cx| assert!(a.command("send-request", cx))).unwrap());
        lint::until_drawn(&editor, "the saved question", |a, _| a.request.is_none());
        lint::until_drawn(&editor, "the unanswered request", |a, _| a.changes.watching.is_some() && a.request.is_none());
        let item = &requests::pending(&registry, "counter")?["requests"][0];
        let agent = Client::new(root.path());
        let batch = agent.request(serde_json::from_value(json!({
            "version":1,"id":"label","op":"batch","app":"counter","base":receipt.revision,
            "edits":[{"edit":"replace","path":"app.otalk","old":"name: \"total\"","new":"name: \"total\", id: \"number\""}]
        }))?);
        ensure!(batch.result["valid"] == true);
        let draft = batch.result["draft"].as_str().unwrap();
        let reply = agent.request(serde_json::from_value(json!({
            "version":1,"id":"answer","op":"reply","app":"counter","base":receipt.revision,"draft":draft,"request":item["id"]
        }))?);
        ensure!(reply.ok);
        lint::until_drawn(&editor, "the checked reply", |a, cx| a.can_accept(cx));
        let review = lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, _| {
                assert!(a.results.contains("Changed files    app.otalk"));
                a.changes.current().unwrap().id.clone()
            })
            .unwrap()
        });
        let mut saved = registry.load("counter", draft)?;
        saved.base.files.get_mut("app.otalk").unwrap().extend_from_slice(b"\n// Another edit\n");
        registry.save(&saved, "another editor")?;
        lint::until_drawn(&editor, "a stale review", |a, cx| a.changes.current().is_none() && !a.can_accept(cx));
        lint::drawn(&editor, move |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                a.accept_review(&review, cx);
                assert!(a.request.is_none());
            })
            .unwrap()
        });
        assert_eq!(registry.status("counter")?.revision, receipt.revision);
        assert!(observe.try_recv().is_err());
        editor.close();
        Ok(())
    }

    #[test]
    fn a_local_answer_requires_explicit_acceptance_after_preview_and_defer() -> Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let receipt = registry.activate(&registry.propose(Package::create("counter", "Counter", "local")?)?, "test", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
        let (send, observe) = mpsc::channel();
        let host = Arc::new(Local { registry: registry.clone(), changes: send, unavailable: false.into() });
        let actions = || Some(Actions { host: host.clone(), hub: Proxy::new(|_| {}) });
        let editor = super::super::open(root.path(), "counter", "Counter", "otalk-rules", None, actions());
        let wait = |w: &olo_kit::WindowHandle<Author>| lint::until_drawn(w, "the local editor", |a, _| a.request.is_none());
        let command = |w: &olo_kit::WindowHandle<Author>, key: &'static str| lint::drawn(w, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        let details = |w: &olo_kit::WindowHandle<Author>| lint::drawn(w, |cx| cx.update_main_view(|a: &mut Author, _| a.results.clone()).unwrap());
        wait(&editor);
        assert!(command(&editor, "ask-change"));
        lint::drawn(&editor, |cx| cx.headless_text_input(TextInputEvent::Insert("Explain each press.".into())));
        lint::until_drawn(&editor, "an unsent request", |a, _| a.work.question.as_ref().is_some_and(|q| q.request.text == "Explain each press."));
        assert_eq!(requests::pending(&registry, "counter")?["requests"], json!([]));
        assert!(command(&editor, "send-request"));
        wait(&editor);
        let pending = requests::pending(&registry, "counter")?;
        let request = &pending["requests"][0];
        assert_eq!(request["text"], "Explain each press.");
        assert!(request["rule"].is_string());
        assert!(!command(&editor, "accept-change"));
        let guide = otalk_tools::guide("start");
        let hint = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0.replace("$app", "counter");
        let agent = Client::new(root.path());
        let response: Response = serde_json::from_str(
            &agent.json(
                &json!({"version":1,"id":"hint","app":"counter","base":receipt.revision,"op":"batch",
            "edits":[{"edit":"write","path":"layers/hint.otalk","text":hint}],
            "expect":[{"rule":"countHint","name":"Read the hint","assertion":"screen.has(\"Each press adds one.\")"}]})
                .to_string(),
            ),
        )?;
        assert!(response.ok && response.result["valid"] == true, "{response:?}");
        let draft = response.result["draft"].as_str().unwrap();
        let reply = agent.request(Request {
            version: VERSION,
            id: "reply".into(),
            app: "counter".into(),
            window: None,
            base: Some(receipt.revision.clone()),
            operation: Operation::Reply { request: request["id"].as_str().unwrap().into(), draft: draft.into() },
        });
        assert!(reply.ok, "{reply:?}");
        lint::until_drawn(&editor, "a reply to the saved request", |a, _| a.request.is_none() && a.changes.mode == Mode::Reply);
        let display = details(&editor);
        assert!(display.contains("Installed") && display.contains("Each press adds one."), "{display}");
        assert!(display.lines().take(5).any(|s| s.starts_with("Proposed")));
        assert!(command(&editor, "compare-windows"));
        wait(&editor);
        assert_eq!(observe.try_recv()?, draft);
        assert!(command(&editor, "stop-preview"));
        wait(&editor);
        assert_eq!(observe.try_recv()?, "preview-one");
        assert!(command(&editor, "defer-change"));
        editor.close();
        assert_eq!(registry.status("counter")?.revision, receipt.revision);
        let direct = super::super::open(root.path(), "counter", "Counter", "otalk-ask", None, actions());
        wait(&direct);
        assert_eq!(details(&direct), display);
        host.unavailable.store(true, Ordering::Release);
        assert!(command(&direct, "compare-windows"));
        wait(&direct);
        assert_eq!(details(&direct), display);
        assert!(observe.try_recv().is_err());
        direct.close();
        let reopened = super::super::open(root.path(), "counter", "Counter", "otalk-source", None, actions());
        wait(&reopened);
        assert!(command(&reopened, "ask-change"));
        wait(&reopened);
        assert_eq!(details(&reopened), display);
        assert!(!command(&reopened, "accept-change"));
        lint::until_drawn(&reopened, "the exact reply on screen", |a, cx| a.can_accept(cx));
        lint::drawn(&reopened, |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                let id = a.changes.current().unwrap().id.clone();
                a.accept_review("earlier reply", cx);
                assert!(a.request.is_none());
                a.accept_review(&id, cx);
                assert!(a.request.is_some());
            })
            .unwrap()
        });
        wait(&reopened);
        assert_ne!(registry.status("counter")?.revision, receipt.revision, "{}", details(&reopened));
        reopened.close();
        Ok(())
    }
}
