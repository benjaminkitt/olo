//! The part of App Update that asks Claude Code. A request and its draft
//! belong to one installed revision and one Olo release. Closing the review
//! leaves Claude Code at work. Stopping a request retires its ID, including
//! in another window on this profile.

use super::*;
use crate::{
    ChangeRequest,
    agent::{self as claude, Job, Notice, Pressed, Progress, Reason},
    working::{self, Act, Acts, Asked, Working, complain},
};
use anyhow::{Result, ensure};
use otalk_tools::requests;

pub(super) struct Conversation {
    pub(super) work: Working,
    /// The request that `work` follows, and how it stood at the last look.
    follows: Option<String>,
    stood: Option<Progress>,
    revising: bool,
    /// The ID of a draft, and what the person wrote about it before they
    /// went back to look at it again.
    pub(super) unsent: Option<(String, String)>,
    /// The person pressed a button, and its job isn't done yet.
    pressed: bool,
    /// The window closes once that job is done.
    closing: bool,
    /// The press on Stop, while its question is open.
    stopping: Option<Pressed>,
}

impl Default for Conversation {
    fn default() -> Self {
        Self { work: Working::new(Job::Update), follows: None, stood: None, revising: false, unsent: None, pressed: false, closing: false, stopping: None }
    }
}

pub(crate) enum Action {
    /// A button of the page that shows how the request stands.
    Do(Act),
    Revise,
    Back,
    Saved(u64, Pressed, Result<Box<Saved>, String>),
    Found(String, Option<Pressed>, Result<Box<claude::Request>, String>),
    Stop(u64, bool),
    Stopped(u64, Pressed, Result<(), String>),
    Installed(bool),
    Details,
}

/// A request that is on disk, and how to follow it.
pub(crate) struct Saved {
    question: ChangeRequest,
    agent: Result<Box<claude::Request>, String>,
}

fn follow(host: &dyn TrustedHost, question: &ChangeRequest) -> Result<Box<claude::Request>, String> {
    host.agent_request(question, &AtomicBool::new(false)).map(Box::new).map_err(|error| error.to_string())
}

/// The request about the newest release, if the app has one. Call this on a
/// worker.
pub(crate) fn saved_request(releases: &Releases) -> Option<ChangeRequest> {
    let app = &releases.newest.manifest.id;
    let base = releases.registry.status(app).ok()?.revision;
    let (id, text) = requests::current_update(&releases.registry, app, &base, releases.newest.manifest.version).ok()??;
    Some(ChangeRequest { id, base, rule: None, text })
}

impl Updater {
    fn question(&self) -> Option<&ChangeRequest> {
        self.review.as_ref()?.question.as_ref()
    }

    /// Follow the request of this review. One that has its draft is followed
    /// too, because its tab closes when the person accepts that draft.
    pub(super) fn follow_request(&mut self, cx: &mut Cx<Self>) {
        let Some(id) = self.question().map(|question| question.id.clone()) else {
            self.help = Conversation::default();
            return;
        };
        if self.help.follows.as_ref() != Some(&id) {
            self.help = Conversation { follows: Some(id), ..Default::default() };
            self.look(None, cx);
        }
        self.help.revising = false;
        self.moved(cx);
    }

