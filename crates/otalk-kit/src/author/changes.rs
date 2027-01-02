//! A request for a change, from its words to the draft that a person
//! accepts. `request.rs` draws its pages. Claude Code and its edits stay
//! separate from the control that accepts a draft.

use anyhow::{Context as _, Result, ensure};
use olo_kit::{
    Child, Cx, Menu, Proxy, ScrollHandle, SharedString, WindowHandle, en, style, tr, watch,
    widgets::{Alert, alert::open_protected_alert_over},
};
use otalk_package::{Phase, Registry};
use otalk_tools::{
    Operation, Request, Response, VERSION,
    requests::{self, CheckedReply, ReviewToken, Standing},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{Author, Kind, Msg, draft::Details, preview_lines, request_id};
use crate::{
    ChangeRequest, Desktop, HubEvent, TrustedHost,
    agent::{self, Job, Notice, Pressed, Progress, Reason},
    comparison::Comparison,
    editor::{Edited, Page},
    working::{self, Act, Working, complain},
};

/// The most a request can say. The tools refuse more.
const LIMIT: usize = 16 * 1024;

/// The page that is on the screen stays there this long while the window
/// finds out which one comes next.
pub(super) const HOLD: Duration = Duration::from_millis(150);

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Question {
    pub(super) request: ChangeRequest,
    /// Claude Code can have it. Its words no longer change.
    #[serde(rename = "sent")]
    pub(super) saved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layer: Option<String>,
    /// What was asked before. The request then says only what should be
    /// different about the draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<String>,
    /// What should be different, while the person still writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    /// The ID of a draft, and what the person wrote about it before they
    /// went back to look at it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unsent: Option<(String, String)>,
}

impl Question {
    fn new(base: String, rule: Option<String>, text: String, layer: Option<String>) -> Self {
        Self { request: ChangeRequest { id: request_id(), base, rule, text }, saved: false, layer, before: None, revision: None, unsent: None }
    }

    /// Everything the person asked for.
    pub(super) fn words(&self) -> String {
        let text = &self.request.text;
        self.before.as_ref().map_or_else(|| text.clone(), |before| format!("{before}\n\n{text}"))
    }
}

/// A change that was accepted in this window. Only a reload hands it on.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Completed {
    /// What changed, in Claude Code's words.
    pub(super) summary: String,
    pub(super) words: String,
    revision: Option<String>,
    layer: Option<String>,
    /// It is in a layer, which Manage Layers can turn off.
    pub(super) layered: bool,
    /// The app asks for access to its records again.
    #[serde(default)]
    pub(super) recheck: bool,
    pub(super) off: bool,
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
    /// The request is saved, and this is how to follow it. A draft can be
    /// there already.
    Saved(Box<Question>, Result<Box<agent::Request>, String>, bool),
    /// A saved request that can't go on as it is.
    Ended(Option<Standing>, String, Option<watch::Watch>),
    Draft(Box<Draft>),
    Retired(End),
    /// With whether the app was turned on and went back.
    Applied(Box<Response>, bool),
    Undone(Box<Response>),
    CompareFailed(String),
    Screen(Screen),
    StopFailed(Screen, String),
    Stopped,
}

/// A checked draft as the worker hands it to the page.
struct Draft {
    review: Option<Review>,
    details: Details,
    sample: Option<Result<Box<[Desktop; 2]>, String>>,
    watch: Option<watch::Watch>,
    /// It was accepted, and the app went back.
    taken_back: bool,
}

/// The exact draft that Accept turns on.
struct Review {
    id: String,
    reply: CheckedReply,
    token: ReviewToken,
    layered: bool,
    changed: Arc<AtomicBool>,
}

pub(crate) struct Finish {
    id: String,
    result: Result<Answer, String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Mode {
    #[default]
    Hidden,
    /// It isn't known yet which page comes next.
    Opening,
    /// What should change?
    Form,
    /// Claude Code has the request, or can have it.
    Asked,
    Draft,
    /// What should be different?
    Revise,
    On,
    Off,
}

/// Why a draft can't be accepted.
pub(super) enum Trouble {
    Checks,
    Unreadable(String),
    Stale,
    /// Accept can work the next time.
    Refused(String),
    /// The app's window couldn't open with the draft, so the app went back.
    /// It takes another draft to try again.
    Failed(String),
}

/// What OTalk does for the request right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Busy {
    Opening,
    Sending,
    Reading,
    Ending,
    Accepting,
    Undoing,
    Comparing,
}

/// Both end the request. Its words go back to the form, or are gone with
/// the draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Reword,
    Decline,
}

/// An open question about ending the request, with the press that asked it.
struct Confirmation {
    id: String,
    end: End,
    press: Pressed,
    alert: WindowHandle<Alert>,
}

/// Whether the person has seen the draft that Accept would turn on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Seen {
    #[default]
    No,
    /// It took the place of another one a moment ago.
    Soon,
    Yes,
}

pub(super) struct Changes {
    actions: Option<Actions>,
    pub(super) mode: Mode,
    pub(super) page: Child<Page>,
    pub(super) revision: Child<Page>,
    /// Why the words weren't sent.
    pub(super) note: Option<String>,
    pub(super) open_after_load: bool,
    pub(super) standalone: bool,
    /// The app's icon, as Deskbar and its windows have it.
    pub(super) icon: SharedString,
    pub(super) work: Working,
    review: Option<Box<Review>>,
    pub(super) details: Details,
    pub(super) comparison: Option<Comparison>,
    /// Why the example can't run here.
    pub(super) problem: Option<String>,
    pub(super) part: usize,
    pub(super) trouble: Option<Trouble>,
    pub(super) newer: bool,
    seen: Seen,
    /// The last look at the draft. A change after it asks for another one.
    pub(super) read: Option<String>,
    watching: Option<watch::Watch>,
    pub(super) completed: Option<Completed>,
    pub(super) scroll: ScrollHandle,
    pub(super) busy: Option<Busy>,
    running: Option<Arc<AtomicBool>>,
    /// The press that asked for the job under way.
    press: Option<Pressed>,
    check_again: bool,
    confirmation: Option<Confirmation>,
    /// The window closes once that job is done.
    closing: bool,
    /// The app knows that this window shows the request.
    told: bool,
    screen: Option<Screen>,
}

