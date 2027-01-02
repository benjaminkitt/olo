//! Where a request stands with Claude Code, and the words for it. The
//! window of a request, App Update and New App all say it the same way.

use std::time::SystemTime;

use olo_kit::{clock, tr, when};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub progress: Progress,
    /// What Claude Code has done, oldest first. At most one turns, and
    /// then it is the last.
    pub steps: Vec<Step>,
    /// When a usage limit ends, in Claude Code’s own words.
    pub resets: Option<String>,
    /// Why it couldn’t start or connect, as one line for the person.
    pub reason: Option<String>,
    /// There is a tab to show.
    pub tab: bool,
    /// Another window shows that tab.
    pub elsewhere: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Nobody works on the request.
    Saved,
    Starting,
    Working,
    /// It works, and another window shows its tab.
    Waiting,
    /// Its terminal shows a question. `listed` if it has answers to choose from.
    Asking {
        listed: bool,
    },
    SigningIn,
    /// No draft comes until the person does something.
    Stopped(Reason),
    Drafted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    NotInstalled,
    SignedOut,
    Limit(Limit),
    /// The account can’t use the model OTalk names.
    Model,
    Offline,
    /// Claude Code’s service refuses work for the moment.
    Busy,
    /// It is back at its prompt and sent nothing.
    NoDraft,
    Exited,
    /// The person’s own settings turn on Claude Code’s sandbox.
    Sandbox,
    /// It never started. `State::reason` says why.
    Failed,
    /// The connection to its terminal is gone.
    Lost,
    /// The app changed while the request was open.
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Reached,
    /// Claude Code shows its menu of ways to go on.
    Menu,
    /// It waits for the reset and goes on by itself.
    Continues,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub doing: Doing,
    /// When it ended, or when it began while it turns.
    pub at: SystemTime,
    pub turning: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doing {
    Starting,
    /// Up to its first draft. Most of that time it reads the app.
    Writing,
    Checking,
    Correcting,
    Previewing,
    Working,
    Sending,
}

/// What the person asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Change,
    Update,
    App,
}

impl Step {
    pub fn words(&self) -> &'static str {
        match (self.doing, self.turning) {
            (Doing::Starting, _) => tr!("Starting…"),
            (Doing::Writing, true) => tr!("Reading the app"),
            (Doing::Writing, false) => tr!("Wrote a draft"),
            (Doing::Checking, true) => tr!("Checking the draft"),
            (Doing::Checking, false) => tr!("Checked the draft"),
            (Doing::Correcting, true) => tr!("Correcting the draft"),
            (Doing::Correcting, false) => tr!("Corrected the draft"),
            (Doing::Previewing, true) => tr!("Looking at a preview"),
            (Doing::Previewing, false) => tr!("Looked at a preview"),
            (Doing::Working, _) => tr!("Working on the draft"),
            (Doing::Sending, _) => tr!("Sending the draft"),
        }
    }
}

impl State {
    /// How a request stands before anything else is known.
    pub(super) fn saved() -> Self {
        Self { progress: Progress::Saved, steps: Vec::new(), resets: None, reason: None, tab: false, elsewhere: false }
    }

    /// A title, and what comes next or what the person can do. `app` is
    /// the name of the app.
    pub fn words(&self, job: Job, app: &str) -> (String, String) {
        let fixed = |title: &'static str, sentence: &'static str| (title.to_owned(), sentence.to_owned());
        match self.progress {
            Progress::Saved => fixed(
                tr!("Your request is saved"),
                match job {
                    Job::App => tr!("Ask Claude Code to work on this draft."),
                    _ => tr!("Ask Claude Code when you’re ready."),
                },
            ),
            Progress::Starting | Progress::Working => fixed(
                match job {
                    Job::Change => tr!("Claude Code is working on your change"),
                    Job::Update => tr!("Claude Code is working on the update"),
                    Job::App => tr!("Claude Code is working on your app"),
                },
                match job {
                    // New App opens with an empty form.
                    Job::App => tr!("You can close this window. Resume Latest in New App brings it back."),
                    _ => tr!("You can close this window. The draft will be here when you come back."),
                },
            ),
            Progress::Waiting => fixed(tr!("Claude Code is working in another window"), tr!("You can watch and answer it in Olo Rex Client. The draft will be here when it’s ready.")),
            Progress::Asking { listed } => fixed(
                tr!("Claude Code needs your answer"),
                match listed {
                    _ if self.elsewhere => tr!("Answer it in Olo Rex Client, or choose Show Terminal."),
                    true => tr!("Choose an answer below with the arrow keys, then press Return."),
                    false => tr!("Type your answer below, then press Return."),
                },
            ),
            Progress::SigningIn => fixed(tr!("Sign in to Claude Code"), tr!("Finish in your browser. Claude Code then starts on your request.")),
            Progress::Stopped(reason) => self.stopped(reason, app),
            Progress::Drafted => (
                tr!("Your draft is ready").to_owned(),
                match job {
                    Job::Change => tr!("Try it below with example data. {} stays as it is until you accept the draft.", app),
                    Job::Update => tr!("Only you can approve the update.").to_owned(),
                    Job::App => tr!("Tell Claude Code if something should be different.").to_owned(),
                },
            ),
        }
    }