    fn look(&mut self, press: Option<Pressed>, cx: &mut Cx<Self>) {
        let Some(question) = self.question().cloned() else { return };
        let (host, id) = (self.host.clone(), question.id.clone());
        if press.is_some() {
            self.working = true;
            self.help.pressed = true;
        }
        cx.work(move || (press, follow(host.as_ref(), &question)), move |(press, result)| Msg::Help(Action::Found(id, press, result)));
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

    /// The request stands differently. A draft, a request that another
    /// window stopped and an app that changed meanwhile need a new review.
    fn moved(&mut self, cx: &mut Cx<Self>) {
        let progress = self.help.work.changed(cx);
        let waits = self.review.as_ref().is_some_and(Review::waits);
        if self.working || !waits || !self.help.work.ready(cx) {
            return;
        }
        let before = self.help.stood.replace(progress);
        let over = match progress {
            Progress::Drafted | Progress::Stopped(Reason::Stale) => before != Some(progress),
            Progress::Saved => before.is_some_and(|before| before != progress),
            _ => false,
        };
        if !over {
            return;
        }
        if progress == Progress::Drafted {
            self.help.work.arrived();
        }
        self.help.stopping = None;
        if let Some(question) = self.confirmation.take() {
            question.close();
        }
        self.check(false, cx);
    }

    /// Save a request about this update and ask Claude Code for it. What
    /// should be different about a draft replaces the request it answered,
    /// and a draft that can't be used is asked for again in the same words.
    fn ask_claude(&mut self, press: Pressed, cx: &mut Cx<Self>) {
        let Some(review) = &self.review else { return };
        if self.completed || review.undo || self.code {
            return;
        }
        let different = self.help.revising.then(|| self.instructions.read(cx).text().trim().to_owned());
        if different.as_ref().is_some_and(String::is_empty) {
            self.instructions.focus(cx);
            return;
        }
        let (base, old) = (review.revision.clone(), review.question.clone());
        let summary = review.proposal.as_ref().and_then(|reply| reply.summary.clone()).unwrap_or_default();
        if different.is_none()
            && let Some(press) = claude::pressed(cx)
        {
            // The draft of that request can't be used, so its tab can close.
            self.help.work.stop(press, cx);
        }
        let (release, host) = (self.releases.clone(), self.host.clone());
        self.help.pressed = true;
        self.working = true;
        self.epoch += 1;
        let epoch = self.epoch;
        let save = move || -> Result<Box<Saved>> {
            let registry = &release.registry;
            let app = &release.newest.manifest.id;
            let to = release.newest.manifest.version;
            let current = requests::current_update(registry, app, &base, to)?;
            ensure!(current.map(|(id, _)| id) == old.as_ref().map(|old| old.id.clone()), plan::stale());
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("{e}"))?;
            let id = format!("update-{to}-{:032x}", u128::from_be_bytes(random));
            let usual = tr!("Please review my changes against the new version. Ask me about conflicts before deciding what to keep, adapt or drop. Explain the result in plain language.");
            let text = match (&different, &old) {
                // The person's own words come first, where the page shows them.
                (Some(different), _) => format!("{different}\n\n{usual}\n\n{}\n{summary}", tr!("Claude Code’s draft")),
                (None, Some(old)) => old.text.clone(),
                (None, None) => usual.to_owned(),
            };
            let question = ChangeRequest { id, base, rule: None, text };
            match old {
                Some(old) if different.is_some() => requests::revise_update(registry, app, &old.id, &question.id, &question.base, &question.text)?,
                old => {
                    if let Some(old) = old {
                        requests::cancel_update(registry, app, &old.id, &old.base)?;
                    }
                    host.ask(&question)?;
                }
            }
            let agent = follow(host.as_ref(), &question);
            Ok(Box::new(Saved { question, agent }))
        };
        cx.work(move || (press, save().map_err(|e| e.to_string())), move |(press, result)| Msg::Help(Action::Saved(epoch, press, result)));
    }

    /// Only the person can stop Claude Code.
    fn confirm_stop(&mut self, press: Pressed, cx: &mut Cx<Self>) {
        self.help.stopping = Some(press);
        let (epoch, to) = (self.epoch, cx.messenger());
        let message = tr!("Claude Code stops working on it. {} stays as it is.", self.app_title);
        let buttons = [en!("Stop Request"), en!("Keep Working")];
        self.confirmation = Some(open_protected_alert_over(cx.window_id(), en!("Stop this request?"), "warning", &message, &buttons, move |answer| {
            to.send(Msg::Help(Action::Stop(epoch, answer == Some(0))));
        }));
    }

    /// Retire the request before Claude Code ends, so that a draft it still
    /// sends is refused.
    fn stop(&mut self, press: Pressed, cx: &mut Cx<Self>) {
        let Some(question) = self.question().cloned() else { return };
        self.help.pressed = true;
        self.working = true;
        self.epoch += 1;
        let (epoch, release) = (self.epoch, self.releases.clone());
        let retire = move || requests::cancel_update(&release.registry, &release.newest.manifest.id, &question.id, &question.base).map_err(|e| e.to_string());
        cx.work(move || (press, retire()), move |(press, result)| Msg::Help(Action::Stopped(epoch, press, result)));
    }

