//! How a request stands, from what its files say and what its tab shows.

use std::time::{Duration, SystemTime};

use otalk_tools::{
    requests::Standing,
    work::{self, Kind},
};

use super::{
    progress::{Doing, Progress, Reason, State, Step},
    screen::Screen,
};

/// Claude Code starts on a request in a second or two. After this long, a
/// prompt without a word of the request is no start any more.
pub(super) const START: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Tab {
    /// Nobody works on the request.
    #[default]
    None,
    /// Rex opens it.
    Opening,
    SigningIn,
    Runs(Screen),
    /// With a line for the person, if there is one.
    Ended(Reason, Option<String>),
    Lost(Option<String>),
}

#[derive(Clone, Debug)]
pub(super) struct Course {
    pub standing: Standing,
    pub tab: Tab,
    /// Another window shows the tab.
    pub elsewhere: bool,
    pub asked: SystemTime,
    /// Claude Code has been seen with this request.
    pub worked: bool,
    /// A sign-in has its tab.
    pub open: bool,
}

impl Course {
    pub fn new(standing: Standing) -> Self {
        Self { standing, tab: Tab::None, elsewhere: false, asked: SystemTime::UNIX_EPOCH, worked: false, open: false }
    }

    fn begun(&self, now: SystemTime) -> bool {
        self.worked || self.standing.steps.last().is_some_and(|step| step.began() >= self.asked) || now.duration_since(self.asked).is_ok_and(|past| past >= START)
    }

    pub fn state(&self, now: SystemTime) -> State {
        let begun = self.begun(now);
        let standing = &self.standing;
        let progress = match &self.tab {
            _ if standing.drafted => Progress::Drafted,
            _ if standing.retired => Progress::Saved,
            Tab::SigningIn => Progress::SigningIn,
            // OTalk takes no draft for it any more, whatever its tab shows.
            _ if !standing.current => Progress::Stopped(Reason::Stale),
            Tab::None => Progress::Saved,
            Tab::Opening => Progress::Starting,
            Tab::Ended(reason, _) => Progress::Stopped(*reason),
            Tab::Lost(_) => Progress::Stopped(Reason::Lost),
            Tab::Runs(Screen::Asking { listed }) => Progress::Asking { listed: *listed },
            Tab::Runs(_) if standing.blocked => Progress::Stopped(Reason::Sandbox),
            Tab::Runs(Screen::Stopped { reason, .. }) => Progress::Stopped(*reason),
            Tab::Runs(Screen::Ready) if begun => Progress::Stopped(Reason::NoDraft),
            Tab::Runs(_) if self.elsewhere => Progress::Waiting,
            Tab::Runs(Screen::Working) => Progress::Working,
            Tab::Runs(_) if begun => Progress::Working,
            Tab::Runs(_) => Progress::Starting,
        };
        let mut steps = if progress == Progress::Drafted { Vec::new() } else { rows(&standing.steps, self.asked, begun) };
        if !matches!(progress, Progress::Starting | Progress::Working | Progress::Waiting) {
            steps.retain(|step| !step.turning);
        }
        let tab = match &self.tab {
            Tab::Runs(_) | Tab::Lost(_) => true,
            Tab::SigningIn => self.open,
            _ => false,
        };
        let resets = match &self.tab {
            Tab::Runs(Screen::Stopped { resets, .. }) => resets.clone(),
            _ => None,
        };
        let reason = match &self.tab {
            Tab::Ended(_, reason) | Tab::Lost(reason) => reason.clone(),
            _ => None,
        };
        State { progress, steps, resets, reason, tab, elsewhere: self.elsewhere && tab }
    }
}

