//! A request and a reply belong to one installed revision and one Olo
//! release. Closing the review detaches its terminal. Cancelling the
//! request retires its ID, including in another window on this profile.

use super::*;
use crate::{ChangeRequest, agent as terminal};
use anyhow::{Result, ensure};
use olo_kit::watch;
use otalk_tools::requests;

#[derive(Default)]
pub(super) struct Conversation {
    pub(super) terminal: Option<terminal::Workspace>,
    pub(super) watch: Option<watch::Watch>,
    pub(super) revising: bool,
    pub(super) launch_error: Option<String>,
}

pub(crate) enum Action {
    Ask,
    Revise,
    Back,
    Opened(u64, Result<Option<Box<terminal::Request>>, String>),
    Watching(u64, Option<watch::Watch>, bool),
    Changed(u64),
    Cancel,
    ConfirmCancel(u64, bool),
    Cancelled(u64, Result<(), String>),
    Details,
}

impl Updater {
    pub(super) fn follow_request(&mut self, cx: &mut Cx<Self>) {
        self.help.watch = None;
        let Some(question) = self.review.as_ref().filter(|r| r.pending()).and_then(|r| r.question.clone()) else {
            let launch_error = self.help.launch_error.take();
            self.help = Conversation { launch_error, ..Default::default() };
            return;
        };
        let release = self.releases.clone();
        let epoch = self.epoch;
        let sender = cx.messenger();
        cx.work(
            move || {
                let registry = &release.registry;
                let app = &release.newest.manifest.id;
                let watch = (|| {
                    let paths = [requests::path(registry, app, &question.id).ok()?, registry.active_path(app).ok()?];
                    watch::watch(paths, move |_| {
                        sender.send(Msg::Help(Action::Changed(epoch)));
                    })
                })();
                // A fast reply might have arrived before this watch was installed.
                let changed = requests::current_update(registry, app, &question.base, release.newest.manifest.version).is_ok_and(|q| q.as_ref().map(|p| &p.0) != Some(&question.id))
                    || requests::update_answer(registry, app, &question.id, &question.base).is_ok_and(|reply| reply.is_some());
                (watch, changed)
            },
            move |(watch, changed)| Msg::Help(Action::Watching(epoch, watch, changed)),
        );
    }

