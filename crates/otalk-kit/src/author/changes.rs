//! Ask saves a local question. The terminal and its proposed edits stay
//! separate from the control that accepts a reviewed reply.

use anyhow::{Context as _, Result, ensure};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, KeyDownEvent, Menu, ParentElement as _, Proxy, Styled as _, div, metrics as m, px, style, tr, watch,
    widgets::{Button, EmptyState, RadioButton, StringView},
};
use otalk_tools::{Operation, Request, Response, VERSION, requests::CheckedReply};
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layer: Option<String>,
}

pub(crate) struct Actions {
    pub(crate) host: Arc<dyn TrustedHost>,
    pub(crate) hub: Proxy,
}

struct Screen {
    name: String,
    draft: String,
    review: Option<String>,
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
    StopFailed(Screen, String),
    Stopped,
    Applied(Box<Response>),
}

struct Review {
    id: String,
    reply: CheckedReply,
    token: otalk_tools::requests::ReviewToken,
    changed: Arc<AtomicBool>,
    _watch: Option<watch::Watch>,
    sample: [String; 2],
    overview: std::ops::Range<usize>,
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
    pub(super) standalone: bool,
    original: Option<Question>,
    mode: Mode,
    answer: Option<Box<Review>>,
    compared: bool,
    workspace: Option<agent::Workspace>,
    session: Option<String>,
    watching: Option<watch::Watch>,
    check_again: bool,
    show_question: bool,
    show_details: bool,
    screen: Option<Screen>,
    running: Option<Arc<AtomicBool>>,
}

impl Changes {
    pub(super) fn new(actions: Option<Actions>, open_after_load: bool, standalone: bool, cx: &mut Cx<Author>) -> Self {
        let page = cx.new_view(|_| Page::new(String::new(), style::PLAIN_SIZE, false, true));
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
                a.status = "".into();
                a.schedule_save(cx);
                cx.invalidate();
            }
        });
        Self {
            actions,
            page,
            open_after_load,
            standalone,
            original: None,
            mode: Mode::Hidden,
            answer: None,
            compared: false,
            workspace: None,
            session: None,
            watching: None,
            check_again: false,
            show_question: false,
            show_details: false,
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
        self.standalone = false;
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
pub(super) fn short(s: &str) -> String {
    let first = s.lines().next().unwrap_or_default();
    let end = first.char_indices().nth(40).map_or(first.len(), |(i, _)| i);
    if end < s.len() { format!("{}…", &first[..end]) } else { first.to_owned() }
}

fn changed_choices(lines: &super::PreviewLines) -> impl Iterator<Item = (&'static str, [&[String]; 2])> {
    let [before, after] = lines.each_ref().map(|p| p.as_ref().map_or(&[][..], |page| page.choices.as_slice()));
    before.iter().zip(after).filter_map(|((name, old), (other, new))| (name == other && old != new).then_some((*name, [old.as_slice(), new.as_slice()])))
}

fn sample<'a>(draft: &serde_json::Value, lines: &'a super::PreviewLines, alternatives: &mut [Option<(&'a str, &'a str)>; 2]) -> [String; 2] {
    let plan = &draft["summary"]["layers_plan"];
    let layers = |k: &str| {
        let names = super::items(&plan[k]).filter_map(serde_json::Value::as_str).collect::<Vec<_>>();
        if names.is_empty() { tr!("Base app").to_owned() } else { short(&names.join(", ")) }
    };
    let mut pair = lines.each_ref().map(|side| side.as_ref().map_or(&[][..], |page| page.lines.as_slice()));
    let same = pair[0] == pair[1];
    if same {
        let Some((_, choices)) = changed_choices(lines).next() else {
            return if plan["before"] != plan["after"] { [layers("before"), layers("after")] } else { Default::default() };
        };
        pair = choices;
    }
    let [before, after] = pair;
    // A new button between two existing controls must not look as if
    // it replaced the next one. Include a shared neighbor when it fits.
    let start = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    let end = before[start..].iter().rev().zip(after[start..].iter().rev()).take_while(|(a, b)| a == b).count();
    let changes = [&before[start..before.len() - end], &after[start..after.len() - end]];
    // A swap or two additions around the same choice can fit in full.
    // Showing only the first change would suggest a replacement.
    if changes.iter().all(|items| (1..=3).contains(&items.len())) && changes[0].iter().any(|item| changes[1].contains(item)) {
        let labels = changes.map(|items| items.join(" · "));
        if labels.iter().all(|line| line.chars().count() <= 40 && !line.contains('\n')) {
            return labels;
        }
    }
    if changes.iter().any(|items| items.is_empty()) {
        let context = if start >= 2 && !same && lines.iter().all(|p| p.as_ref().is_some_and(|page| page.swatch_captions.contains(&(start - 2)))) {
            before.get(start - 2)
        } else if start > 0 {
            before.get(start - 1)
        } else {
            before.get(before.len() - end)
        };
        // Fit the changed labels first. A long translated neighbor should
        // not displace the last button from a short group.
        let side = usize::from(changes[0].is_empty());
        let mut joined = String::new();
        for item in changes[side] {
            if !joined.is_empty() {
                joined.push_str(" · ");
            }
            joined.extend(item.chars().take(41));
            if joined.chars().count() > 40 {
                break;
            }
        }
        if let Some(label) = context {
            let combined = if start > 0 { format!("{label} · {joined}") } else { format!("{joined} · {label}") };
            if combined.chars().count() <= 40 && !combined.contains('\n') {
                return std::array::from_fn(|i| if i == side { combined.clone() } else { label.clone() });
            }
        }
        if changes[side].len() > 1 {
            return std::array::from_fn(|i| if i == side { short(&joined) } else { tr!("Not shown").to_owned() });
        }
    }
    std::array::from_fn(|i| {
        let Some(first) = changes[i].first() else { return tr!("Not shown").to_owned() };
        // The field name belongs with the short alternative. It must
        // not use up the space for the end of the regular hint.
        if !same && let Some([full, compact]) = lines[i].as_ref().and_then(|page| page.hints.get(&start)) {
            alternatives[i] = Some((first, compact));
            return full.clone();
        }
        short(first)
    })
}

// Put new and missing text in reach even if both windows start with a
// long toolbar or list. The full examples keep row order and duplicates.
fn changed_text(text: &mut String, lines: &super::PreviewLines, sample: [&str; 2]) {
    let [Some(before), Some(after)] = lines.each_ref().map(|page| page.as_ref().map(|page| &page.lines)) else { return };
    if before == after || before.len() + after.len() <= 12 {
        return;
    }
    let mut reordered = true;
    for (title, side, opposite, example) in [(tr!("Removed items"), before, after, sample[0]), (tr!("Added items"), after, before, sample[1])] {
        let mut remaining = std::collections::HashMap::new();
        for item in opposite {
            *remaining.entry(item).or_insert(0usize) += 1;
        }
        let mut unique = std::collections::HashSet::new();
        let mut changed = Vec::new();
        for line in side {
            if let Some(count) = remaining.get_mut(line)
                && *count != 0
            {
                *count -= 1;
                continue;
            }
            reordered = false;
            if !unique.insert(line) || example == line || example.split(" · ").any(|label| label == line.as_str()) {
                continue;
            }
            if changed.len() == 6 {
                changed.push("…".into());
                break;
            }
            changed.push(short(line));
        }
        if !changed.is_empty() {
            text.push_str(&format!("{title}\n{}\n\n", changed.join("\n")));
        }
    }
    if reordered {
        text.push_str(tr!("Reordered"));
        text.push_str("\n\n");
    }
}

