//! Why Account Pool turns a start, a change or an update down. The person gets one sentence
//! that names what helps. The daemon's log gets the place in the code and what was found
//! there.
use crate::{
    db::DbError,
    pool::managed::{Holder, State},
};
use olo_armada_proto::CliKind;
use std::{fmt, panic::Location};

/// What a person can do something about.
#[derive(Debug)]
pub(in crate::engine) enum Why {
    /// Another agent has the program's account. Its name, and its project where that is another.
    Running(CliKind, Option<(String, Option<String>)>),
    /// The last run has ended or is ending, and its sign-in isn't saved yet.
    Ending,
    /// This process may still use the account's folder.
    Using(Holder),
    /// An account change, or a change of how the program signs in, is on its way.
    Changing(CliKind),
    /// Another program's change, or a repair of the project, holds this agent.
    Elsewhere,
    /// A change can't go on by itself. Providers says what it needs.
    Unfinished,
    /// An agent that comes back from a change ended twice before its conversation began.
    EndedTwice(String),
    SigningIn(CliKind),
    NoAccount(CliKind),
    Updating,
    /// An update can't take this agent along yet: it is being started.
    Starting(String),
    /// An update to an earlier build can't: nobody knows its conversation yet.
    Unprompted(String),
    /// Token Manager gave no answer, or none that can be relied on.
    Pool,
    /// Token Manager has lent the account's folder to something else.
    Busy,
    /// The daemon's own records, or the lock on the pool's folder.
    Records,
    /// A process couldn't be told from one of the last run.
    Processes,
    /// What a start was checked against is no longer so.
    Moved,
    Settings,
    /// The sign-in in the account's folder isn't whole, or isn't the one saved last.
    Files,
    Canceled,
    /// Words that have a place of their own: a hold's, the system's, a change's.
    Said(String),
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let words: String = match self {
            Self::Running(cli, Some((name, Some(project)))) => {
                format!(/* words */ "Account Pool runs one {} agent at a time on a host. Stop “{name}” in project “{project}” before starting this one.", cli.display_name())
            }
            Self::Running(cli, Some((name, None))) => {
                format!(/* words */ "Account Pool runs one {} agent at a time on a host. Stop “{name}” before starting this one.", cli.display_name())
            }
            Self::Running(cli, None) => {
                format!(/* words */ "Account Pool runs one {} agent at a time on a host. Stop the one that’s running before starting this one.", cli.display_name())
            }
            Self::Ending => String::from(/* words */ "The last run with this account is still ending. Try again in a moment."),
            Self::Using(holder) if holder.sure => {
                let (name, pid) = (holder.name(), holder.pid);
                format!(/* words */ "“{name}” (process {pid}) still uses this account’s sign-in folder. End it, then try again.")
            }
            Self::Using(holder) => {
                let (name, pid) = (holder.name(), holder.pid);
                format!(/* words */ "Linux doesn’t let Armada check whether “{name}” (process {pid}) still uses this account’s sign-in folder. End it, then try again.")
            }
            Self::Changing(cli) => {
                format!(/* words */ "{} is changing how it signs in or which account it uses. See its progress in Providers, then try again.", cli.display_name())
            }
            Self::Elsewhere => String::from(/* words */ "An account change elsewhere in this project isn’t finished. See its progress in Providers, then try again."),
            Self::Unfinished => String::from(/* words */ "An account change didn’t finish. See what it needs in Providers, then start the agent again."),
            Self::EndedTwice(name) => format!(/* words */ "“{name}” ended twice before its fresh session began. See its terminal, then choose Retry."),
            Self::SigningIn(cli) => {
                format!(/* words */ "Someone is signing in to a {} account on this host. Finish or cancel that sign-in, then try again.", cli.display_name())
            }
            Self::NoAccount(cli) => {
                format!(/* words */ "Account Pool has no active {} account on this host. Add one in Providers, then try again.", cli.display_name())
            }
            Self::Updating => String::from(/* words */ "Armada is updating itself on this host. Try again in a moment."),
            Self::Starting(name) => format!(/* words */ "“{name}” is starting. Try again when it has started."),
            Self::Unprompted(name) => {
                format!(/* words */ "“{name}” hasn’t had its first prompt, and the new build can’t take such a run over. Send it a prompt or stop it, then update again.")
            }
            Self::Pool => String::from(/* words */ "Token Manager on the host didn’t answer. Try again in a moment. If it still doesn’t, restart it."),
            Self::Busy => String::from(/* words */ "Token Manager is using this account for a sign-in or a quota check. Try again when it finishes."),
            Self::Records => String::from(/* words */ "Armada couldn’t read or save its account records on this host. See the daemon’s log there, then try again."),
            Self::Processes => String::from(/* words */ "Armada couldn’t check whether a program still uses this account. See the daemon’s log on the host, then try again."),
            Self::Moved => String::from(/* words */ "This agent or its account changed while it was starting. Start it again."),
            Self::Settings => {
                String::from(/* words */ "One of this agent’s options, or a setting in the account’s folder, would replace the sign-in from Account Pool. Remove it, then try again.")
            }
            Self::Files => String::from(
                /* words */
                "The active account’s sign-in on this host is incomplete, or it isn’t the one Token Manager saved last. Nothing was overwritten. Sign in to that account again in Providers.",
            ),
            Self::Canceled => String::from(/* words */ "The start was canceled."),
            Self::Said(words) => words.clone(),
        };
        f.write_str(&words)
    }
}