/// The rows of a page. The record has a line for each draft Claude Code
/// checked, showed or sent. What it does between two of them is writing or
/// correcting. Each row has the time it ended, and the last one turns.
fn rows(record: &[work::Step], asked: SystemTime, begun: bool) -> Vec<Step> {
    let mut rows = Vec::new();
    let mut between = Some((Doing::Writing, asked));
    for (i, step) in record.iter().enumerate() {
        if let Some((doing @ (Doing::Writing | Doing::Correcting), _)) = between.take() {
            rows.push(Step { doing, at: step.began(), turning: false });
        }
        let doing = match step.kind {
            Kind::Check => Doing::Checking,
            Kind::Preview => Doing::Previewing,
            Kind::Send => Doing::Sending,
        };
        // A command that somebody killed never ends. Asking again leaves it behind.
        if i + 1 == record.len() && step.ended().is_none() && step.began() >= asked {
            rows.push(Step { doing, at: step.began(), turning: true });
            continue;
        }
        let at = step.ended().unwrap_or(step.began());
        if doing != Doing::Sending {
            rows.push(Step { doing, at, turning: false });
        }
        between = Some((if step.kind == Kind::Check && !step.passed { Doing::Correcting } else { Doing::Working }, at));
    }
    if let Some((doing, since)) = between {
        rows.push(Step { doing: if begun { doing } else { Doing::Starting }, at: since.max(asked), turning: true });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::{super::progress::Limit, *};

    fn at(second: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(second)
    }

    /// What the client wrote beside the request: what it did, from when to
    /// when, and whether the checks passed.
    fn record(steps: &[(&str, u64, Option<u64>, bool)]) -> Vec<work::Step> {
        let steps: Vec<_> = steps
            .iter()
            .enumerate()
            .map(|(number, (kind, began, ended, passed))| serde_json::json!({"number": number, "kind": kind, "began": began * 1000, "ended": ended.map(|at| at * 1000), "passed": passed}))
            .collect();
        serde_json::from_value(steps.into()).unwrap()
    }

    fn course(tab: Tab, steps: &[(&str, u64, Option<u64>, bool)]) -> Course {
        Course { tab, asked: at(100), ..Course::new(Standing { current: true, steps: record(steps), ..Default::default() }) }
    }

    fn said(state: &State) -> Vec<(&'static str, u64, bool)> {
        state.steps.iter().map(|step| (step.words(), step.at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs(), step.turning)).collect()
    }

    #[test]
    fn a_page_tells_a_first_draft_from_its_corrections() {
        let mut course = course(Tab::Runs(Screen::Unknown), &[]);
        assert_eq!(course.state(at(101)).progress, Progress::Starting);
        assert_eq!(said(&course.state(at(101))), [("Starting…", 100, true)]);
        course.tab = Tab::Runs(Screen::Working);
        course.worked = true;
        assert_eq!(said(&course.state(at(104))), [("Reading the app", 100, true)]);
        course.standing.steps = record(&[("check", 130, None, false)]);
        assert_eq!(said(&course.state(at(131))), [("Wrote a draft", 130, false), ("Checking the draft", 130, true)]);
        course.standing.steps = record(&[("check", 130, Some(134), false)]);
        let corrected = [("Wrote a draft", 130, false), ("Checked the draft", 134, false), ("Correcting the draft", 134, true)];
        assert_eq!(said(&course.state(at(135))), corrected);
        course.standing.steps = record(&[("check", 130, Some(134), false), ("check", 150, Some(152), true), ("preview", 155, Some(156), true), ("send", 160, None, false)]);
        let all = [
            ("Wrote a draft", 130, false),
            ("Checked the draft", 134, false),
            ("Corrected the draft", 150, false),
            ("Checked the draft", 152, false),
            ("Looked at a preview", 156, false),
            ("Sending the draft", 160, true),
        ];
        assert_eq!(said(&course.state(at(161))), all);
        // Nothing turns while the person has to answer.
        course.tab = Tab::Runs(Screen::Asking { listed: true });
        assert_eq!(said(&course.state(at(162))), all[..5]);
        // Asking again goes on from there. The command that was killed is over.
        course.asked = at(300);
        course.worked = false;
        course.tab = Tab::Opening;
        let state = course.state(at(300));
        assert_eq!((state.progress, said(&state).last().copied()), (Progress::Starting, Some(("Starting…", 300, true))));
        assert_eq!(state.steps.iter().filter(|step| step.turning).count(), 1);
    }

    #[test]
    fn a_prompt_is_a_stop_only_after_the_request_got_there() {
        let mut course = course(Tab::Runs(Screen::Ready), &[]);
        assert_eq!(course.state(at(101)).progress, Progress::Starting);
        assert_eq!(course.state(at(111)).progress, Progress::Stopped(Reason::NoDraft));
        course.worked = true;
        assert_eq!(course.state(at(101)).progress, Progress::Stopped(Reason::NoDraft));
        // Another window has the tab.
        course.elsewhere = true;
        course.tab = Tab::Runs(Screen::Working);
        let state = course.state(at(101));
        assert_eq!((state.progress, state.tab, state.elsewhere), (Progress::Waiting, true, true));
    }

    #[test]
    fn what_the_files_say_comes_before_what_the_tab_shows() {
        let asking = || Tab::Runs(Screen::Asking { listed: false });
        let progress = |tab: Tab, change: fn(&mut Standing)| {
            let mut course = course(tab, &[("check", 130, Some(134), true)]);
            change(&mut course.standing);
            let state = course.state(at(140));
            (state.progress, state.steps.is_empty(), state.tab)
        };
        assert_eq!(progress(asking(), |s| s.drafted = true), (Progress::Drafted, true, true));
        assert_eq!(progress(asking(), |s| s.current = false), (Progress::Stopped(Reason::Stale), false, true));
        assert_eq!(progress(asking(), |s| s.blocked = true), (Progress::Asking { listed: false }, false, true));
        assert_eq!(progress(Tab::Runs(Screen::Ready), |s| s.blocked = true), (Progress::Stopped(Reason::Sandbox), false, true));
        // The sandbox can’t be changed in a terminal that is gone.
        assert_eq!(progress(Tab::Ended(Reason::Exited, None), |s| s.blocked = true), (Progress::Stopped(Reason::Exited), false, false));
        let limit = Screen::Stopped { reason: Reason::Limit(Limit::Continues), resets: Some("8:06pm".into()) };
        assert_eq!(course(Tab::Runs(limit), &[]).state(at(101)).resets.as_deref(), Some("8:06pm"));
        let failed = course(Tab::Ended(Reason::Failed, Some("No room.".into())), &[]).state(at(101));
        assert_eq!(failed.reason.as_deref(), Some("No room."));
    }
}