    fn act(&mut self, act: Act, cx: &mut Cx<Self>) {
        match act {
            Act::ShowTerminal | Act::HideTerminal => {
                self.help.work.toggle_terminal(cx);
                return;
            }
            _ if self.working || self.editing || self.confirmation.is_some() => return,
            Act::Install => return working::install(),
            _ => {}
        }
        // These start, stop or answer for the person. An agent that drives
        // this window can read all of it and do none of them.
        let Some(press) = claude::pressed(cx) else { return };
        let waits = self.review.as_ref().is_some_and(Review::waits);
        match act {
            Act::Ask | Act::AskAgain if !waits => self.ask_claude(press, cx),
            Act::Ask | Act::AskAgain if self.help.work.session().is_some() => self.help.work.ask(press, cx),
            Act::Ask | Act::AskAgain => self.look(Some(press), cx),
            Act::SignIn => self.help.work.sign_in(press, cx),
            Act::Stop => self.confirm_stop(press, cx),
            Act::Cancel => self.stop(press, cx),
            _ => {}
        }
    }

    pub(super) fn help_action(&mut self, action: Action, cx: &mut Cx<Self>) {
        match action {
            Action::Do(act) => self.act(act, cx),
            Action::Saved(epoch, press, result) if epoch == self.epoch => {
                let closing = self.settle();
                match result {
                    Ok(saved) => {
                        let Saved { question, agent } = *saved;
                        self.help = Conversation { follows: Some(question.id.clone()), ..Default::default() };
                        if let Some(review) = &mut self.review {
                            review.question = Some(question);
                            review.proposal = None;
                            review.problem = None;
                            review.draft = None;
                        }
                        self.help.work.follow(agent, Some(press), Self::heard, cx);
                        self.moved(cx);
                        done(closing, cx);
                    }
                    Err(reason) => {
                        failed(closing, en!("Claude Code couldn’t start"), &reason, cx);
                        // What the person wrote stays in its field. Without
                        // that, find out what became of the request.
                        if !self.help.revising {
                            self.check(false, cx);
                        }
                    }
                }
            }
            Action::Found(id, press, result) if self.help.follows.as_ref() == Some(&id) => {
                let closing = press.is_some() && self.settle();
                self.help.work.follow(result, press, Self::heard, cx);
                self.moved(cx);
                done(closing, cx);
            }
            Action::Stop(epoch, yes) if epoch == self.epoch && self.confirmation.is_some() => {
                self.confirmation = None;
                if let Some(press) = self.help.stopping.take()
                    && yes
                {
                    self.stop(press, cx);
                }
            }
            Action::Stopped(epoch, press, result) if epoch == self.epoch => {
                let closing = self.settle();
                match result {
                    Ok(()) => {
                        self.help.work.stop(press, cx);
                        self.help = Conversation::default();
                        if let Some(review) = &mut self.review {
                            review.question = None;
                            review.problem = None;
                        }
                        self.present(cx);
                        self.check(false, cx);
                        done(closing, cx);
                    }
                    Err(reason) => {
                        failed(closing, en!("This request couldn’t be stopped"), &reason, cx);
                        // It can have ended by itself in the meantime.
                        self.moved(cx);
                    }
                }
            }
            Action::Installed(true) if self.help.work.state(cx).progress == Progress::Stopped(Reason::NotInstalled) => self.help.work.say(Progress::Saved, None),
            _ if self.working || self.editing || self.confirmation.is_some() => return,
            Action::Revise if !agent::invoking() && self.review.as_ref().is_some_and(|r| r.proposal.is_some()) => {
                let about = self.drafted();
                let unsent = self.help.unsent.take().filter(|(draft, _)| about.as_ref() == Some(draft));
                self.revise(&unsent.map(|(_, words)| words).unwrap_or_default(), cx);
            }
            Action::Back => {
                self.help.unsent = self.drafted().zip(self.directions(cx).map(|(_, words)| words));
                self.help.revising = false;
            }
            Action::Details => {
                self.code = !self.code;
                self.selected = if self.code && self.pages.len() > 1 { 1 } else { 0 };
                self.source_side = 0;
                self.show_all = false;
                self.present(cx);
            }
            _ => return,
        }
        cx.invalidate();
    }