    fn ask_agent(&mut self, cx: &mut Cx<Self>) {
        let Some(review) = &self.review else { return };
        if self.working || self.confirmation.is_some() || self.completed || review.undo || self.editing || self.code || agent::invoking() || !cx.is_window_active() {
            return;
        }
        let base = review.revision.clone();
        let previous = review.question.clone();
        let prior = review.proposal.clone();
        let directions = self.instructions.read(cx).text().trim().to_owned();
        if self.help.revising && directions.is_empty() {
            self.instructions.focus(cx);
            return;
        }
        self.help = Conversation::default();
        self.working = true;
        self.epoch += 1;
        let epoch = self.epoch;
        self.status = tr!("Preparing the update for an agent…").to_owned();
        let release = self.releases.clone();
        let host = self.host.clone();
        let stop = self.cancel.clone();
        cx.work(
            move || -> Result<Option<Box<terminal::Request>>> {
                let registry = &release.registry;
                let app = &release.newest.manifest.id;
                let to = release.newest.manifest.version;
                let pending = requests::current_update(registry, app, &base, to)?;
                ensure!(pending.as_ref().map(|p| &p.0) == previous.as_ref().map(|q| &q.id), tr!("This proposal is out of date. Refresh the review before continuing."));
                let request = if let (Some(request), None) = (&previous, &prior) {
                    request.clone()
                } else {
                    let mut text =
                        tr!("Please review my changes against the new version. Ask me about conflicts before deciding what to keep, adapt or drop. Explain the result in plain language.").to_owned();
                    let mut random = [0; 16];
                    getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("{e}"))?;
                    let id = format!("update-{to}-{:032x}", u128::from_be_bytes(random));
                    ensure!(!stop.load(Ordering::Acquire), tr!("Review cancelled."));
                    if let (Some(question), Some(summary)) = (previous, prior) {
                        text.push_str(&format!("\n\n{}\n{summary}\n\n{}\n{directions}", tr!("Agent’s proposal"), tr!("Your instructions")));
                        requests::revise_update(registry, app, &question.id, &id, &base, &text)?;
                        ChangeRequest { id, base, rule: None, text }
                    } else {
                        let question = ChangeRequest { id, base, rule: None, text };
                        host.ask(&question)?;
                        question
                    }
                };
                ensure!(!stop.load(Ordering::Acquire), tr!("Review cancelled."));
                Ok(host.agent_request(&request, &stop)?.map(Box::new))
            },
            move |result| Msg::Help(Action::Opened(epoch, result.map_err(|e| e.to_string()))),
        );
    }

    pub(super) fn help_action(&mut self, action: Action, cx: &mut Cx<Self>) {
        match action {
            Action::Opened(epoch, result) if epoch == self.epoch => {
                self.working = false;
                match result {
                    Ok(Some(request)) => {
                        self.help.terminal = Some(terminal::Workspace::new(
                            *request,
                            "Review",
                            |window: &mut Updater, cx| {
                                window.help.terminal = None;
                                cx.invalidate();
                            },
                            cx,
                        ));
                    }
                    Ok(None) => {}
                    Err(e) => self.help.launch_error = Some(e),
                }
                self.check(false, cx);
            }
            Action::Watching(epoch, watch, changed) if epoch == self.epoch => {
                self.help.watch = watch;
                if changed && !self.working && self.confirmation.is_none() {
                    self.check(false, cx);
                }
            }
            Action::Changed(epoch) if epoch == self.epoch && !self.working && self.confirmation.is_none() => self.check(false, cx),
            Action::ConfirmCancel(epoch, yes) if epoch == self.epoch => {
                self.confirmation = None;
                if !yes {
                    self.check(false, cx);
                    return;
                }
                let Some(q) = self.review.as_ref().and_then(|r| r.question.clone()) else { return };
                self.help = Conversation::default();
                self.working = true;
                self.epoch += 1;
                let epoch = self.epoch;
                let release = self.releases.clone();
                cx.work(
                    move || requests::cancel_update(&release.registry, &release.newest.manifest.id, &q.id, &q.base).map_err(|e| e.to_string()),
                    move |result| Msg::Help(Action::Cancelled(epoch, result)),
                );
            }
            Action::Cancelled(epoch, result) if epoch == self.epoch => {
                self.working = false;
                if let Err(e) = result {
                    self.error = true;
                    self.status = e;
                } else {
                    self.check(false, cx);
                }
            }
            _ if self.working || self.editing || self.confirmation.is_some() => return,
            Action::Ask => self.ask_agent(cx),
            Action::Revise if !agent::invoking() && self.review.as_ref().is_some_and(|r| r.proposal.is_some()) => {
                self.help.revising = true;
                self.instructions.update(cx, |f, cx| f.set_text("", cx));
                self.instructions.focus(cx);
            }
            Action::Back => self.help.revising = false,
            Action::Cancel if !agent::invoking() && cx.is_window_active() => {
                let epoch = self.epoch;
                let sender = cx.messenger();
                self.confirmation = Some(open_protected_alert_over(
                    cx.window_id(),
                    tr!("Cancel the update request?"),
                    "warning",
                    tr!("The agent can no longer submit a reply to this request. Your app will stay as it is."),
                    &["Cancel Request", "Keep Waiting"],
                    move |answer| {
                        sender.send(Msg::Help(Action::ConfirmCancel(epoch, answer == Some(0))));
                    },
                ));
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
}

impl Updater {
    pub(super) fn overview_body(&self, review: &Review, heading: String, cx: &mut Cx<Self>) -> Element {
        let free = !self.working && self.confirmation.is_none();
        let window = f32::from(cx.viewport_size().width);
        let width = self.help.terminal.as_ref().map_or(window, |w| w.companion_width(cx));
        let compact = width < 500.;
        let embedded = self.help.terminal.is_some();
        let gap = if compact && !embedded { m::TIGHT } else { m::SPACING };
        let row = || div().flex().flex_row().items_center().flex_shrink_0().gap(px(gap));
        let button = |title: &'static str| Button::new(title).enabled(free);
        let space = || div().flex_1().min_w_0();
        let mut panel = div().size_full().flex().flex_col().gap(px(gap));
        if !embedded {
            panel = panel.p(px(m::WINDOW_INSET));
        }
        if self.help.revising {
            return panel
                .child(StringView::new("Ask for a Revision…").bold(true))
                .child(StringView::new("Describe what you’d like the agent to change.").wrap(true))
                .child(
                    div().flex_1().min_h_0().child(
                        ScrollView::new(&self.instructions_scroll)
                            .auto_hide(true)
                            .focused(self.instructions.read(cx).is_focused())
                            .background(olo_kit::theme::palette().document_background)
                            .child(div().flex().flex_col().p(px(m::TIGHT)).child(&self.instructions)),
                    ),
                )
                .child(row().child(space()).child(button("Back").on_click(cx.msg_with(|_| Msg::Help(Action::Back)))).child(button("Ask an Agent…").on_click(cx.msg_with(|_| Msg::Help(Action::Ask)))));
        }
        let pending = review.pending();
        let answered = review.proposal.is_some();
        let can_ask = !self.completed && !review.undo && !(pending && review.problem.is_some()) && (review.personal || review.needs_help() || pending || answered);
        let can_update = !self.completed && review.draft.is_some() && !pending;
        let mut header = row().child(space().child(StringView::new(heading).bold(true).wrap(true)));
        if !self.completed && self.help.terminal.is_none() && self.pages.len() > 1 {
            header = header.child(button("Show Code").on_click(cx.msg_with(|_| Msg::Help(Action::Details))));
        }
        panel = panel.child(header);
        let label = if self.completed {
            "Your app"
        } else if pending {
            if review.problem.is_some() { "Review with an agent" } else { "Waiting for your agent" }
        } else if answered {
            "Agent’s proposal"
        } else if review.needs_help() {
            "Review with an agent"
        } else if review.personal && !review.undo {
            "Your changes"
        } else {
            "Changes to this app"
        };
        panel = panel.child(StringView::new(label).bold(true).wrap(true)).child(div().flex_1().min_h_0().min_w_0().flex().flex_col().child(&self.left));
        let status = if self.working || self.completed || self.error {
            if self.error && review.problem.is_some() && !self.completed {
                if answered { tr!("The agent’s proposal didn’t pass the checks. Ask for a revision or keep your current version.") } else { tr!("The update needs your input.") }
            } else {
                &self.status
            }
        } else if let Some(error) = &self.help.launch_error {
            error
        } else if answered {
            tr!("Review the proposal and compare the two versions. Nothing has changed yet.")
        } else if pending || review.needs_help() {
            tr!("Only you can approve the update.")
        } else {
            &self.status
        };
        let mut message = StringView::new(status.to_string()).wrap(true).lines(if compact { 2 } else { 3 });
        if self.error || self.help.launch_error.is_some() {
            message = message.color(olo_kit::style::c(olo_kit::theme::palette().failure))
        }
        panel = panel.child(message);
        if pending {
            let cancel = button("Cancel Request").on_click(cx.msg_with(|_| Msg::Help(Action::Cancel)));
            let check = button(if review.problem.is_some() { "Refresh" } else { "Check for Reply" }).on_click(cx.msg_with(|_| Msg::Check));
            if cancel.natural_width() + check.natural_width() + gap + 2. * m::SPACING <= width {
                panel = panel.child(row().child(cancel).child(space()).child(check));
            } else {
                panel = panel.child(row().child(cancel)).child(row().child(check));
            }
        }
        let mut footer = row();
        if can_ask && self.help.terminal.is_none() && (can_update || pending || answered) {
            let action = if pending {
                button("Open Agent").on_click(cx.msg_with(|_| Msg::Help(Action::Ask)))
            } else if answered {
                button("Ask for a Revision…").on_click(cx.msg_with(|_| Msg::Help(Action::Revise)))
            } else {
                button("Ask an Agent…").on_click(cx.msg_with(|_| Msg::Help(Action::Ask)))
            };
            let room = width - 2. * m::WINDOW_INSET;
            let room_for_rest =
                [if can_update { "Compare" } else { "" }, "Later", if can_update { "Update…" } else { "" }].into_iter().filter(|s| !s.is_empty()).map(|s| button(s).natural_width() + gap).sum::<f32>();
            if room_for_rest + action.natural_width() + gap > room {
                panel = panel.child(row().child(action));
            } else {
                footer = footer.child(action)
            }
        }
        if can_update {
            footer = footer.child(button("Compare").on_click(cx.msg_with(|_| Msg::Compare)));
        }
        let close = if !self.completed && self.releases.available() { "Later" } else { "Done" };
        let close = if embedded { button(close).height(m::CONTROL_HEIGHT + 4.) } else { button(close) };
        footer = footer.child(space()).child(close.on_click(cx.msg_with(|_| Msg::Defer)));
        if can_update {
            footer = footer.child(button(if review.undo { "Restore…" } else { "Update…" }).default(true).on_click(cx.msg_with(|_| Msg::Confirm)));
        } else if can_ask && !answered && !pending {
            footer = footer.child(button("Ask an Agent…").default(true).on_click(cx.msg_with(|_| Msg::Help(Action::Ask))));
        }
        let panel = panel.child(footer);
        if let Some(terminal) = &self.help.terminal { div().size_full().flex().flex_col().px(px(m::SPACING)).py(px(m::WINDOW_INSET)).child(terminal.body(panel, cx)) } else { panel }
    }
}
