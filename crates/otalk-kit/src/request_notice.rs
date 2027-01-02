//! The person's requests while no window shows them: one for a change, and
//! one about an update. The app then follows Claude Code itself, and a bar
//! above its documents says when there is something to do. An app that
//! starts again finds the requests it left.

use std::sync::{Arc, atomic::AtomicBool};

use olo_kit::{Proxy, en, tr};

use crate::{
    HubEvent, Options,
    agent::{Follow, Job, Limit, Progress, Reason, Request, State},
    author, updates,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    Draft,
    Question,
    Stopped,
}

impl Notice {
    fn of(state: &State) -> Option<Self> {
        match state.progress {
            Progress::Drafted => Some(Self::Draft),
            Progress::Asking { .. } | Progress::SigningIn => Some(Self::Question),
            // It goes on by itself after this limit, and it may still be
            // working when only the connection to its terminal is gone.
            Progress::Stopped(Reason::Limit(Limit::Continues) | Reason::Lost) => None,
            Progress::Stopped(_) => Some(Self::Stopped),
            Progress::Saved | Progress::Starting | Progress::Working | Progress::Waiting => None,
        }
    }

    pub(crate) fn words(self) -> &'static str {
        match self {
            Self::Draft => tr!("Your draft is ready."),
            Self::Question => tr!("Claude Code needs your answer."),
            Self::Stopped => tr!("Claude Code stopped without a draft."),
        }
    }

    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::Draft => en!("Review Draft…"),
            Self::Question | Self::Stopped => en!("Show Request…"),
        }
    }
}

/// The command that shows the request.
pub(crate) fn command(job: Job) -> &'static str {
    if job == Job::Update { "otalk-update" } else { "otalk-ask" }
}

#[derive(Default)]
struct Watched {
    /// Counts the times a window took the request or left it. An answer
    /// from before that no longer counts.
    turn: u64,
    follower: Option<Follow>,
    found: Option<Notice>,
    notice: Option<Notice>,
}

/// Both requests, and what the bar says about them.
#[derive(Default)]
pub(crate) struct Unattended {
    change: Watched,
    update: Watched,
}

impl Unattended {
    fn of(&mut self, job: Job) -> &mut Watched {
        if job == Job::Update { &mut self.update } else { &mut self.change }
    }

    /// What the bar says. The person's own change comes first.
    pub(crate) fn notice(&self) -> Option<(Job, Notice)> {
        let change = self.change.notice.map(|notice| (Job::Change, notice));
        change.or_else(|| self.update.notice.map(|notice| (Job::Update, notice)))
    }

    /// A window shows the request and follows it from there.
    pub(crate) fn release(&mut self, job: Job) {
        let watched = self.of(job);
        *watched = Watched { turn: watched.turn + 1, ..Watched::default() };
    }

    /// No window shows the request. Find out whether there is one.
    pub(crate) fn look(&mut self, job: Job, options: &Options, proxy: &Proxy) {
        self.release(job);
        if options.private || options.preview {
            return;
        }
        let (Some((profile, app)), Some(host)) = (options.authoring.clone(), options.trusted.clone()) else { return };
        let releases = options.releases.clone().filter(|releases| releases.available());
        if job == Job::Update && releases.is_none() {
            return;
        }
        let (turn, proxy) = (self.of(job).turn, proxy.clone());
        olo_kit::app_kit::pool::run(move || {
            let saved = if job == Job::Update { releases.and_then(|releases| updates::saved_request(&releases)) } else { author::saved_request(&profile, &app) };
            // The window says why a request can't go on. A bar has no room
            // for that.
            if let Some(request) = saved
                && let Ok(request) = host.agent_request(&request, &AtomicBool::new(false))
            {
                proxy.send(HubEvent::RequestFound(job, turn, Box::new(request)));
            }
        })
        .detach();
    }

    pub(crate) fn follow(&mut self, job: Job, turn: u64, request: Request, proxy: &Proxy) {
        let watched = self.of(job);
        if turn == watched.turn {
            let proxy = proxy.clone();
            watched.follower = Some(Follow::new(request, move |state: Arc<State>| proxy.send(HubEvent::RequestMoved(job, turn, state))));
        }
    }

    /// Whether the bar has something else to say. What the person put off
    /// with Later stays away until the request stands differently.
    pub(crate) fn moved(&mut self, job: Job, turn: u64, state: &State) -> bool {
        let (watched, found) = (self.of(job), Notice::of(state));
        if turn != watched.turn || found == watched.found {
            return false;
        }
        watched.found = found;
        watched.notice = found;
        true
    }

    pub(crate) fn later(&mut self, job: Job) {
        self.of(job).notice = None;
    }
}

#[cfg(test)]
mod tests;