    /// The draft that the person reviews.
    fn drafted(&self) -> Option<String> {
        Some(self.review.as_ref()?.proposal.as_ref()?.draft.clone())
    }

    /// The form that asks what should be different about the draft.
    pub(super) fn revise(&mut self, words: &str, cx: &mut Cx<Self>) {
        self.help.revising = true;
        self.instructions.update(cx, |f, cx| f.set_text(words, cx));
        self.instructions.focus(cx);
    }

    /// The request that the form is about, and what it says so far.
    pub(super) fn directions(&self, cx: &Cx<Self>) -> Option<(String, String)> {
        let id = self.question().filter(|_| self.help.revising)?.id.clone();
        Some((id, self.instructions.read(cx).text().to_owned()))
    }

    /// The job that a press asked for is done. Whether the window closes now.
    fn settle(&mut self) -> bool {
        self.working = false;
        self.help.pressed = false;
        std::mem::take(&mut self.help.closing)
    }

    /// What the person pressed is carried out even when the window closes
    /// right after it. The window goes away once that is done.
    pub(super) fn close_later(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.help.pressed {
            self.help.closing = true;
            cx.defer_close();
        }
        self.help.pressed
    }

    /// Claude Code can have been installed while this window was behind.
    pub(super) fn help_activated(&mut self, cx: &mut Cx<Self>) {
        self.help.work.activated(cx);
        if self.help.work.state(cx).progress == Progress::Stopped(Reason::NotInstalled) {
            cx.work(claude::installed, |installed| Msg::Help(Action::Installed(installed)));
        }
    }
}

fn done(closing: bool, cx: &mut Cx<Updater>) {
    if closing {
        cx.close_window();
    }
}

fn failed(closing: bool, title: &str, reason: &str, cx: &mut Cx<Updater>) {
    if closing {
        cx.cancel_deferred_close();
    }
    complain(title, reason, cx);
}

impl Updater {
    fn act_button(&self, act: Act, default: bool, cx: &Cx<Self>) -> Button {
        let free = !self.working && self.confirmation.is_none();
        self.help.work.button(act, default, free, cx).on_click(cx.msg_with(move |_| Msg::Help(Action::Do(act))))
    }

    /// Claude Code has the request, or can have it.
    fn request_body(&self, review: &Review, cx: &mut Cx<Self>) -> Element {
        let work = &self.help.work;
        let words = review.question.as_ref().map(|question| question.text.as_str()).unwrap_or_default();
        let title = en!("Your request");
        let (header, main, acts) = match &review.problem {
            Some(problem) => {
                let words = working::titled(title, StringView::new(words.to_owned()).wrap(true));
                let main = div().flex_1().min_h_0().child(working::well(work.scroll(), [words]));
                (working::header(true, &ICON, en!("Your draft couldn’t be opened"), problem.clone()), main, Acts { left: Act::Cancel, right: Some((Act::AskAgain, true)) })
            }
            None => (work.header(&ICON, &self.app_title, cx), work.body(Asked { title: title.into(), words }, |u: &mut Updater| &mut u.help.work, cx), work.acts(cx)),
        };
        let right = acts.right.map(|(act, default)| self.act_button(act, default, cx));
        let room = f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET;
        frame([header, main, working::buttons(vec![self.act_button(acts.left, false, cx)], right.into_iter().collect(), room)])
    }

    /// What should be different about the draft.
    fn revision_body(&self, cx: &mut Cx<Self>) -> Element {
        let said = tr!("Claude Code changes its draft and sends you a new one. {} stays as it is.", self.app_title);
        let field = ScrollView::new(&self.instructions_scroll)
            .auto_hide(true)
            .focused(self.instructions.is_focused(cx))
            .background(olo_kit::theme::palette().document_background)
            .child(div().flex().flex_col().p(px(m::TIGHT)).child(&self.instructions));
        let free = !self.working && self.confirmation.is_none();
        let written = !self.instructions.read(cx).text().trim().is_empty();
        let back = Button::new("Back").enabled(free).on_click(cx.msg_with(|_| Msg::Help(Action::Back)));
        let ask = self.act_button(Act::Ask, true, cx).enabled(free && written);
        let room = f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET;
        frame([working::header(false, &ICON, en!("What should be different?"), said), div().flex_1().min_h_0().child(field), working::buttons(Vec::new(), vec![back, ask], room)])
    }