impl Changes {
    pub(super) fn new(actions: Option<Actions>, ask: bool, standalone: bool, completed: Option<Completed>, cx: &mut Cx<Author>) -> Self {
        let page = cx.new_view(|_| Page::new(String::new(), style::PLAIN_SIZE, false, true));
        cx.subscribe(&page, |a: &mut Author, _: &Edited, cx| {
            if a.changes.mode == Mode::Form
                && let Some(question) = &mut a.work.question
            {
                let text = a.changes.page.read(cx).text();
                if question.request.text != text {
                    question.request.id = request_id();
                    question.request.text = text.to_owned();
                }
                a.changes.note = None;
                a.schedule_save(cx);
            }
        });
        let revision = cx.new_view(|_| Page::new(String::new(), style::PLAIN_SIZE, false, true));
        cx.subscribe(&revision, |a: &mut Author, _: &Edited, cx| {
            if a.changes.mode == Mode::Revise
                && let Some(question) = &mut a.work.question
            {
                question.revision = Some(a.changes.revision.read(cx).text().to_owned());
                a.changes.note = None;
                a.schedule_save(cx);
            }
        });
        Self {
            actions,
            mode: if ask { Mode::Opening } else { Mode::Hidden },
            page,
            revision,
            note: None,
            open_after_load: ask,
            standalone,
            icon: SharedString::new_static("application"),
            work: Working::new(Job::Change),
            review: None,
            details: Details::default(),
            comparison: None,
            problem: None,
            part: 0,
            trouble: None,
            newer: false,
            seen: Seen::No,
            read: None,
            watching: None,
            completed,
            scroll: ScrollHandle::new(),
            busy: None,
            running: None,
            press: None,
            check_again: false,
            confirmation: None,
            closing: false,
            told: false,
            screen: None,
        }
    }

    pub(super) fn active(&self) -> bool {
        self.mode != Mode::Hidden
    }

    /// The field of the form that shows.
    pub(super) fn field(&self) -> Option<&Child<Page>> {
        match self.mode {
            Mode::Form => Some(&self.page),
            Mode::Revise => Some(&self.revision),
            _ => None,
        }
    }

    fn current(&self) -> Option<&Review> {
        self.review.as_deref().filter(|review| !review.changed.load(Ordering::Acquire))
    }

    /// Forget the draft on the page, with its samples and its watch.
    fn put_away(&mut self) {
        self.review = None;
        self.details = Details::default();
        self.comparison = None;
        self.problem = None;
        self.trouble = None;
        self.newer = false;
        self.seen = Seen::No;
        self.read = None;
        self.watching = None;
        self.check_again = false;
    }

    /// Take back a question whose answer no longer counts.
    fn withdraw(&mut self) {
        if let Some(confirmation) = self.confirmation.take() {
            confirmation.alert.close();
        }
    }

    pub(super) fn retire_preview(&mut self) {
        self.screen = None;
    }

    pub(super) fn cancel(&self) -> bool {
        self.running.as_ref().is_some_and(|cancel| {
            cancel.store(true, Ordering::Relaxed);
            true
        })
    }
}

/// Save a request and find out how to follow it. The caller's words stay
/// where they are if this fails.
fn save(host: &dyn TrustedHost, question: Question, cancel: &AtomicBool) -> Result<Answer> {
    let drafted = host.ask_with_summary(&question.request)?.is_some();
    Ok(follow(host, question, drafted, cancel))
}

/// Whether the app was turned on with this draft, couldn't open its window
/// and went back. The registry turns on each draft only once.
fn taken_back(registry: &Registry, app: &str, draft: &str) -> bool {
    registry.status(app).is_ok_and(|live| live.decision.phase == Phase::Reverted && live.decision.draft == draft)
}

fn follow(host: &dyn TrustedHost, question: Question, drafted: bool, cancel: &AtomicBool) -> Answer {
    let agent = host.agent_request(&question.request, cancel).map(Box::new).map_err(|error| error.to_string());
    Answer::Saved(Box::new(Question { saved: true, ..question }), agent, drafted)
}

impl Author {
    /// The app's own name, for the words of the pages.
    pub(super) fn name(&self) -> &str {
        self.info["manifest"]["name"].as_str().unwrap_or(&self.work.app)
    }