fn comparison(question: &str, draft: &serde_json::Value, lines: &super::PreviewLines, files: &str, reply: Option<&CheckedReply>) -> (String, std::ops::Range<usize>, [String; 2]) {
    let example = reply.and_then(|r| r.example.as_ref());
    let mut alternatives = [None, None];
    let mut pair = sample(draft, lines, &mut alternatives);
    if example.is_some()
        && let [Some(before), Some(after)] = lines
    {
        // A click can take the two apps to different screens. Prefer
        // their distinct headings over the first navigation button.
        for (((page, other), label), alternative) in [(before, after), (after, before)].into_iter().zip(&mut pair).zip(&mut alternatives) {
            if let Some(title) = page.heading.and_then(|i| page.lines.get(i))
                && !other.lines.contains(title)
            {
                *label = short(title);
                *alternative = None;
            }
        }
    }
    let [old, new] = pair;
    let mut text = if old.is_empty() && new.is_empty() { String::new() } else { format!("{}    {old}\n{}    {new}\n\n", tr!("Installed"), tr!("Proposed")) };
    let start = text.len();
    // These lines also appear below the pinned samples in the split view.
    let mut shown = [old.as_str(), new.as_str()];
    for (i, side) in [tr!("Installed"), tr!("Proposed")].into_iter().enumerate() {
        if let Some((line, label)) = alternatives[i] {
            // The changed-items list must skip the whole field already shown.
            shown[i] = line;
            text.push_str(&format!("{side} · {}    {label}\n", tr!("Short")));
        }
    }
    if text.len() > start {
        text.push('\n');
    }
    let summary = &draft["summary"];
    let unchecked = super::items(&summary["unchecked_layers"]).filter_map(serde_json::Value::as_str).collect::<Vec<_>>();
    if draft["valid"] == true {
        let checks = if unchecked.is_empty() { tr!("Checks passed.") } else { tr!("Active checks passed.") };
        let access = super::items(&summary["new_access"]).filter_map(serde_json::Value::as_str).collect::<Vec<_>>();
        if !access.is_empty() {
            text.push_str(&format!("{}\n{}\n\n", tr!("The app requests new access."), access.join("\n")));
        } else if summary["recheck_access"] == true {
            text.push_str(&format!("{checks} {}\n\n", tr!("Review record access again after accepting this change.")));
        } else {
            text.push_str(&format!("{checks} {}\n\n", tr!("No new permissions requested.")));
        }
        let data = super::items(&summary["migrations"]).filter_map(serde_json::Value::as_str).collect::<Vec<_>>();
        if !data.is_empty() {
            text.push_str(&format!("{}\n{}\n\n", tr!("Data changes"), data.join("\n")));
        }
    }
    if !unchecked.is_empty() {
        text.push_str(&format!("{}\n{}\n\n", tr!("OTalk skipped checks for disabled layers."), unchecked.join(", ")));
    }
    if let Some(example) = example {
        text.push_str(if example.draft_steps.is_empty() {
            tr!("OTalk tried the same steps in both versions with sample data.")
        } else {
            tr!("OTalk tried extra steps in the proposed version using sample data.")
        });
        text.push_str("\n\n");
    }
    for (name, [before, after]) in changed_choices(lines) {
        let mut reordered = true;
        for (title, side, other) in [(tr!("Added items"), after, before), (tr!("Removed items"), before, after)] {
            let items: Vec<_> = side.iter().filter(|s| !other.contains(s)).cloned().collect();
            if !items.is_empty() {
                text.push_str(&format!("{name} · {title}\n{}\n\n", items.join(" · ")));
                reordered = false;
            }
        }
        if reordered {
            text.push_str(&format!("{name} · {}\n\n", tr!("Reordered")));
        }
    }
    if let Some(words) = reply.and_then(|r| r.summary.as_deref()) {
        text.push_str(&format!("{}\n{words}\n\n", tr!("Agent’s proposal")));
    }
    // An action can hide a whole page without removing any of its tools.
    // Show the complete states, in order, under Show Details.
    if example.is_none() {
        changed_text(&mut text, lines, shown);
    }
    text.push_str(&format!("{}\n{question}", tr!("Your request")));
    let overview = start..text.len();
    text.push_str(&format!("\n\n{files}\n\n"));
    text.push_str(&preview_text(lines, [tr!("Before"), tr!("After")]));
    text.push_str("\n\n");
    text.push_str(&describe(draft));
    (text, overview, [old, new])
}

impl Author {
    fn can_start_request(&self) -> bool {
        self.changes.actions.is_some() && self.work.base.is_some() && !self.dirty() && self.request.is_none()
    }

    fn can_ask(&self) -> bool {
        self.can_start_request() && !self.manager.pending()
    }