/// One refusal: its reason, the place that gave it, and what that place found.
#[derive(Debug)]
pub(in crate::engine) struct No {
    why: Why,
    found: String,
    at: &'static Location<'static>,
}

#[track_caller]
pub(super) fn no(why: Why) -> No {
    No { why, found: String::new(), at: Location::caller() }
}

impl No {
    pub(super) fn because(self, found: impl fmt::Debug) -> Self {
        Self { found: format!("{found:?}"), ..self }
    }

    /// Whether it can pass without anybody's help, so that asking again is worth it.
    pub(super) fn passing(&self) -> bool {
        matches!(self.why, Why::Pool | Why::Busy | Why::Updating | Why::Ending)
    }

    pub(super) fn ending(&self) -> bool {
        matches!(self.why, Why::Ending)
    }

    /// Whether the pool refused what is in the account's folder.
    pub(super) fn files(&self) -> bool {
        matches!(self.why, Why::Files)
    }

    /// What Providers says of a change that waits for somebody. ([`Why::Unfinished`] sends the
    /// person there, and so does Activity.)
    pub(super) fn in_providers(&self) -> String {
        match &self.why {
            Why::Unfinished => String::from(/* words */ "See the daemon’s log on the host, then choose Retry."),
            why => why.to_string(),
        }
    }

    /// For a change of how the program signs in, which goes by the pool's own answers.
    pub(super) fn state(self) -> State {
        let state = match &self.why {
            Why::Using(holder) => State::Using(*holder),
            Why::Canceled => State::Cancelled,
            Why::Pool => State::Retry,
            _ => State::Busy,
        };
        self.said();
        state
    }

    /// The sentence for whoever asked. The log gets it with the place and the cause.
    pub(in crate::engine) fn said(self) -> String {
        let words = self.why.to_string();
        tracing::warn!(place = %self.at, found = %self.found, "Account Pool refused. {words}");
        words
    }
}

/// Told to whoever asked, so the log has it too ([`No::said`]).
impl From<No> for String {
    fn from(no: No) -> Self {
        no.said()
    }
}

impl From<State> for No {
    #[track_caller]
    fn from(found: State) -> Self {
        let why = match found {
            State::Using(holder) => Why::Using(holder),
            State::Busy => Why::Busy,
            State::Waiting | State::Retry => Why::Pool,
            State::Incomplete | State::Conflict | State::GivenUp | State::Repair(..) => Why::Files,
            State::SettingsChanged | State::Override => Why::Settings,
            State::Uncertain => Why::Processes,
            State::Cancelled => Why::Canceled,
            State::Reconciled | State::Released | State::Saved => Why::Moved,
        };
        no(why).because(found)
    }
}

impl From<DbError> for No {
    #[track_caller]
    fn from(found: DbError) -> Self {
        no(Why::Records).because(found)
    }
}

/// Gives a failure, or something missing, its reason.
pub(super) trait OrNo<T> {
    #[track_caller]
    fn or_no(self, why: Why) -> Result<T, No>;
}

impl<T, E: fmt::Debug> OrNo<T> for Result<T, E> {
    #[track_caller]
    fn or_no(self, why: Why) -> Result<T, No> {
        match self {
            Ok(value) => Ok(value),
            Err(found) => Err(no(why).because(found)),
        }
    }
}

impl<T> OrNo<T> for Option<T> {
    #[track_caller]
    fn or_no(self, why: Why) -> Result<T, No> {
        match self {
            Some(value) => Ok(value),
            None => Err(no(why)),
        }
    }
}