    fn stopped(&self, reason: Reason, app: &str) -> (String, String) {
        let fixed = |title: &'static str, sentence: &'static str| (title.to_owned(), sentence.to_owned());
        let limited = |sentence: String| (tr!("Claude Code reached its usage limit").to_owned(), sentence);
        match (reason, &self.resets) {
            (Reason::NotInstalled, _) => fixed(tr!("Claude Code isn’t installed"), tr!("Install it on this computer, then ask again. Your request is kept.")),
            (Reason::SignedOut, _) => fixed(tr!("Claude Code isn’t signed in"), tr!("Sign in once. Claude Code then starts on your request.")),
            (Reason::Limit(Limit::Menu), _) => limited(tr!("Choose below what Claude Code does until the limit resets.").to_owned()),
            (Reason::Limit(Limit::Reached), resets) => limited(match resets.as_deref().and_then(reset) {
                Some((None, time)) => tr!("The limit resets at {}. Ask again then.", time),
                Some((Some(day), time)) => tr!("The limit resets on {} at {}. Ask again then.", day, time),
                None => tr!("Ask again when the limit resets.").to_owned(),
            }),
            (Reason::Limit(Limit::Continues), resets) => limited(match resets.as_deref().and_then(reset) {
                Some((None, time)) => tr!("The limit resets at {}. Claude Code then goes on by itself.", time),
                Some((Some(day), time)) => tr!("The limit resets on {} at {}. Claude Code then goes on by itself.", day, time),
                None => tr!("Claude Code goes on by itself when the limit resets.").to_owned(),
            }),
            (Reason::Model, _) => fixed(tr!("Claude Code can’t use Opus 5.6"), tr!("Ask again to use the model you chose in Claude Code.")),
            (Reason::Offline, _) => fixed(tr!("Claude Code can’t connect"), tr!("Check the network, then ask again.")),
            (Reason::Busy, _) => fixed(tr!("Claude Code’s service is busy"), tr!("Wait a moment, then ask again.")),
            (Reason::NoDraft, _) => fixed(tr!("Claude Code stopped without a draft"), tr!("Read its last message below. You can answer it there or ask again.")),
            (Reason::Exited, _) => fixed(tr!("Claude Code closed before it sent a draft"), tr!("Ask again and it goes on from where it was.")),
            (Reason::Sandbox, _) => fixed(tr!("Claude Code can’t send its draft"), tr!("Its sandbox setting stops it. Type /sandbox below, choose “No sandbox”, then ask again.")),
            (Reason::Failed, _) => (tr!("Claude Code couldn’t start").to_owned(), self.reason.clone().unwrap_or_default()),
            (Reason::Lost, _) => fixed(tr!("Claude Code’s terminal isn’t connected"), tr!("It may still be working. Show the terminal to connect again.")),
            (Reason::Stale, _) => (tr!("{} changed after you asked", app), tr!("Ask again for a draft that fits {} as it is now.", app)),
        }
    }
}

/// The day and the time in Claude Code’s “8:06pm (America/Los_Angeles)” or
/// “Jan 5, 8pm (America/Los_Angeles)”, as this desktop writes them. Claude
/// Code runs on this computer, so the time zone is the same.
fn reset(words: &str) -> Option<(Option<String>, String)> {
    let words = words.split(" (").next()?.trim();
    let (day, time) = words.rsplit_once(" at ").or_else(|| words.rsplit_once(", ")).map_or((None, words), |(day, time)| (Some(day), time));
    let (time, noon) = match time.strip_suffix("am") {
        Some(time) => (time, 0),
        None => (time.strip_suffix("pm")?, 12),
    };
    let (hour, minute) = time.split_once(':').unwrap_or((time, "0"));
    let (hour, minute): (u32, u32) = (hour.parse().ok()?, minute.parse().ok()?);
    if !(1..=12).contains(&hour) || minute > 59 {
        return None;
    }
    let day = match day {
        Some(day) => Some(date(day)?),
        None => None,
    };
    Some((day, when::civil_time(hour % 12 + noon, minute, None, when::twenty_four_hour())))
}

/// “Jan 5”, or “Jan 5, 2028” in another year.
fn date(words: &str) -> Option<String> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (month, rest) = words.split_once(' ')?;
    let month = MONTHS.iter().position(|name| *name == month)? as u8 + 1;
    let (day, year) = rest.split_once(", ").map_or((rest, None), |(day, year)| (day, Some(year)));
    let day: u8 = day.parse().ok()?;
    let year = year.map(str::parse::<i32>).transpose().ok()?;
    (1..=31).contains(&day).then(|| clock::written_date(year.unwrap_or_default(), month, day, true, year.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_says_when_it_ends_as_the_desktop_writes_a_time() {
        let said = |limit, resets: &str| State { progress: Progress::Stopped(Reason::Limit(limit)), resets: Some(resets.into()), ..State::saved() }.words(Job::Change, "Hours").1;
        let time = |hour, minute| when::civil_time(hour, minute, None, when::twenty_four_hour());
        assert_eq!(said(Limit::Reached, "8:06pm (America/Los_Angeles)"), format!("The limit resets at {}. Ask again then.", time(20, 6)));
        let day = clock::written_date(0, 1, 5, true, false);
        assert_eq!(said(Limit::Continues, "Jan 5, 12am (America/Los_Angeles)"), format!("The limit resets on {day} at {}. Claude Code then goes on by itself.", time(0, 0)));
        // Another release can say it in other words.
        assert_eq!(said(Limit::Reached, "in a while"), "Ask again when the limit resets.");
    }
}