    pub(super) fn layer_request_label(&self) -> Option<&'static str> {
        if self.tab != 3 || !self.can_start_request() || self.changes.active() || self.older_layer().is_none() {
            return None;
        }
        Some(if self.work.question.is_some() { "Resume Request…" } else { "Ask an Agent…" })
    }

    fn requested_layer(&self) -> Option<usize> {
        let id = self.work.question.as_ref()?.layer.as_ref()?;
        self.layers.iter().position(|layer| layer == id)
    }

    fn compare_target(&self) -> Option<(&str, Option<&Review>)> {
        if self.changes.active() {
            self.changes.current().map(|review| (review.reply.draft.as_str(), Some(review)))
        } else if self.valid {
            self.draft.as_deref().map(|draft| (draft, None))
        } else {
            None
        }
    }

    fn owns_screen(&self, screen: &Screen) -> bool {
        self.compare_target().is_some_and(|(draft, review)| draft == screen.draft && review.map(|r| r.id.as_str()) == screen.review.as_deref())
    }

    pub(super) fn retire_stale_preview(&mut self) {
        if self.changes.screen.as_ref().is_some_and(|s| !self.owns_screen(s)) {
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
                .item("Close Preview", "stop-preview")
                .enabled(screen && self.request.is_none())
                .separator()
                .item("Review Access…", "review-access"),
        )
    }

    fn edit_question(&mut self, cx: &mut Cx<Self>) {
        let Some(base) = self.work.base.clone() else { return };
        self.changes.detach();
        let rule = (self.tab == 1).then(|| self.rules.get(self.choose[1]).cloned()).flatten();
        let question =
            self.work.question.get_or_insert_with(|| Question { request: ChangeRequest { id: request_id(), base: base.clone(), rule, text: String::new() }, saved: false, local: false, layer: None });
        if question.request.base != base {
            question.request.base = base;
            question.request.id = request_id();
            question.saved = false;
            self.status = "The app changed since you asked. Review your request before asking again.".into();
        } else {
            self.status = "".into();
        }
        self.changes.mode = Mode::Editing;
        self.changes.retire_preview();
        self.tab = 3;
        self.changes.page.update(cx, |page, cx| page.set(&question.request.text, style::PLAIN_SIZE, true, cx));
        self.changes.page.focus(cx);
        cx.invalidate();
    }

    fn trusted_job(&mut self, status: &'static str, cx: &mut Cx<Self>, job: impl FnOnce(String, Arc<AtomicBool>) -> Result<Answer> + Send + 'static) {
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
        self.changes.show_details = false;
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
            let reply = match host.ask_with_summary(&request) {
                Ok(None) if choose && !cancel.load(Ordering::Acquire) => return Ok(Answer::Picker(host.agent_request(&request, &cancel).map(|r| r.map(Box::new)).map_err(|e| e.to_string()))),
                Ok(None) => return Ok(Answer::Pending),
                Ok(Some(reply)) => reply,
                Err(error) if !saved => return Ok(Answer::Unsent(error.to_string())),
                Err(error) => return Err(error),
            };
            ensure!(!cancel.load(Ordering::Relaxed), tr!("Check canceled."));
            let changed = Arc::new(AtomicBool::new(false));
            let current = id.clone();
            let dirty = changed.clone();
            let files = client.review_paths(&app, &reply.draft)?;
            let paths = files.into_iter().chain(client.question_paths(&app, &request.id)?);
            let watcher = watch::watch(paths, move |_| {
                if !dirty.swap(true, Ordering::AcqRel) {
                    notify.send(Msg::ReviewChanged(current.clone()));
                }
            });
            let opening = if reply.example.is_some() { Default::default() } else { host.review_example()? };
            let review = client.review_proposal(&app, &request.id, &reply, &request.base, &opening, cancel.clone())?;
            ensure!(!cancel.load(Ordering::Relaxed), tr!("Check canceled."));
            ensure!(host.ask_with_summary(&request)?.as_ref() == Some(&reply), tr!("The reply changed. Refresh the review."));
            let files = if review.files.is_empty() { tr!("No source files changed.").to_owned() } else { format!("{}    {}", tr!("Changed files"), review.files.join(", ")) };
            let Some(preview) = review.preview else {
                let description = format!("{}\n{files}\n\n{}", request.text, describe(&review.checked));
                return Ok(Answer::Reply { review: None, description });
            };
            let lines = preview_lines(&preview);
            let (description, overview, sample) = comparison(&request.text, &review.checked, &lines, &files, Some(&reply));
            let reviewed = Review { id, reply, token: review.token, changed, _watch: watcher, sample, overview };
            Ok(Answer::Reply { review: Some(Box::new(reviewed)), description })
        });
        true
    }

    pub(super) fn change_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let Some(actions) = &self.changes.actions else { return false };
        if command == "review-access" {
            actions.hub.send(HubEvent::Author(crate::drafts::Owner::Author, "otalk-access".into(), olo_kit::agent::take_invocation_activation(cx)));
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
            "ask-layer" if self.layer_request_label().is_some() => {
                if self.work.question.is_some() {
                    self.manager.reset();
                    return self.change_command("ask-change", cx);
                }
                let Some((id, _, _, version)) = self.older_layer() else { return false };
                let Some(base) = self.work.base.clone() else { return false };
                let text = tr!("Help me turn “{}” back on in version {}. Adapt it if needed and check that my other changes still work.", self.manager.label(id), version);
                let request = ChangeRequest { id: request_id(), base, rule: None, text };
                self.work.question = Some(Question { request, saved: false, local: false, layer: Some(id.to_owned()) });
                self.manager.reset();
                self.results.clear();
                self.changes.original = None;
                self.edit_question(cx);
            }
            "ask-change" if self.changes.editing() => self.changes.page.focus(cx),
            "view-question" if self.changes.embedded() && self.changes.mode == Mode::Waiting => {
                self.changes.show_question = !self.changes.show_question;
                cx.invalidate();
            }
            "view-details" if self.changes.current().is_some() => {
                self.changes.show_details = !self.changes.show_details;
                self.refresh(cx);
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
                let layer = self.requested_layer();
                let cancelled = command == "cancel-change" && self.changes.editing();
                if cancelled {
                    self.work.question = self.changes.original.take();
                }
                let close = self.changes.standalone;
                self.changes.hide();
                self.changes.screen = None;
                let empty = self.work.question.as_ref().is_some_and(|q| !q.saved && q.request.text.trim().is_empty());
                if empty {
                    self.work.question = None;
                }
                self.keep(cx);
                // A request opened from the app has no prior source tab.
                // Return to the app instead of showing unrelated rules.
                if close {
                    cx.request_close();
                    return true;
                }
                self.results.clear();
                if let Some(index) = layer {
                    self.choose[2] = index;
                    self.tab = 2;
                } else {
                    self.tab = 1;
                }
                self.status = if cancelled {
                    "Edit canceled."
                } else if empty {
                    "Request cleared."
                } else {
                    "Request saved."
                }
                .into();
                self.refresh(cx);
            }
            "compare-windows" if self.changes.screen.is_none() => {
                let Some((draft, reviewed)) = self.compare_target() else { return false };
                let draft = draft.to_owned();
                let review = reviewed.map(|r| r.id.clone());
                let answer = reviewed.map(|r| (r.reply.clone(), r.token.clone()));
                self.trusted_job("Opening the preview windows…", cx, move |_, cancel| {
                    let opened = match answer {
                        Some((reply, token)) => host.compare_reviewed(&reply, &token, cancel),
                        None => host.compare(&draft),
                    };
                    let name = match opened {
                        Ok(name) => name,
                        Err(error) => return Ok(Answer::CompareFailed(error.to_string())),
                    };
                    Ok(Answer::Screen(Screen { name, draft, review, host }))
                });
            }
            "stop-preview" => {
                let Some(mut screen) = self.changes.screen.take() else { return false };
                self.trusted_job("Closing the preview…", cx, move |_, _| {
                    if let Err(error) = host.stop_preview(&screen.name) {
                        // Keep the handle for a retry. Dropping it would try to stop the screen again.
                        return Ok(Answer::StopFailed(screen, error.to_string()));
                    }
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
        let (reply, token, changed) = (review.reply.clone(), review.token.clone(), review.changed.clone());
        let host = actions.host.clone();
        let app = self.work.app.clone();
        let client = self.client.clone();
        self.trusted_job("Applying the reply…", cx, move |id, cancel| {
            let current = host.ask_with_summary(&question.request)?.context(tr!("The reply is no longer available."))?;
            ensure!(reply == current && !changed.load(Ordering::Acquire), tr!("The reply changed. Refresh the review."));
            ensure!(!cancel.load(Ordering::Relaxed), tr!("Apply canceled."));
            let request = Request { version: VERSION, app, id, window: None, base: Some(question.request.base), operation: Operation::Apply { draft: reply.draft } };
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
                let layer = self.requested_layer().filter(|_| response.error.is_none());
                if response.error.is_none() {
                    let close = self.changes.standalone && !self.dirty();
                    self.work.question = None;
                    self.changes.hide();
                    self.changes.screen = None;
                    if close {
                        self.request = None;
                        self.work.base = response.revision;
                        self.keep(cx);
                        cx.request_close();
                        return;
                    }
                } else {
                    self.changes.answer = None;
                    self.changes.compared = false;
                }
                self.done(Kind::Apply, self.generation, *response, None, cx);
                if let Some(index) = layer {
                    self.choose[2] = index;
                    self.tab = 2;
                }
                return;
            }
            Ok(Answer::Screen(screen)) if !cancelled && self.owns_screen(&screen) => {
                self.status = "Preview open".into();
                self.changes.screen = Some(screen);
                self.tab = 3;
            }
            Ok(Answer::Screen(_)) => self.status = "Preview canceled.".into(),
            Ok(Answer::CompareFailed(_)) if cancelled => self.status = "Preview canceled.".into(),
            Ok(Answer::CompareFailed(error)) => {
                self.status = tr!("Couldn’t open the preview windows. {}", error).into();
            }
            Ok(Answer::StopFailed(screen, error)) => {
                if self.owns_screen(&screen) {
                    self.changes.screen = Some(screen);
                }
                self.status = error.replace(['\n', '\r'], " ").into();
            }
            Ok(Answer::Stopped) => self.status = "Preview closed.".into(),
            Ok(Answer::Unsent(error)) => {
                if let Some(question) = self.work.question.as_mut() {
                    question.saved = false;
                }
                self.edit_question(cx);
                self.keep(cx);
                self.status = tr!("Request not saved. {}", error).into();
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
                    Err(reason) => reason.replace(['\n', '\r'], " ").into(),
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
                        "".into()
                    }
                    Answer::Picker(Ok(None)) => "Choose an agent in Rex. Your request is saved here.".into(),
                    Answer::Picker(Err(error)) => {
                        self.results.push_str(&format!("\n\n{error}"));
                        "Rex couldn’t open. Your request is saved here.".into()
                    }
                    _ if self.changes.embedded() => "".into(),
                    _ => "No reply yet. Your request is saved here.".into(),
                };
                // The agent can answer a saved request from any local client.
                // Watch the question even when this window has no terminal.
                if !cancelled && self.changes.session.is_none() {
                    self.follow_question(request_id(), cx);
                }
            }
            Ok(Answer::Reply { .. }) | Err(_) if cancelled && self.changes.mode == Mode::Waiting => self.status = "Check canceled.".into(),
            Ok(Answer::Reply { review, description }) => {
                if self.changes.workspace.as_ref().is_some_and(|workspace| workspace.idle_picker(cx)) {
                    self.changes.detach();
                }
                self.changes.mode = Mode::Reply;
                self.changes.answer = review;
                self.results = description;
                self.status = if self.changes.answer.is_none() {
                    "The reply failed its checks. The app is unchanged."
                } else if self.changes.current().is_none() {
                    "The reply changed. Refresh the review."
                } else {
                    ""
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
        let mut report = self.results.as_str();
        if let Some(review) = self.changes.answer.as_deref() {
            // The split view already pins both examples above the report.
            let start = if self.changes.embedded() { review.overview.start } else { 0 };
            let end = if self.changes.show_details { report.len() } else { review.overview.end };
            report = report.get(start..end).unwrap_or(report);
        }
        if let Some(screen) = &self.changes.screen { format!("{}\n{}\n\n{report}", tr!("Preview screen “{}”", screen.name), tr!("The two windows use sample records.")) } else { report.to_owned() }
    }

    fn details_button(&self, cx: &Cx<Self>) -> Button {
        Button::new(if self.changes.show_details { "Hide Details" } else { "Show Details" })
            .id("change-details")
            .enabled(self.request.is_none() && self.changes.current().is_some())
            .on_click(cx.msg_with(|_| Msg::Command("view-details")))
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

    fn review_actions(&self, footer: Element, min_width: f32, cx: &mut Cx<Self>) -> Element {
        let (label, command) = if self.changes.screen.is_some() { ("Close Preview", "stop-preview") } else { ("Compare", "compare-windows") };
        let compare = Button::new(label).height(m::CONTROL_HEIGHT + 4.).min_width(min_width).on_click(cx.msg_with(move |_| Msg::Command(command)));
        footer.child(compare).child(self.accept_button(cx))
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
            let title = div()
                .flex()
                .items_center()
                .flex_shrink_0()
                .child(div().flex_1().child(StringView::new("Review").bold(true).height(m::CONTROL_HEIGHT + 4.)))
                .child(self.details_button(cx).height(m::CONTROL_HEIGHT + 4.));
            companion = companion.child(title);
            if review.sample.iter().any(|s| !s.is_empty()) {
                let [old, new] = &review.sample;
                let labels = [StringView::new(format!("{}    {old}", tr!("Installed"))), StringView::new(format!("{}    {new}", tr!("Proposed")))];
                let width = workspace.companion_width(cx);
                let beside = width >= 480. && labels.iter().all(|line| line.lines_at((width - m::TIGHT) * 0.5) == 1);
                let mut pair = div().flex().gap(px(m::TIGHT)).flex_shrink_0();
                if !beside {
                    pair = pair.flex_col();
                }
                for label in labels {
                    let item = div().min_w_0().child(label.cut(true));
                    pair = pair.child(if beside { item.flex_1() } else { item });
                }
                companion = companion.child(pair);
            }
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
            self.review_actions(footer, 0., cx)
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
            tr!("What should change in {}?", app)
        } else {
            self.work.question.as_ref().and_then(|q| q.request.rule.as_ref()).map_or_else(|| tr!("Request for {}", app), |rule| tr!("Request for {}", rule))
        };
        let gap = px(m::WINDOW_INSET / 2.);
        let compact = f32::from(cx.viewport_size().width) < 480.;
        let local = self.work.question.as_ref().is_some_and(|q| q.local);
        let mut heading = div().flex().items_center().flex_shrink_0().gap(gap).child(div().flex_1().min_w_0().child(StringView::new(title).bold(true).cut(true)));
        if self.changes.current().is_some() {
            heading = heading.child(self.details_button(cx));
        }
        if self.changes.mode == Mode::Waiting || !local && self.changes.mode == Mode::Reply {
            heading = heading.child(Button::new("Choose Agent…").enabled(self.request.is_none()).on_click(cx.msg_with(|_| Msg::Command("choose-agent"))));
        }
        let mut body = div().flex().flex_col().flex_1().min_h_0().p(px(m::SPACING)).gap(gap).child(heading);
        if self.changes.editing() {
            let choices = div().flex().flex_shrink_0();
            let choices = if compact { choices.flex_col().items_start().gap(px(m::TIGHT)) } else { choices.items_center().gap(px(m::WINDOW_INSET)) };
            let choices = choices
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
        let min_width = if compact { 0. } else { m::BUTTON_MIN_WIDTH };
        let button = |name: &'static str, command: &'static str| Button::new(name).min_width(min_width).height(m::CONTROL_HEIGHT + 4.).on_click(cx.msg_with(move |_| Msg::Command(command)));
        let mut footer = div().flex().flex_shrink_0().items_center().justify_end().gap(gap);
        if self.request.is_some() {
            footer = footer.child(button("Cancel", "cancel"));
        } else {
            if self.changes.editing() {
                footer = footer.child(button("Cancel", "cancel-change"));
            }
            footer = footer.child(button("Defer", "defer-change"));
            footer = match self.changes.mode {
                Mode::Editing => {
                    let valid = self.work.question.as_ref().is_some_and(|q| !q.request.text.trim().is_empty());
                    let action = if local { button("Ask", "send-request") } else { button("Choose Agent…", "choose-agent") };
                    footer.child(action.enabled(valid))
                }
                Mode::Reply if self.changes.current().is_some() => self.review_actions(footer, min_width, cx),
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
        let entries = |name: &str| Some(super::super::PreviewPage { lines: [vec!["Same".into(); 20], vec![name.to_owned(); 2], vec![format!("{name} total")]].concat(), ..Default::default() });
        let lines = [entries("Monday"), entries("Atlas")];
        let (text, start, _) = comparison("Group by project.", &json!({}), &lines, "app.otalk", None);
        assert!(text[start].starts_with("Removed items\nMonday total\n\nAdded items\nAtlas total\n\nYour request"));
        assert!(text.contains("Monday\nMonday\nMonday total\n\nAfter\nSame"));
        assert!(text.contains("Atlas\nAtlas"));
    }

    #[test]
    fn adding_a_command_keeps_the_next_control_out_of_the_replacement_pair() {
        let calc =
            |extras: &[&str]| Some(super::super::PreviewPage { lines: ["Basic", "Degrees"].iter().chain(extras).chain(["Display"].iter()).map(|s| s.to_string()).collect(), ..Default::default() });
        let original = calc(&[]);
        let extended = calc(&["Add 20%", "Remove 20% tax"]);
        let draft = json!({"summary":{"layers_plan":{"before":[],"after":["tax-twenty"]}}});
        let (_, _, [before, after]) = comparison("Adjust the tax.", &draft, &[original.clone(), extended.clone()], "layers/tax-twenty.otalk", None);
        assert!(before.contains("Degrees") && after.contains("Degrees"));
        assert!(after.contains("Add 20%") && after.contains("Remove 20% tax"));
        assert!(!before.contains("Display") && !after.contains("Display"));
        let (_, _, undo) = comparison("Remove the tax commands.", &json!({}), &[extended, original], "layers/tax-twenty.otalk", None);
        assert_eq!(undo, [after, before]);
    }

    #[test]
    fn a_swatch_uses_its_caption_and_all_the_new_buttons_in_the_review() {
        use otalk_runtime::{Node, View};

        let control = |kind: &str, props| Node { kind: kind.into(), props: serde_json::from_value(props).unwrap(), ..Default::default() };
        let page = |caption: &str, color: &str, fill: &str, extra: bool| {
            let mut nodes = vec![control("Text", json!({"content":caption,"emphasis":true})), control("Text", json!({"content":color,"fill":fill}))];
            if extra {
                nodes.push(control("Button", json!({"label":"private","private":true})));
                nodes.extend(["Fir", "Copper", "Iris"].map(|label| control("Button", json!({"label":label}))));
            }
            nodes.push(control("Button", json!({"label":"Reset"})));
            json!({"view":View { nodes, ..Default::default() }})
        };
        let compare = |before, after| {
            let steps = vec![otalk_check::Step::Click { key: "session-color".into() }];
            let example = otalk_tools::ReplyExample { width: Some(1080), height: Some(560), steps, draft_steps: vec![] };
            let reply = CheckedReply { draft: "palette".into(), summary: Some("Try the presets.".into()), example: Some(example) };
            let lines = preview_lines(&json!({"before":before,"after":after}));
            comparison("Add presets.", &json!({}), &lines, "palette.otalk", Some(&reply))
        };
        let plain = page("Session Color", "#0000e5", "#0000e5", false);
        let extended = page("Session Color", "#0000e5", "#0000e5", true);
        let (text, overview, pair) = compare(plain.clone(), extended.clone());
        assert_eq!(pair, ["Session Color", "Session Color · Fir · Copper · Iris"]);
        assert!(!text[..overview.end].contains("#0000e5") && !text.contains("private"));
        assert!(text[overview.end..].contains("#0000e5\nFir\nCopper\nIris\nReset"));
        assert_eq!(compare(extended, plain.clone()).2, [pair[1].clone(), pair[0].clone()]);
        assert_eq!(compare(plain, page("Session Color", "#247055", "#247055", false)).2, ["#0000e5", "#247055"]);
        let localized = |extra| page("Couleur de la session", "#123456", "#123456", extra);
        assert_eq!(compare(localized(false), localized(true)).2, [tr!("Not shown"), "Fir · Copper · Iris"]);
        let number = |extra| page("Ticket", "#123456", "#ffffff", extra);
        assert_eq!(compare(number(false), number(true)).2[0], "#123456");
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
        let (review, overview, _) = comparison("Rename the check.", &json!({"valid":true,"summary":{"recheck_access":true}}), &preview_lines(&result), "app.otalk", None);
        assert!(review.starts_with("Installed    Marked    unchecked\nProposed    Paid    unchecked"), "{review}");
        assert!(review[overview.clone()].contains("Review record access again"));
        assert!(review[overview.end..].starts_with("\n\napp.otalk\n\nBefore\nMarked    unchecked\n\nAfter\nPaid    unchecked"));
        assert_eq!(review.matches("Installed").count(), 1);
        assert_eq!(review.matches("Proposed").count(), 1);
        assert_eq!(review.matches("Paid").count(), 2);
        assert!(!review.contains("private"));
    }

    #[test]
    fn the_same_click_can_disable_an_action_without_changing_its_caption() {
        let disabled = tr!("Disabled");
        let marked = format!("Export ({disabled})");
        let run = |guard: &str| {
            let source = r#"app Log {
                state editing = false
                view {
                    Button("Edit", id: "edit", press: () => editing = true)
                    Button("This Week", name: "This Week", id: "week", disabled: GUARD, press: () => {})
                    Button(CAPTION, id: "export", disabled: true, press: () => {})
                }
            }"#
            .replace("GUARD", guard)
            .replace("CAPTION", &json!(marked).to_string());
            let program = otalk_lang::compile(otalk_lang::Inputs { app: &source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
            otalk_check::preview(Arc::new(program), &Default::default(), &[otalk_check::Step::Click { key: "edit".into() }]).unwrap()
        };
        let lines = preview_lines(&json!({"before":run("false"), "after":run("editing")}));
        let (_, _, [before, after]) = comparison("Keep the week while editing.", &json!({}), &lines, "app.otalk", None);
        assert_eq!(before, "This Week");
        assert_eq!(after, format!("This Week    {disabled}"));
        for side in lines.into_iter().flatten() {
            assert!(side.lines.contains(&marked), "{side:?}");
        }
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
            let (output, _, _) = comparison("Rename it.", &json!({}), &preview_lines(&rendered), "app.otalk", None);
            assert_eq!(output.matches("Marked").count(), 2, "{kind} {output}");
            assert_eq!(output.matches("Paid").count(), 2, "{kind} {output}");
        }
    }

    #[test]
    fn empty_fields_compare_both_hints_without_guessing_which_one_fits() {
        use otalk_runtime::{Node, View};
        let field = |props| Node { kind: "Field".into(), props: serde_json::from_value(props).unwrap(), ..Default::default() };
        let side = |name: &str, hint: &str, compact: &str| {
            let mut nodes = vec![
                field(json!({"name":name, "text":"", "hint":hint, "compact_hint":compact})),
                field(json!({"name":"Filled", "text":"12", "hint":"unused full", "compact_hint":"unused short"})),
                field(json!({"name":"Empty", "hint":"", "compact_hint":"unused"})),
                field(json!({"many_lines":true, "hint":"Notes", "compact_hint":"unused"})),
                field(json!({"secret":true, "hint":"private", "compact_hint":"unused"})),
                field(json!({"private":true, "hint":"private", "compact_hint":"unused"})),
            ];
            nodes.extend(vec![field(json!({"text":"sample"})); 4]);
            json!({"view": View { nodes, ..Default::default() }})
        };
        for (name, hint, compact) in [("Amount", "Enter a number, for example 12.5", "12.5"), ("Find theme", "Find a terminal theme by name", "Find theme")] {
            let rendered = json!({"before":side(name, name, ""), "after":side(name, hint, compact)});
            let (text, overview, pair) = comparison("Revise the hint.", &json!({}), &preview_lines(&rendered), "app.otalk", None);
            assert_eq!(pair, [name, hint]);
            assert!(text[overview.clone()].contains("Proposed · Short") && text[overview.clone()].contains(compact), "{text}");
            assert!(text[overview.end..].contains(&format!("{hint}    Short    {compact}")));
            assert!(!text.contains("private") && !text.contains("unused") && !text[overview].contains("Added items"));
        }
        let rendered = json!({"before":side("Amount", "Enter an amount", "10"), "after":side("Amount", "Enter an amount", "12.5")});
        let (text, overview, _) = comparison("Change the short example.", &json!({}), &preview_lines(&rendered), "app.otalk", None);
        assert!(text[overview].contains("Installed · Short    Amount    10\nProposed · Short    Amount    12.5"), "{text}");

        let long = "例".repeat(200);
        let rendered = json!({"before":side("Amount", "Amount", ""), "after":side(&long, &long, &format!("12.5{long}"))});
        let (text, overview, pair) = comparison("Keep the summary short.", &json!({}), &preview_lines(&rendered), "app.otalk", None);
        assert_eq!(pair[1].chars().count(), 41);
        assert!(text[overview.clone()].contains("12.5") && !text[..overview.end].contains(&long));
    }

    #[test]
    fn a_vault_review_shows_the_swapped_buttons_and_only_the_new_durations() {
        use otalk_runtime::{Node, View};

        let node = |kind: &str, props, children| Node { kind: kind.into(), props: serde_json::from_value(props).unwrap(), children, ..Default::default() };
        let side = |commands: [&str; 2], minutes: &[u32], open| {
            let tools = commands.into_iter().chain(["share", "access", "revoke"]).map(|action| node("VaultAction", json!({"action":action}), vec![])).collect();
            let parts = vec![
                node("VaultTools", json!({}), tools),
                node("VaultEntries", json!({"name":"private name", "value":"private entry"}), vec![]),
                node("VaultLifetime", json!({"minutes":minutes, "always":true, "custom":true}), vec![]),
            ];
            let vault = node("RexVault", json!({"preview":open}), parts);
            json!({"view":View { nodes:vec![vault], ..Default::default() }})
        };
        let review = |open, reorder| {
            let before = side(["new", "passwords"], &[15, 60, 480], open);
            let after = side(if reorder { ["passwords", "new"] } else { ["new", "passwords"] }, &[15, 30, 60, 90, 480], open);
            let lines = preview_lines(&json!({"before":before, "after":after}));
            let steps = vec![otalk_check::Step::Command { key: "workspace".into(), action: "change".into(), args: vec!["vault:open".into()] }];
            let example = otalk_tools::ReplyExample { width: None, height: None, steps, draft_steps: vec![] };
            let reply = CheckedReply { draft: "vault".into(), summary: Some("Try the vault.".into()), example: Some(example) };
            comparison("Change the vault.", &json!({"valid":true}), &lines, "vault.otalk", Some(&reply))
        };
        let (text, overview, pair) = review(true, true);
        assert_eq!(pair, ["New Secret… · Add from Passwords…", "Add from Passwords… · New Secret…"]);
        assert!(text[overview.clone()].contains("Share For · Added items\n30 minutes · 90 minutes"), "{text}");
        assert!(!text[overview.clone()].contains("15 minutes"));
        assert!(text[overview.end..].contains("15 minutes · 30 minutes · 1 hour · 90 minutes · 8 hours · Custom… · Always"));
        assert!(!text.contains("private"));
        let (_, _, durations) = review(true, false);
        assert_eq!(durations, ["1 hour", "30 minutes · 1 hour · 90 minutes"]);
        let (closed, _, _) = review(false, true);
        assert!(!closed.contains("minutes") && !closed.contains("New Secret") && !closed.contains("private"));
        // A terminal example can move the link without opening the vault.
        let at = |position: &str| {
            let link = node("VaultLink", json!({"position":position}), vec![]);
            let private = node("VaultEntries", json!({"name":"private name"}), vec![]);
            let vault = node("RexVault", json!({"preview":false}), vec![link, private]);
            json!({"view":View { nodes:vec![vault], ..Default::default() }})
        };
        let lines = preview_lines(&json!({"before":at("bottom"),"after":at("top")}));
        let (summary, _, position) = comparison("Move the link.", &json!({"valid":true}), &lines, "vault.otalk", None);
        assert!(position[0].contains("Bottom") && position[1].contains("Top"), "{position:?}");
        assert!(summary.contains("Secrets Vault") && !summary.contains("private"));
    }

    #[test]
    fn a_review_names_the_screen_reached_after_discard_and_preserves_control_order_in_details() {
        let steps = vec![otalk_check::Step::Click { key: "discard".into() }];
        let simulate = |to: &str| {
            let source = r#"app Notes {
                state page = "edit"
                view {
                    if page == "edit" { Button("Discard", id: "discard", press: () => page = DESTINATION) }
                    if page == "log" {
                        Button("Previous", id: "back", press: () => {})
                        Text("This week", name: "Week of", style: .heading)
                        Text("No entries this week.", style: .heading)
                    }
                    if page == "check" {
                        Confirmation("Discard this entry?", "Discard Entry", id: "ask",
                            cancel_label: "Keep Editing", accept: () => page = "log", cancel: () => page = "edit")
                    }
                }
            }"#
            .replace("DESTINATION", &json!(to).to_string());
            let program = otalk_lang::compile(otalk_lang::Inputs { app: &source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
            otalk_check::preview(Arc::new(program), &Default::default(), &steps).unwrap()
        };
        let lines = preview_lines(&json!({"before":simulate("log"),"after":simulate("check")}));
        let example = otalk_tools::ReplyExample { width: None, height: None, steps, draft_steps: vec![] };
        let reply = CheckedReply { draft: "notes".into(), summary: Some("Choose Discard to see both options.".into()), example: Some(example) };
        let (text, overview, pair) = comparison("Ask before discarding.", &json!({}), &lines, "app.otalk", Some(&reply));
        assert_eq!(pair, ["No entries this week.", "Discard this entry?"]);
        assert!(text[overview.clone()].contains(tr!("OTalk tried the same steps in both versions with sample data.")));
        assert!(!text[overview.clone()].contains(tr!("OTalk tried extra steps in the proposed version using sample data.")));
        let details = &text[overview.end..];
        assert!(details.contains("Previous\nWeek of    This week\nNo entries this week."), "{details}");
        assert!(details.contains("Keep Editing\nDiscard Entry"), "{details}");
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

        fn compare_reviewed(&self, reply: &CheckedReply, _: &requests::ReviewToken, _: otalk_check::StopFlag) -> Result<String> {
            self.compare(&format!("reply:{}", reply.draft))
        }

        fn stop_preview(&self, screen: &str) -> Result<()> {
            ensure!(!self.unavailable.load(Ordering::Acquire), "Someone else is controlling or acting on this screen.");
            self.changes.send(screen.into())?;
            Ok(())
        }

        fn permissions(&self) -> Result<Vec<Permission>> {
            Ok(vec![Permission { label: "Read entries".into(), detail: None, operation: "selected".into(), can_revoke: true }])
        }

        fn review(&self, operation: &str, revoke: bool, _: crate::ReviewWindow) -> Result<()> {
            self.changes.send(format!("Confirm {operation} {revoke}"))?;
            Ok(())
        }

        fn ask(&self, request: &ChangeRequest) -> Result<Option<String>> {
            requests::ask(&self.registry, "counter", &request.id, &request.base, request.rule.as_deref(), &request.text)
        }

        fn ask_with_summary(&self, request: &ChangeRequest) -> Result<Option<CheckedReply>> {
            requests::ask_with_summary(&self.registry, "counter", &request.id, &request.base, request.rule.as_deref(), &request.text)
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
                let review = Review {
                    id: "check".into(),
                    reply: CheckedReply { draft: "draft".into(), summary: None, example: None },
                    token: Default::default(),
                    changed: Arc::default(),
                    _watch: None,
                    sample: Default::default(),
                    overview: 0..0,
                };
                let checked = Answer::Reply { review: Some(Box::new(review)), description: "Late reply".into() };
                for result in [Ok(checked), Ok(Answer::Pending), Err("Check canceled.".to_owned())] {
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
                assert_ne!(a.compare_target().map(|(id, _)| id), Some(first.as_str()));
                let screen = Screen { name: "late".into(), draft: first, review: None, host };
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
        let access = permissions::open("Counter", host, crate::drafts::Owner::Author, None, Default::default(), None, None);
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
        let root = tempfile::tempdir()?;
        // The picker can only look for agents in this empty profile.
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("HOME", root.path()).env("PATH", root.path()).env("OLO_LANGUAGE", "en").env("REX_SERVER_SOCKET", root.path().join("absent.sock"));
        })
        .is_some()
        {
            return Ok(());
        }
        let _lint = Lint::new();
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
        let profile = root.path().to_owned();
        lint::drawn(&editor, move |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                let id = a.work.question.as_ref().unwrap().request.id.clone();
                let handoff = olo_rex_manage::Otalk { title: "Counter".into(), prompt: "Name the number.".into(), folder: profile.clone() };
                a.attach(agent::Request { id, profile, handoff, launch: Arc::new(|| anyhow::bail!("No agent should start.")) }, cx);
                a.refresh(cx);
            })
            .unwrap();
        });
        lint::until_drawn(&editor, "the empty picker", |_, cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_str() == "Copy Prompt")));
        let item = &requests::pending(&registry, "counter")?["requests"][0];
        let agent = Client::new(root.path());
        let batch = agent.request(serde_json::from_value(json!({
            "version":1,"id":"label","op":"batch","app":"counter","base":receipt.revision,
            "edits":[
                {"edit":"replace","path":"app.otalk","old":"name: \"total\"","new":"name: \"total\", id: \"number\""},
                {"edit":"replace","path":"app.otalk","old":"Button(\"Add one\",","new":"Button(\"Add one\", id: \"sample-add\","}
            ]
        }))?);
        ensure!(batch.result["valid"] == true);
        let draft = batch.result["draft"].as_str().unwrap();
        let reply = agent.request(serde_json::from_value(json!({
            "version":1,"id":"answer","op":"reply","app":"counter","base":receipt.revision,"draft":draft,"request":item["id"],
            "summary":"Compare the count before and after a press.",
            "example":{"steps":[],"draft_steps":[{"op":"click","key":"sample-add"}]}
        }))?);
        ensure!(reply.ok);
        lint::until_drawn(&editor, "the checked reply", |a, cx| a.can_accept(cx));
        let buttons = lint::nodes(&editor);
        assert!(!buttons.iter().any(|n| n.name.as_deref() == Some("Copy Prompt")));
        assert!(buttons.iter().any(|n| n.name.as_deref() == Some("Choose Agent…") && n.enabled && !n.offscreen));
        let review = lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                let overview = a.details.read(cx).text();
                assert!(overview.contains(tr!("OTalk tried extra steps in the proposed version using sample data.")));
                assert!(!overview.contains(tr!("OTalk tried the same steps in both versions with sample data.")));
                assert!(!overview.contains("app.otalk"));
                assert!(a.command("view-details", cx));
                let details = a.details.read(cx).text();
                assert!(details.contains("Changed files    app.otalk"));
                assert!(details.contains("Before\ntotal    0\nAdd one") && details.contains("After\ntotal    1\nAdd one"), "{details}");
                assert!(!details.contains("sample-add"));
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
    fn an_older_layer_stays_off_until_its_checked_adaptation_is_accepted() -> Result<()> {
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let mut package = Package::create("counter", "Counter", "local")?;
        package.manifest.version = 2;
        let mut installed = registry.propose(package)?;
        let guide = otalk_tools::guide("start");
        let hint = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0.replace("$app", "counter");
        installed.put(otalk_package::Layer::parse(&hint)?)?;
        installed.disabled.insert("hint".into());
        let receipt = otalk_tools::activate(&registry, &installed, "install")?;

        let (send, observe) = mpsc::channel();
        let host = Arc::new(Local { registry: registry.clone(), changes: send, unavailable: false.into() });
        let actions = Actions { host, hub: Proxy::new(|_| {}) };
        let editor = super::super::open(root.path(), "counter", "Counter", "otalk-layers", None, Some(actions));
        let command = |key: &'static str| lint::drawn(&editor, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        let wait = || lint::until_drawn(&editor, "the layer review", |a, _| a.request.is_none());
        wait();
        assert!(command("toggle"));
        wait();
        assert!(!command("check") && !command("apply"));
        assert!(command("ask-layer"));
        assert!(requests::pending(&registry, "counter")?["requests"].as_array().unwrap().is_empty());
        assert!(observe.try_recv().is_err());
        assert!(command("ask-local") && command("send-request"));
        wait();
        let item = &requests::pending(&registry, "counter")?["requests"][0];
        assert_eq!(item["base"], receipt.revision);
        let text = item["text"].as_str().unwrap();
        assert!(text.contains("Hint") && text.contains('2') && !text.contains(".otalk"));
        let agent = Client::new(root.path());
        let batch = agent.request(serde_json::from_value(json!({
            "version":1,"id":"adapt","op":"batch","app":"counter","base":receipt.revision,
            "edits":[{"edit":"replace","path":"layers/hint.otalk","old":"\"base\":[1,1]","new":"\"base\":[1,2]"},{"edit":"toggle","layer":"hint","enabled":true}],
            "expect":[{"rule":"countHint","name":"Read the hint","assertion":"screen.has(\"Each press adds one.\")"}]
        }))?);
        assert_eq!(batch.result["valid"], true, "{batch:?}");
        let reply = agent.request(serde_json::from_value(json!({
            "version":1,"id":"answer","op":"reply","app":"counter","base":receipt.revision,"draft":batch.result["draft"],"request":item["id"]
        }))?);
        assert!(reply.ok, "{reply:?}");
        lint::until_drawn(&editor, "the checked proposal", |a, cx| a.can_accept(cx));
        assert_eq!(registry.status("counter")?.revision, receipt.revision);
        lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                let id = a.changes.current().unwrap().id.clone();
                a.accept_review(&id, cx);
            })
            .unwrap()
        });
        wait();
        assert!(!registry.status("counter")?.disabled.contains("hint"));
        for disabled in [true, false] {
            for action in ["toggle", "check", "apply"] {
                assert!(command(action), "{action}");
                wait();
            }
            assert_eq!(registry.status("counter")?.disabled.contains("hint"), disabled);
        }
        editor.close();
        Ok(())
    }

    #[test]
    fn a_local_answer_requires_explicit_acceptance_after_preview_and_defer() -> Result<()> {
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", "en").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_some()
        {
            return Ok(());
        }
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
        let field = |w: &olo_kit::WindowHandle<Author>, name: &str| lint::nodes(w).into_iter().find(|n| n.role == "TextInput" && !n.offscreen && n.name.as_deref() == Some(name)).and_then(|n| n.value);
        assert!(command(&editor, "select-all"));
        let draft = || lint::drawn(&editor, |cx| cx.update_main_view(|a: &mut Author, cx| (a.work.question.as_ref().unwrap().request.id.clone(), a.changes.page.read(cx).selection())).unwrap());
        let original = draft();
        assert_eq!(original.1, 0.."Explain each press.".len());
        for (code, label) in [("de", "Gewünschte Änderung"), ("ja", "変更の依頼内容"), ("en", "Requested change")] {
            assert!(olo_kit::words::set(code));
            olo_kit::refresh_all_windows();
            wait(&editor);
            assert_eq!(field(&editor, label).as_deref(), Some("Explain each press."));
            assert_eq!(draft(), original);
        }
        assert_eq!(requests::pending(&registry, "counter")?["requests"], json!([]));
        assert!(command(&editor, "send-request"));
        wait(&editor);
        let pending = requests::pending(&registry, "counter")?;
        let request = &pending["requests"][0];
        assert_eq!(request["text"], "Explain each press.");
        assert_eq!(request["id"], original.0);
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
            operation: Operation::Reply {
                request: request["id"].as_str().unwrap().into(),
                draft: draft.into(),
                summary: Some("There’s a hint below the button.".into()),
                example: Some(otalk_tools::ReplyExample { width: None, height: None, steps: vec![otalk_check::Step::Advance { millis: 1 }], draft_steps: vec![] }),
            },
        });
        assert!(reply.ok, "{reply:?}");
        lint::until_drawn(&editor, "a reply to the saved request", |a, _| a.request.is_none() && a.changes.mode == Mode::Reply);
        let overview = lint::drawn(&editor, |cx| cx.update_main_view(|a: &mut Author, cx| a.details.read(cx).text().to_owned()).unwrap());
        assert!(overview.contains(tr!("OTalk tried the same steps in both versions with sample data.")));
        assert!(!overview.contains(tr!("OTalk tried extra steps in the proposed version using sample data.")));
        let display = details(&editor);
        assert!(display.contains("Installed") && display.contains("Each press adds one."), "{display}");
        assert!(display.contains("Agent’s proposal\nThere’s a hint below the button."), "{display}");
        assert!(display.lines().take(5).any(|s| s.starts_with("Proposed")));
        // Cancel before the worker can deliver its new screen. Compare
        // must still be available on the same checked reply.
        lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                assert!(a.command("compare-windows", cx));
                assert!(a.command("cancel", cx));
            })
            .unwrap()
        });
        wait(&editor);
        assert_eq!(observe.try_recv()?, format!("reply:{draft}"));
        assert_eq!(observe.recv_timeout(std::time::Duration::from_secs(5))?, "preview-one");
        assert!(command(&editor, "compare-windows"));
        wait(&editor);
        assert_eq!(observe.try_recv()?, format!("reply:{draft}"));
        let buttons = lint::nodes(&editor);
        let x = |name: &str| buttons.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name) && !n.offscreen).unwrap().x;
        assert!(x(tr!("Defer")) < x(tr!("Close Preview")) && x(tr!("Close Preview")) < x(tr!("Accept")));
        // Take Control can block Close Preview. The same comparison and
        // reviewed reply must survive until control is released.
        host.unavailable.store(true, Ordering::Release);
        assert!(command(&editor, "stop-preview"));
        wait(&editor);
        assert_eq!(details(&editor), display);
        assert!(lint::nodes(&editor).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(tr!("Close Preview")) && !n.offscreen));
        assert!(observe.try_recv().is_err());
        host.unavailable.store(false, Ordering::Release);
        assert!(command(&editor, "stop-preview"));
        wait(&editor);
        assert_eq!(observe.try_recv()?, "preview-one");
        assert_eq!(details(&editor), display);
        assert!(command(&editor, "defer-change"));
        editor.close();
        assert_eq!(registry.status("counter")?.revision, receipt.revision);
        let direct = super::super::open(root.path(), "counter", "Counter · Source", "otalk-ask", None, actions());
        let title = || lint::drawn(&direct, |cx| cx.window_title());
        wait(&direct);
        assert_eq!(details(&direct), display);
        assert_eq!(title().as_ref(), "Counter · Source · Change Request");
        assert!(olo_kit::words::set("de"));
        olo_kit::refresh_all_windows();
        wait(&direct);
        assert_eq!(title().as_ref(), "Counter · Source · Änderungswunsch");
        host.unavailable.store(true, Ordering::Release);
        assert!(command(&direct, "compare-windows"));
        wait(&direct);
        assert_eq!(details(&direct), display);
        assert!(observe.try_recv().is_err());
        direct.messenger().send(Msg::Tab(0));
        lint::until_drawn(&direct, "the source editor", |a, _| !a.changes.active() && a.request.is_none());
        assert_eq!(title().as_ref(), "Counter · Source · Quelle");
        let source = field(&direct, "Quelle").unwrap();
        let shows = |label: &str| lint::nodes(&direct).iter().any(|n| n.role == "Label" && !n.offscreen && n.name.as_deref() == Some(label));
        assert!(shows("Anfrage gespeichert."));
        assert!(olo_kit::words::set("en"));
        olo_kit::refresh_all_windows();
        wait(&direct);
        assert_eq!(title().as_ref(), "Counter · Source · Source");
        assert_eq!(field(&direct, "Source"), Some(source));
        assert!(shows("Request saved."));
        direct.close();
        let reopened = super::super::open(root.path(), "counter", "Counter", "otalk-source", None, actions());
        wait(&reopened);
        assert!(command(&reopened, "ask-change"));
        wait(&reopened);
        assert_eq!(details(&reopened), display);
        assert_eq!(lint::drawn(&reopened, |cx| cx.window_title()).as_ref(), "Counter · Source");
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