    pub(super) fn overview_body(&self, review: &Review, heading: String, cx: &mut Cx<Self>) -> Element {
        if review.pending() {
            return self.request_body(review, cx);
        }
        if self.help.revising {
            return self.revision_body(cx);
        }
        let free = !self.working && self.confirmation.is_none();
        let width = f32::from(cx.viewport_size().width);
        let compact = width < 500.;
        let gap = if compact { m::TIGHT } else { m::SPACING };
        let row = || div().flex().flex_row().items_center().flex_shrink_0().gap(px(gap));
        let button = |title: &'static str| Button::new(title).enabled(free);
        let space = || div().flex_1().min_w_0();
        let answered = review.proposal.is_some();
        let can_ask = !review.undo && (review.personal || review.needs_help() || answered);
        let can_update = review.draft.is_some();
        let mut header = row().child(space().child(StringView::new(heading).bold(true).wrap(true)));
        if self.pages.len() > 1 {
            header = header.child(button("Show Code").on_click(cx.msg_with(|_| Msg::Help(Action::Details))));
        }
        // An update that needs a decision says so under its title.
        let label = if answered {
            Some(en!("Claude Code’s draft"))
        } else if review.needs_help() {
            None
        } else if review.personal && !review.undo {
            Some(en!("Your changes"))
        } else {
            Some(en!("Changes to this app"))
        };
        let starting = self.working && self.help.pressed;
        let status = if starting {
            tr!("Starting…")
        } else if self.error && review.problem.is_some() {
            if answered { tr!("The draft didn’t pass its checks. Ask for changes or keep your current version.") } else { tr!("The update needs your input.") }
        } else if self.working || self.error {
            &self.status
        } else if answered {
            tr!("Review the draft and compare the two versions. Nothing has changed yet.")
        } else if review.needs_help() {
            tr!("Only you can approve the update.")
        } else {
            &self.status
        };
        let mut message = StringView::new(status.to_owned()).wrap(true).lines(if compact { 2 } else { 3 });
        if self.error && !starting {
            message = message.color(olo_kit::style::c(olo_kit::theme::palette().failure))
        }
        let mut panel = div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(gap))
            .p(px(m::WINDOW_INSET))
            .child(header)
            .children(label.map(|label| StringView::new(label).bold(true).wrap(true)))
            .child(div().flex_1().min_h_0().min_w_0().flex().flex_col().child(&self.left))
            .child(message);
        let mut footer = row();
        if can_ask && (can_update || answered) {
            let action = if answered { button("Ask for Changes…").on_click(cx.msg_with(|_| Msg::Help(Action::Revise))) } else { self.act_button(Act::Ask, false, cx) };
            let room = width - 2. * m::WINDOW_INSET;
            let rest = [if can_update { "Compare" } else { "" }, "Later", if can_update { "Update…" } else { "" }];
            let rest = rest.into_iter().filter(|s| !s.is_empty()).map(|s| button(s).natural_width() + gap).sum::<f32>();
            if rest + action.natural_width() + gap > room {
                panel = panel.child(row().child(action));
            } else {
                footer = footer.child(action)
            }
        }
        if can_update {
            footer = footer.child(button("Compare").on_click(cx.msg_with(|_| Msg::Compare)));
        }
        let close = button(if self.releases.available() { "Later" } else { "Done" });
        footer = footer.child(space()).child(close.on_click(cx.msg_with(|_| Msg::Defer)));
        if can_update {
            footer = footer.child(button(if review.undo { "Restore…" } else { "Update…" }).default(true).on_click(cx.msg_with(|_| Msg::Confirm)));
        } else if can_ask && !answered {
            footer = footer.child(self.act_button(Act::Ask, true, cx));
        }
        panel.child(footer)
    }
}

static ICON: SharedString = SharedString::new_static("software-update");

/// The frame that Ask for a Change has too.
fn frame(parts: [Element; 3]) -> Element {
    div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).children(parts)
}