    fn registry(&self) -> Registry {
        Registry::new(self.root.parent().and_then(Path::parent).unwrap_or(&self.root))
    }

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
        Some(if self.work.question.is_some() { en!("Show Request…") } else { en!("Ask Claude Code…") })
    }

    fn compare_target(&self) -> Option<&str> {
        self.draft.as_deref().filter(|_| self.valid && !self.changes.active())
    }

    fn owns_screen(&self, screen: &Screen) -> bool {
        self.compare_target() == Some(screen.draft.as_str())
    }

    pub(super) fn retire_stale_preview(&mut self) {
        if self.changes.screen.as_ref().is_some_and(|s| !self.owns_screen(s)) {
            self.changes.retire_preview();
        }
    }

    pub(super) fn change_menu(&self, cx: &Cx<Self>) -> Option<Menu> {
        self.changes.actions.as_ref()?;
        let free = self.request.is_none();
        let menu = Menu::new("Change");
        let menu = if self.changes.active() {
            self.request_items(menu, cx).separator().item("Hide Request", "hide-request").enabled(free)
        } else {
            let screen = self.changes.screen.is_some();
            let caption = if self.work.question.is_some() { en!("Show Request…") } else { en!("Ask for a Change…") };
            menu.item(caption, "ask-change")
                .enabled(self.can_ask())
                .separator()
                .item("Compare Windows", "compare-windows")
                .enabled(!screen && free && self.compare_target().is_some())
                .item("Close Preview", "stop-preview")
                .enabled(screen && free)
        };
        Some(menu.separator().item("Review Access…", "review-access"))
    }

    /// Whether a command of the request does something now. The menus, the
    /// buttons and the commands themselves all ask here.
    pub(super) fn offers(&self, command: &str, cx: &Cx<Self>) -> bool {
        let changes = &self.changes;
        let free = self.request.is_none();
        let asked = (changes.mode == Mode::Asked).then(|| changes.work.acts(cx));
        let left = |act: Act| free && asked.is_some_and(|acts| acts.left == act);
        let right = |act: Act| free && asked.is_some_and(|acts| acts.right.is_some_and(|(right, _)| right == act));
        let draft = changes.mode == Mode::Draft;
        let usable = matches!(changes.trouble, None | Some(Trouble::Refused(_)));
        let (usable, unusable) = (free && draft && usable, free && draft && !usable);
        let written = || free && changes.field().is_some_and(|page| !page.read(cx).text().trim().is_empty());
        let session = changes.work.session().filter(|_| matches!(changes.mode, Mode::Asked | Mode::Draft | Mode::Revise));
        match command {
            "ask-claude" => written() || right(Act::Ask),
            "ask-again" => unusable || right(Act::AskAgain),
            "edit-request" => unusable || left(Act::Edit),
            "stop-request" => left(Act::Stop) && changes.work.state(cx).progress != Progress::Drafted,
            "sign-in" => right(Act::SignIn),
            "install-claude" => right(Act::Install),
            "ask-for-changes" | "decline-draft" => usable,
            "back-to-draft" => free && changes.mode == Mode::Revise,
            "save-request" => changes.mode == Mode::Form && written(),
            "show-terminal" => changes.mode == Mode::Asked && changes.work.can_show_terminal(cx),
            "open-in-rex" => session.is_some() && changes.work.state(cx).tab,
            "copy-prompt" => session.is_some(),
            "copy-details" => draft && !changes.details.is_empty(),
            "undo-change" => free && changes.mode == Mode::On,
            "finish-change" => free && matches!(changes.mode, Mode::On | Mode::Off),
            "hide-request" => free && changes.active() && !changes.standalone,
            _ => false,
        }
    }

    pub(super) fn show(&mut self, mode: Mode, cx: &mut Cx<Self>) {
        if self.changes.mode == Mode::Opening {
            cx.release_commit();
        }
        self.claim();
        self.changes.mode = mode;
        self.changes.note = None;
        self.changes.scroll = ScrollHandle::new();
        cx.invalidate();
    }

    /// The app lets go of the request while this window has it.
    fn claim(&mut self) {
        if !std::mem::replace(&mut self.changes.told, true) {
            self.tell(HubEvent::RequestShown(Job::Change, true));
        }
    }

    fn tell(&self, event: HubEvent) {
        if let Some(actions) = &self.changes.actions {
            actions.hub.send(event);
        }
    }

    /// The source of the app is here. Show the request, or the editor where
    /// an edit or an error needs attention first.
    pub(super) fn opened(&mut self, cx: &mut Cx<Self>) {
        if let Some(completed) = &self.changes.completed {
            let mode = if completed.off { Mode::Off } else { Mode::On };
            return self.show(mode, cx);
        }
        if self.can_ask() {
            return self.show_request(cx);
        }
        self.changes.mode = Mode::Hidden;
        self.changes.standalone = false;
        cx.release_commit();
        if self.dirty() {
            self.status = "Finish the current edit before asking for a change.".into();
        }
        self.refresh(cx);
    }

    fn show_request(&mut self, cx: &mut Cx<Self>) {
        if self.work.question.as_ref().is_some_and(|question| question.saved) {
            self.resume(None, cx);
        } else {
            self.write_request(cx);
        }
    }

    /// The form, with the words so far.
    fn write_request(&mut self, cx: &mut Cx<Self>) {
        let Some(base) = self.work.base.clone() else { return };
        let rule = self.rules.get(self.choose[1]).filter(|_| self.tab == 1).cloned();
        let question = self.work.question.get_or_insert_with(|| Question::new(base, rule, String::new(), None));
        self.changes.page.update(cx, |page, cx| page.set(&question.request.text, style::PLAIN_SIZE, true, cx));
        self.changes.retire_preview();
        self.show(Mode::Form, cx);
        self.changes.page.focus(cx);
    }

    /// Put all the words back in the form, as a new request.
    fn reword(&mut self, cx: &mut Cx<Self>) {
        if let Some(question) = self.work.question.take() {
            let text = question.words();
            self.work.question = Some(Question::new(question.request.base, question.request.rule, text, question.layer));
        }
        self.changes.put_away();
        self.changes.work.clear();
        self.write_request(cx);
        self.keep(cx);
    }

    fn trusted_job(&mut self, busy: Busy, cx: &mut Cx<Self>, job: impl FnOnce(String, Arc<AtomicBool>) -> Result<Answer> + Send + 'static) {
        let id = request_id();
        self.request = Some(id.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        self.changes.running = Some(cancel.clone());
        self.changes.busy = Some(busy);
        cx.work(
            move || {
                let result = job(id.clone(), cancel).map_err(|e| e.to_string());
                Finish { id, result }
            },
            Msg::Host,
        );
        cx.invalidate();
    }

    /// Save the words of the form. With a press, ask Claude Code too.
    fn send(&mut self, press: Option<Pressed>, cx: &mut Cx<Self>) {
        let (Some(actions), Some(mut question)) = (&self.changes.actions, self.work.question.clone()) else { return };
        if question.request.text.len() > LIMIT {
            self.changes.note = Some(tr!("Write a request of up to 16 KiB.").into());
            cx.invalidate();
            return;
        }
        let (host, registry, app) = (actions.host.clone(), self.registry(), self.work.app.clone());
        self.changes.press = press;
        self.changes.note = None;
        self.trusted_job(Busy::Sending, cx, move |_, cancel| {
            // The app can have changed since this window opened.
            let base = registry.status(&app)?.revision;
            if question.request.base != base {
                question.request.base = base;
                question.request.id = request_id();
            }
            save(host.as_ref(), question, &cancel)
        });
    }

    /// Ask for another draft in the same conversation. `words` say what
    /// should be different. Without them the request is the same, for the
    /// app as it is now.
    fn ask_anew(&mut self, words: Option<String>, press: Pressed, cx: &mut Cx<Self>) {
        let (Some(actions), Some(old)) = (&self.changes.actions, self.work.question.clone()) else { return };
        if words.as_ref().is_some_and(|words| words.len() > LIMIT) {
            self.changes.note = Some(tr!("Write a request of up to 16 KiB.").into());
            cx.invalidate();
            return;
        }
        let (host, registry, client, app) = (actions.host.clone(), self.registry(), self.client.clone(), self.work.app.clone());
        self.changes.press = Some(press);
        self.changes.note = None;
        self.trusted_job(Busy::Sending, cx, move |_, cancel| {
            let base = registry.status(&app)?.revision;
            let (id, before) = (&old.request.id, old.words());
            let new = |text| Question::new(base, old.request.rule.clone(), text, old.layer.clone());
            if requests::standing(&registry, &app, id, &old.request.base)?.retired {
                // Its draft is gone, so the new request says all of it.
                let text = words.map_or_else(|| before.clone(), |words| format!("{before}\n\n{words}"));
                return save(host.as_ref(), new(text), &cancel);
            }
            let question = match words {
                Some(words) => Question { before: Some(before), ..new(words) },
                None => new(before),
            };
            let request = &question.request;
            client.revise(&app, id, &request.id, &request.base, request.rule.as_deref(), &request.text)?;
            Ok(follow(host.as_ref(), question, false, &cancel))
        });
    }

    /// Find out how a saved request stands. With a press, ask Claude Code
    /// for it as soon as that is known.
    fn resume(&mut self, press: Option<Pressed>, cx: &mut Cx<Self>) {
        let (Some(actions), Some(question)) = (&self.changes.actions, self.work.question.clone()) else { return };
        let (host, registry, app) = (actions.host.clone(), self.registry(), self.work.app.clone());
        self.claim();
        if press.is_none() {
            self.changes.retire_preview();
            self.changes.mode = Mode::Opening;
            cx.hold_commit(HOLD);
        }
        self.changes.press = press;
        self.trusted_job(Busy::Opening, cx, move |_, cancel| {
            let (id, base) = (question.request.id.clone(), question.request.base.clone());
            save(host.as_ref(), question, &cancel).or_else(|error| Ok(Answer::Ended(requests::standing(&registry, &app, &id, &base).ok(), error.to_string(), None)))
        });
    }

    fn heard(&mut self, notice: Notice, cx: &mut Cx<Self>) {
        match notice {
            Notice::Changed => self.moved(cx),
            Notice::LeftTerminal => {
                cx.focus_next(false);
            }
            Notice::Failed(reason) => complain("Claude Code", &reason, cx),
        }
    }

    /// The request stands differently.
    fn moved(&mut self, cx: &mut Cx<Self>) {
        let drafted = self.changes.work.changed(cx) == Progress::Drafted;
        if self.changes.mode == Mode::Opening && (drafted || self.changes.work.ready(cx)) {
            self.show(Mode::Asked, cx);
        }
        if self.changes.mode != Mode::Asked {
            return;
        }
        if drafted || self.changes.work.acts(cx).left != Act::Stop {
            self.changes.withdraw();
        }
        if drafted && self.changes.busy != Some(Busy::Reading) {
            self.read_draft(cx);
        }
    }

    /// Check the draft again in OTalk's own hands and start both versions,
    /// so the page changes once, when all of it is ready.
    fn read_draft(&mut self, cx: &mut Cx<Self>) {
        if self.request.is_some() {
            self.changes.check_again = true;
            return;
        }
        let (Some(actions), Some(question)) = (&self.changes.actions, &self.work.question) else { return };
        let (host, request, words) = (actions.host.clone(), question.request.clone(), question.words());
        let (app, name, client, registry) = (self.work.app.clone(), self.name().to_owned(), self.client.clone(), self.registry());
        let to = cx.messenger();
        if self.changes.mode == Mode::Asked {
            self.changes.work.arrived();
        }
        self.trusted_job(Busy::Reading, cx, move |id, cancel| {
            let changed = Arc::new(AtomicBool::new(false));
            let watched = |paths: Vec<PathBuf>| {
                let (to, id, changed) = (to.clone(), id.clone(), changed.clone());
                watch::watch(paths, move |_| {
                    if !changed.swap(true, Ordering::AcqRel) {
                        to.send(Msg::ReviewChanged(id.clone()));
                    }
                })
            };
            let follow = || client.question_paths(&app, &request.id).ok().and_then(&watched);
            // Start before the first look. A draft that can’t be opened now
            // can still be put right.
            let mut watch = follow();
            let mut read = || -> Result<Draft> {
                let reply = host.ask_with_summary(&request)?.context(tr!("The draft is no longer available."))?;
                // A newer draft can have come before the watch began.
                watch = follow();
                let opening = if reply.example.is_some() { Default::default() } else { host.review_example()? };
                let review = client.review_proposal(&app, &request.id, &reply, &request.base, &opening, cancel.clone())?;
                ensure!(!cancel.load(Ordering::Relaxed), tr!("Check canceled."));
                ensure!(host.ask_with_summary(&request)?.as_ref() == Some(&reply), tr!("The draft changed. Look at it again before you accept it."));
                let lines = review.preview.as_ref().map(preview_lines).unwrap_or_default();
                let details = Details::of(&name, &words, &review.checked, &lines, &review.files, &reply);
                let taken_back = taken_back(&registry, &app, &reply.draft);
                if review.preview.is_none() || taken_back {
                    return Ok(Draft { review: None, details, sample: None, watch: watch.take(), taken_back });
                }
                let sample = host.compare_live(&reply, &review.token, cancel.clone()).map_err(|error| error.to_string());
                let layered = review.files.iter().all(|file| file.starts_with("layers/"));
                let review = Review { id: id.clone(), reply, token: review.token, layered, changed: changed.clone() };
                Ok(Draft { review: Some(review), details, sample: Some(sample), watch: watch.take(), taken_back })
            };
            Ok(match read() {
                Ok(draft) => Answer::Draft(Box::new(draft)),
                Err(error) => Answer::Ended(requests::standing(&registry, &app, &request.id, &request.base).ok(), error.to_string(), watch),
            })
        });
        self.changes.read = self.request.clone();
    }

    fn show_draft(&mut self, id: String, draft: Draft, cx: &mut Cx<Self>) {
        let Draft { review, details, sample, watch, taken_back } = draft;
        let shown = self.changes.review.take().filter(|_| self.changes.mode == Mode::Draft);
        let same = shown.as_deref().zip(review.as_ref()).is_some_and(|(old, new)| old.reply == new.reply && old.token == new.token);
        // A second look at the draft that is on the page is nothing new. It
        // also leaves the reason there why Accept failed.
        let newer = shown.is_some() && (self.changes.newer || !same);
        let trouble = match self.changes.trouble.take() {
            Some(Trouble::Failed(reason)) if taken_back => Some(Trouble::Failed(reason)),
            _ if taken_back => Some(Trouble::Failed(tr!("{} couldn’t run the draft. It stays as it is.", self.name()))),
            _ if review.is_none() => Some(Trouble::Checks),
            refused => refused.filter(|_| same),
        };
        let part = if shown.is_some() { self.changes.part } else { 1 };
        self.changes.withdraw();
        self.changes.put_away();
        self.changes.read = Some(id);
        self.changes.watching = watch;
        self.changes.details = details;
        self.changes.trouble = trouble;
        self.changes.review = review.map(Box::new);
        self.changes.newer = newer;
        self.changes.part = part;
        match sample {
            Some(Ok(desktops)) => {
                let failed = |a: &mut Author, reason: &str| a.changes.problem = Some(reason.to_owned());
                self.changes.comparison = Some(Comparison::new(*desktops, failed, cx));
            }
            Some(Err(reason)) => self.changes.problem = Some(reason),
            None => {}
        }
        self.show(Mode::Draft, cx);
        if self.work.question.as_ref().is_some_and(|question| question.revision.is_some()) {
            self.revise(cx);
        }
    }

    pub(super) fn show_sample(&mut self, id: &str, index: usize, cx: &mut Cx<Self>) {
        if self.changes.read.as_deref() == Some(id)
            && let Some(comparison) = &mut self.changes.comparison
        {
            if let Err(reason) = comparison.present(index, cx) {
                self.changes.problem = Some(reason);
            }
            cx.invalidate();
        }
    }

    /// The form that asks what should be different about the draft.
    fn revise(&mut self, cx: &mut Cx<Self>) {
        let about = self.changes.review.as_ref().map(|review| review.reply.draft.as_str());
        let Some(question) = &mut self.work.question else { return };
        let unsent = question.unsent.take().filter(|(draft, _)| about == Some(draft.as_str()));
        let words = question.revision.get_or_insert_with(|| unsent.map(|(_, words)| words).unwrap_or_default());
        self.changes.revision.update(cx, |page, cx| page.set(words, style::PLAIN_SIZE, true, cx));
        self.show(Mode::Revise, cx);
        self.changes.revision.focus(cx);
        self.schedule_save(cx);
    }

    /// Ask before a request ends that Claude Code works on, and before a
    /// draft is deleted. Only the person can answer.
    fn confirm(&mut self, end: End, press: Pressed, cx: &mut Cx<Self>) {
        if self.changes.confirmation.is_some() {
            return;
        }
        let (title, message, buttons) = match end {
            End::Reword => (en!("Stop this request?"), tr!("Claude Code stops working on it. Your words are kept.").to_owned(), [en!("Stop Request"), en!("Keep Working")]),
            End::Decline => (en!("Decline this draft?"), tr!("The draft is deleted. {} stays as it is.", self.name()), [en!("Decline Draft"), en!("Keep Draft")]),
        };
        let (id, to) = (request_id(), cx.messenger());
        let answered = id.clone();
        let alert = open_protected_alert_over(cx.window_id(), title, "warning", &message, &buttons, move |answer| {
            to.send(Msg::Confirmed(answered.clone(), answer == Some(0)));
        });
        self.changes.confirmation = Some(Confirmation { id, end, press, alert });
    }

    pub(super) fn confirmed(&mut self, id: &str, yes: bool, cx: &mut Cx<Self>) {
        if let Some(confirmation) = self.changes.confirmation.take_if(|confirmation| confirmation.id == id)
            && yes
            && self.request.is_none()
        {
            self.end(confirmation.end, confirmation.press, cx);
        }
    }

    /// Retire the request before Claude Code ends, so that a draft it still
    /// sends is refused.
    fn end(&mut self, end: End, press: Pressed, cx: &mut Cx<Self>) {
        let Some(question) = &self.work.question else { return };
        let (client, app, request) = (self.client.clone(), self.work.app.clone(), question.request.clone());
        self.changes.press = Some(press);
        self.trusted_job(Busy::Ending, cx, move |_, _| client.retire(&app, &request.id, &request.base).map(|()| Answer::Retired(end)));
    }

    /// Leave the pages of the request. Claude Code goes on with it.
    pub(super) fn leave_request(&mut self, cx: &mut Cx<Self>) {
        self.changes.standalone = false;
        if !self.changes.active() {
            return;
        }
        let completed = self.changes.completed.take();
        let layer = match &completed {
            Some(completed) => completed.layer.as_ref(),
            None => self.work.question.as_ref().and_then(|question| question.layer.as_ref()),
        };
        if let Some(index) = layer.and_then(|id| self.layers.iter().position(|layer| layer == id)) {
            self.choose[2] = index;
            self.tab = 2;
        }
        self.changes.mode = Mode::Hidden;
        self.let_go(cx);
        if completed.is_some() {
            // The source here is from before the change.
            self.draft = None;
            self.valid = false;
            self.retire_edits();
            self.ask(Operation::Discover, Kind::Load, cx);
        }
    }

    pub(super) fn let_go(&mut self, cx: &mut Cx<Self>) {
        self.changes.withdraw();
        self.changes.put_away();
        self.changes.work.clear();
        self.changes.note = None;
        if self.work.question.as_ref().is_some_and(|question| !question.saved && question.request.text.trim().is_empty()) {
            self.work.question = None;
        }
        self.keep(cx);
        if std::mem::take(&mut self.changes.told) {
            self.tell(HubEvent::RequestShown(Job::Change, false));
        }
    }

    /// A press outlives the window it was in, so that window waits for the
    /// job it asked for.
    pub(super) fn close_later(&mut self, cx: &mut Cx<Self>) -> bool {
        let waits = self.request.is_some() && self.changes.press.is_some();
        if waits {
            self.changes.closing = true;
            cx.defer_close();
        }
        waits
    }

    pub(super) fn change_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let Some(actions) = &self.changes.actions else { return false };
        let host = actions.host.clone();
        match command {
            "review-access" => {
                let activation = olo_kit::agent::take_invocation_activation(cx);
                self.tell(HubEvent::Author(crate::drafts::Owner::Author, "otalk-access".into(), activation));
                return true;
            }
            "ask-change" => {
                match self.changes.mode {
                    Mode::Hidden if self.can_ask() => self.show_request(cx),
                    Mode::Hidden if self.request.is_some() => self.changes.open_after_load = true,
                    Mode::Hidden => {
                        self.status = "Finish the current edit before asking for a change.".into();
                        cx.invalidate();
                    }
                    // The last request is done, so this one is new.
                    Mode::On | Mode::Off if self.request.is_none() => {
                        self.changes.completed = None;
                        self.write_request(cx);
                    }
                    _ => {
                        if let Some(field) = self.changes.field() {
                            field.focus(cx);
                        }
                    }
                }
                return true;
            }
            "ask-layer" if self.layer_request_label().is_some() => {
                if self.work.question.is_none() {
                    let Some((id, _, _, version)) = self.older_layer() else { return false };
                    let Some(base) = self.work.base.clone() else { return false };
                    let text = tr!("Help me turn “{}” back on in version {}. Adapt it if needed and check that my other changes still work.", self.manager.label(id), version);
                    self.work.question = Some(Question::new(base, None, text, Some(id.to_owned())));
                    self.results.clear();
                }
                self.manager.reset();
                self.show_request(cx);
                return true;
            }
            "compare-windows" if self.changes.screen.is_none() && self.request.is_none() => {
                let Some(draft) = self.compare_target().map(str::to_owned) else { return false };
                self.status = "Opening the preview windows…".into();
                self.trusted_job(Busy::Comparing, cx, move |_, _| {
                    Ok(match host.compare(&draft) {
                        Ok(name) => Answer::Screen(Screen { name, draft, host }),
                        Err(error) => Answer::CompareFailed(error.to_string()),
                    })
                });
                return true;
            }
            "stop-preview" if self.request.is_none() => {
                let Some(mut screen) = self.changes.screen.take() else { return false };
                self.status = "Closing the preview…".into();
                self.trusted_job(Busy::Comparing, cx, move |_, _| {
                    if let Err(error) = host.stop_preview(&screen.name) {
                        // Keep the handle for a retry. Dropping it would try to stop the screen again.
                        return Ok(Answer::StopFailed(screen, error.to_string()));
                    }
                    screen.name.clear();
                    Ok(Answer::Stopped)
                });
                return true;
            }
            _ if !self.offers(command, cx) => return false,
            "save-request" => self.send(None, cx),
            "ask-for-changes" => self.revise(cx),
            "back-to-draft" => {
                let about = self.changes.review.as_ref().map(|review| review.reply.draft.clone());
                if let Some(question) = &mut self.work.question {
                    question.unsent = about.zip(question.revision.take());
                }
                self.schedule_save(cx);
                self.show(Mode::Draft, cx);
                if self.changes.current().is_none() {
                    self.read_draft(cx);
                }
            }
            "install-claude" => working::install(),
            "show-terminal" => return self.changes.work.toggle_terminal(cx),
            "copy-prompt" => {
                let Some(session) = self.changes.work.session() else { return false };
                olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(session.prompt().to_owned()));
            }
            "copy-details" => olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(self.changes.details.text())),
            "finish-change" if self.changes.standalone => {
                // The app comes forward with the press that closes this window.
                if let Some(actions) = &self.changes.actions {
                    let hub = actions.hub.clone();
                    cx.activation_token(move |token| {
                        hub.send(HubEvent::RequestFinished(token));
                    });
                }
                cx.request_close();
            }
            "finish-change" | "hide-request" => self.leave_request(cx),
            _ => {
                // These start, stop or answer for the person. An agent that
                // drives this window can read all of it and do none of them.
                let Some(press) = agent::pressed(cx) else { return false };
                self.pressed(command, press, cx);
            }
        }
        true
    }

    fn pressed(&mut self, command: &str, press: Pressed, cx: &mut Cx<Self>) {
        match command {
            "ask-claude" if self.changes.mode == Mode::Form => self.send(Some(press), cx),
            "ask-claude" if self.changes.mode == Mode::Revise => {
                let words = self.changes.revision.read(cx).text().to_owned();
                self.ask_anew(Some(words), press, cx);
            }
            "ask-again" if self.changes.mode == Mode::Draft || self.changes.work.state(cx).progress == Progress::Stopped(Reason::Stale) => {
                // Nobody else tells Claude Code why the app went back.
                let why = match &self.changes.trouble {
                    Some(Trouble::Failed(reason)) => Some(tr!("The draft couldn’t be turned on. {}", reason)),
                    _ => None,
                };
                self.ask_anew(why, press, cx);
            }
            "ask-claude" | "ask-again" if self.changes.work.session().is_some() => self.changes.work.ask(press, cx),
            "ask-claude" | "ask-again" => self.resume(Some(press), cx),
            "sign-in" => self.changes.work.sign_in(press, cx),
            "open-in-rex" => {
                if let Some(session) = self.changes.work.session() {
                    session.open_in_rex(press, cx);
                }
            }
            "edit-request" => self.end(End::Reword, press, cx),
            "stop-request" => self.confirm(End::Reword, press, cx),
            "decline-draft" => self.confirm(End::Decline, press, cx),
            "undo-change" => self.undo_change(press, cx),
            _ => {}
        }
    }

    pub(super) fn can_accept(&self) -> bool {
        self.changes.mode == Mode::Draft && self.changes.seen == Seen::Yes && matches!(self.changes.trouble, None | Some(Trouble::Refused(_))) && self.changes.current().is_some() && self.can_ask()
    }

    /// The draft that the page shows, for the button that accepts it.
    pub(super) fn reviewed(&self) -> Option<&str> {
        self.changes.current().map(|review| review.id.as_str())
    }

    pub(super) fn accept_review(&mut self, id: &str, cx: &mut Cx<Self>) {
        if !self.can_accept() {
            return;
        }
        let Some(press) = agent::pressed(cx) else { return };
        let Some(review) = self.changes.current().filter(|r| r.id == id) else { return };
        let Some(question) = self.work.question.clone().filter(|q| q.saved) else { return };
        let Some(actions) = &self.changes.actions else { return };
        let (reply, token, changed) = (review.reply.clone(), review.token.clone(), review.changed.clone());
        let host = actions.host.clone();
        let app = self.work.app.clone();
        let (client, registry) = (self.client.clone(), self.registry());
        self.changes.press = Some(press);
        self.changes.trouble = None;
        self.trusted_job(Busy::Accepting, cx, move |id, cancel| {
            let current = host.ask_with_summary(&question.request)?.context(tr!("The draft is no longer available."))?;
            ensure!(reply == current && !changed.load(Ordering::Acquire), tr!("The draft changed. Look at it again before you accept it."));
            ensure!(!cancel.load(Ordering::Relaxed), tr!("Apply canceled."));
            let request = Request { version: VERSION, app: app.clone(), id, window: None, base: Some(question.request.base), operation: Operation::Apply { draft: reply.draft.clone() } };
            let response = client.apply_reviewed(request, &token, cancel);
            Ok(Answer::Applied(Box::new(response), taken_back(&registry, &app, &reply.draft)))
        });
    }

    fn undo_change(&mut self, press: Pressed, cx: &mut Cx<Self>) {
        let Some(completed) = &self.changes.completed else { return };
        let (client, app, base) = (self.client.clone(), self.work.app.clone(), completed.revision.clone());
        self.changes.press = Some(press);
        self.trusted_job(Busy::Undoing, cx, move |id, _| {
            let request = Request { version: VERSION, app, id, window: None, base, operation: Operation::Undo };
            Ok(Answer::Undone(Box::new(client.request(request))))
        });
    }

    pub(super) fn finished(&mut self, finish: Finish, cx: &mut Cx<Self>) {
        if self.request.as_deref() != Some(&finish.id) {
            return;
        }
        self.request = None;
        let busy = self.changes.busy.take();
        let cancelled = self.changes.running.take().is_some_and(|flag| flag.load(Ordering::Relaxed));
        let press = self.changes.press.take();
        let closing = std::mem::take(&mut self.changes.closing);
        let again = std::mem::take(&mut self.changes.check_again);
        let mut failed = false;
        match finish.result {
            Ok(Answer::Saved(question, agent, drafted)) => {
                self.changes.put_away();
                self.work.question = Some(*question);
                self.keep(cx);
                if self.changes.mode != Mode::Opening {
                    self.show(Mode::Asked, cx);
                }
                if drafted && agent.is_err() {
                    self.changes.work.say(Progress::Drafted, None);
                } else {
                    self.changes.work.follow(agent, press, Self::heard, cx);
                }
                self.moved(cx);
            }
            Ok(Answer::Ended(standing, reason, watch)) => {
                failed = true;
                self.changes.put_away();
                let stale = standing.as_ref().is_some_and(|at| !at.current);
                if standing.as_ref().is_some_and(|at| at.retired) {
                    self.reword(cx);
                } else if standing.is_some_and(|at| at.drafted) {
                    self.changes.trouble = Some(if stale { Trouble::Stale } else { Trouble::Unreadable(reason) });
                    self.changes.watching = watch;
                    self.changes.read = Some(finish.id);
                    self.show(Mode::Draft, cx);
                } else {
                    let (stop, reason) = if stale { (Reason::Stale, None) } else { (Reason::Failed, Some(reason)) };
                    self.changes.work.say(Progress::Stopped(stop), reason);
                    self.show(Mode::Asked, cx);
                }
            }
            Ok(Answer::Draft(draft)) => self.show_draft(finish.id, *draft, cx),
            Ok(Answer::Retired(end)) => {
                if let Some(press) = press {
                    self.changes.work.stop(press, cx);
                }
                match end {
                    End::Reword => self.reword(cx),
                    End::Decline => {
                        self.work.question = None;
                        self.keep(cx);
                        if self.changes.standalone {
                            cx.request_close();
                        } else {
                            self.leave_request(cx);
                        }
                    }
                }
            }
            Ok(Answer::Applied(response, taken_back)) => match response.error {
                Some(problem) => {
                    failed = true;
                    self.changes.trouble = Some(if taken_back { Trouble::Failed(problem.message) } else { Trouble::Refused(problem.message) });
                }
                None => {
                    let question = self.work.question.take();
                    let layered = self.changes.review.as_ref().is_some_and(|review| review.layered);
                    let (summary, recheck) = (std::mem::take(&mut self.changes.details.summary), self.changes.details.recheck);
                    let words = question.as_ref().map(Question::words).unwrap_or_default();
                    self.changes.completed = Some(Completed { summary, words, revision: response.revision.clone(), layer: question.and_then(|q| q.layer), layered, recheck, off: false });
                    self.work.base = response.revision;
                    self.keep(cx);
                    self.changes.put_away();
                    if let Some(press) = press {
                        self.changes.work.stop(press, cx);
                    }
                    self.show(Mode::On, cx);
                }
            },
            Ok(Answer::Undone(response)) => match response.error {
                Some(problem) => {
                    failed = true;
                    complain(en!("Your change couldn’t be turned off"), &problem.message, cx);
                }
                None => {
                    self.work.base = response.revision;
                    self.keep(cx);
                    if let Some(completed) = &mut self.changes.completed {
                        completed.off = true;
                    }
                    self.show(Mode::Off, cx);
                }
            },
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
            Err(reason) => {
                failed = true;
                match busy {
                    Some(Busy::Sending) if self.changes.field().is_some() => self.changes.note = Some(tr!("Request not saved. {}", reason)),
                    Some(Busy::Sending) => complain(en!("Claude Code couldn’t start"), &reason, cx),
                    Some(Busy::Ending) => complain(en!("This request couldn’t be stopped"), &reason, cx),
                    Some(Busy::Accepting) => self.changes.trouble = Some(Trouble::Refused(reason)),
                    _ => self.status = reason.into(),
                }
            }
        }
        cx.invalidate();
        if busy == Some(Busy::Comparing) {
            self.refresh(cx);
            if std::mem::take(&mut self.changes.open_after_load) {
                self.opened(cx);
            }
        }
        if closing && !failed {
            self.let_go(cx);
            cx.close_window();
            return;
        }
        if closing {
            cx.cancel_deferred_close();
        }
        if again && self.changes.mode == Mode::Draft {
            self.read_draft(cx);
        }
    }

    /// The page has been on the screen with this draft. One that took the
    /// place of another needs a moment longer, because the person can be
    /// about to press Accept for the one before it.
    pub(super) fn seen(&mut self, id: &str, cx: &mut Cx<Self>) {
        if self.reviewed() != Some(id) || self.changes.seen != Seen::No {
            return;
        }
        if !self.changes.newer {
            self.changes.seen = Seen::Yes;
            cx.invalidate();
            return;
        }
        self.changes.seen = Seen::Soon;
        let id = id.to_owned();
        cx.after_do(Duration::from_secs(1), move |a, cx| {
            if a.reviewed() == Some(id.as_str()) && a.changes.seen == Seen::Soon {
                a.changes.seen = Seen::Yes;
                cx.invalidate();
            }
        });
    }

    pub(super) fn note_seen(&self, cx: &mut Cx<Self>) {
        if self.changes.seen == Seen::No
            && let Some(id) = self.reviewed()
        {
            let (id, to) = (id.to_owned(), cx.messenger());
            cx.after_flush(move |_| {
                to.send(Msg::Seen(id));
            });
        }
    }

    /// The draft, its question or the app is another one on disk.
    pub(super) fn review_changed(&mut self, id: &str, cx: &mut Cx<Self>) {
        if self.changes.read.as_deref() == Some(id) && matches!(self.changes.mode, Mode::Asked | Mode::Draft) {
            self.changes.withdraw();
            self.read_draft(cx);
            cx.invalidate();
        }
    }

    /// Claude Code can have been installed while this window was behind.
    pub(super) fn activated(&mut self, cx: &mut Cx<Self>) {
        if self.changes.mode != Mode::Asked {
            return;
        }
        self.changes.work.activated(cx);
        if self.changes.work.state(cx).progress == Progress::Stopped(Reason::NotInstalled) {
            cx.work(agent::installed, Msg::ClaudeInstalled);
        }
    }

    pub(super) fn claude_installed(&mut self, installed: bool, cx: &mut Cx<Self>) {
        if installed && self.changes.mode == Mode::Asked && self.changes.work.state(cx).progress == Progress::Stopped(Reason::NotInstalled) {
            self.changes.work.say(Progress::Saved, None);
            cx.invalidate();
        }
    }

    pub(super) fn change_description(&self) -> String {
        let Some(screen) = &self.changes.screen else { return self.results.clone() };
        format!("{}\n{}\n\n{}", tr!("Preview screen “{}”", screen.name), tr!("The two windows use sample records."), self.results)
    }
}

#[cfg(test)]
mod tests;
