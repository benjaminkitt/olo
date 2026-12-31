//! A far host's account made ready for work with agents: what it is
//! given (the [`Item`]s, in their [`GROUPS`]), and which host the
//! Account window is of and what is being done to its account
//! ([`Shown`]). Olo Rex Client keeps these and does the work
//! (`apps/rex/src/account.rs`); they are said over its manage socket
//! (the `account` page) and drawn by [`crate::account_panel`] in
//! Preferences.

use olo_rex_client::ready::Step;
use serde::{Deserialize, Serialize};

use crate::records::{HostConnState, HostStands};

/// One thing an account is given, as the window lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Item {
    Step(Step),
    /// The person's settings for their agents, as on this computer
    /// (`olo_rex_client::carry`).
    Carry,
    /// The agents' sessions used lately, copied to resume them there
    /// (`olo_rex_client::sessions`): by its own Copy only, never a part
    /// of the run of all that is left, nor counted in how ready the
    /// account is (a week of them can be gigabytes, and none is needed).
    Sessions,
    /// Olo's skill for agents (`bridge::SKILL`), in the account's
    /// `~/.claude`.
    Skill,
    /// The person's repositories, all of them as one row: cloned and
    /// set up (`olo_rex_client::repos`; the Repositories window has
    /// each by itself).
    Repos,
}

/// The window's groups, each with its items in their order (and the
/// order all of them are done in). A group is a heading and its rows:
/// what is to come (the person's settings for their agents copied,
/// their repositories cloned) is a row here that opens a window of
/// its own, never a list inside this one.
pub const GROUPS: [(&str, &[Item]); 3] = [
    ("Programs", &[Item::Step(Step::Path), Item::Step(Step::Claude), Item::Step(Step::Codex), Item::Step(Step::Antigravity)]),
    ("Settings", &[Item::Step(Step::Git), Item::Carry, Item::Sessions, Item::Skill]),
    ("Repositories", &[Item::Repos]),
];

impl Item {
    pub fn all() -> impl Iterator<Item = Item> {
        GROUPS.into_iter().flat_map(|(_, items)| items.iter().copied())
    }

    pub fn id(self) -> &'static str {
        match self {
            Item::Step(step) => step.id(),
            Item::Carry => "settings",
            Item::Sessions => "sessions",
            Item::Skill => "skill",
            Item::Repos => "repos",
        }
    }

    pub fn of(id: &str) -> Option<Item> {
        Item::all().find(|item| item.id() == id)
    }

    /// What it is called on its row.
    pub fn title(self) -> &'static str {
        match self {
            Item::Step(step) => step.title(),
            Item::Carry => "Agent settings",
            Item::Sessions => "Agent sessions",
            Item::Skill => "Skill for agents",
            Item::Repos => "Your repositories",
        }
    }

    /// What it is, in a line under its row.
    pub fn why(self) -> &'static str {
        match self {
            Item::Step(step) => step.why(),
            Item::Carry => "Settings, instructions, skills and commands. Never a sign-in or a key.",
            Item::Sessions => "Claude Code’s, Codex’s and Antigravity’s sessions, to resume them there.",
            Item::Skill => "Tells Claude Code and other agents there how to use the bridge and Rex.",
            Item::Repos => "The ones you choose, cloned in your home folder there and set up once.",
        }
    }

    /// Whether it is there on `host`, as last heard; none: not known
    /// (not asked, not answered, or not connected). `who`: this
    /// computer's name and address for git.
    pub fn done(self, host: &HostStands, who: Option<&(String, String)>) -> Option<bool> {
        if host.conn != HostConnState::Connected || !host.ssh {
            return None;
        }
        match self {
            Item::Step(step) => host.account.as_ref().map(|account| account.done(step, who)),
            Item::Carry => host.carried.map(|s| s.all_set()),
            Item::Sessions => host.sessions.map(|s| s.sessions == 0),
            Item::Skill => host.skill,
            Item::Repos => host.repos_there.as_ref().map(|there| there.iter().all(olo_rex_client::repos::There::done)),
        }
    }
}

impl Item {
    /// Whether it is one of what `host`'s account is to have: the
    /// repositories only where the person has chosen some.
    pub fn applies(self, host: &HostStands) -> bool {
        self != Item::Repos || !host.repos.is_empty()
    }

    /// Whether it counts in how ready the account is (not the
    /// sessions: [`Item::Sessions`]).
    pub fn counted(self) -> bool {
        self != Item::Sessions
    }
}

/// How much of the account is ready on `host`: how many of the items
/// are there, of how many, and the names of those that aren't. None
/// where that isn't known.
pub fn tally(host: &HostStands) -> Option<(usize, usize, Vec<&'static str>)> {
    let stands: Vec<(Item, bool)> = Item::all().filter(|item| item.applies(host) && item.counted()).map(|item| item.done(host, None).map(|done| (item, done))).collect::<Option<_>>()?;
    let left: Vec<&'static str> = stands.iter().filter(|(_, done)| !done).map(|(item, _)| olo_kit::words::tr(item.title())).collect();
    Some((stands.len() - left.len(), stands.len(), left))
}

/// What is being done now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Doing {
    pub item: Item,
    /// The line its script wrote last.
    pub line: String,
    /// Taken off, not put there (the skill).
    pub removing: bool,
    /// Of the repositories, the one being cloned now, by its name.
    pub of: Option<String>,
}

/// A zero ID keeps the original message shape for an older peer.
pub(crate) fn legacy_instance(id: &u64) -> bool {
    *id == 0
}

/// What the window is of, and at.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    /// The host's key in the hub.
    pub key: String,
    /// The host behind the saved key when Rex prepared this page.
    #[serde(default, skip_serializing_if = "legacy_instance")]
    pub host_instance_id: u64,
    /// The name it goes by, as the window opened (its title's).
    pub name: String,
    pub doing: Option<Doing>,
    /// Those to be done after it, in their order.
    pub queue: Vec<Item>,
    /// How many have ended since something was last begun with
    /// nothing under way: the one being done is the next of the run
    /// ("Setting up 2 of 3…").
    pub ran: usize,
    /// What couldn't be done, the last time, and what the host said.
    pub failed: Vec<(Item, String)>,
    /// Of the repositories, the one a run couldn't clone, by its name.
    pub failed_repo: Option<String>,
    /// The host is being asked again how the account stands.
    pub checking: bool,
    /// The person's name and address for git, as this computer's git
    /// has them; none: it doesn't say.
    pub who: Option<(String, String)>,
    /// Who the person is on this computer (their account's name here):
    /// who SSH signs in as where the host's address names nobody.
    #[serde(default)]
    pub here: String,
}

/// The account's page as the app says it (the manage socket's
/// `account`): what the window is of and at, and how its host stands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub shown: Shown,
    pub stands: HostStands,
}

impl Shown {
    pub fn failed(&self, item: Item) -> Option<&str> {
        self.failed.iter().find(|(i, _)| *i == item).map(|(_, said)| said.as_str())
    }

    pub fn doing(&self, item: Item) -> Option<&Doing> {
        self.doing.as_ref().filter(|doing| doing.item == item)
    }

    /// Something is being done, or waits to be.
    pub fn busy(&self) -> bool {
        self.doing.is_some() || !self.queue.is_empty()
    }
}
