//! Agent Pins' board (#208) and comments (#186), as the host keeps them beside the pins and
//! the app and `oa` read them alike: the project's bands, the band a pin sits in and where in
//! it, its emphasis, hue and density, whether it is resolved, each person's own folds, and
//! one thread of comments a pin.
//!
//! The board's order is [`page_order`]: the app draws it, `oa pin outline` prints it, and the
//! daemon places a pin by it, so the three never disagree.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::PinInfo;

/// The most bands a project may have.
pub const MOST_BANDS: usize = 24;
/// The most characters of a band's name.
pub const MOST_BAND_NAME: usize = 40;
/// The most threads a project keeps, open and resolved.
pub const MOST_THREADS: usize = 500;
/// The most comments a thread keeps, a deleted one's line among them.
pub const MOST_COMMENTS: usize = 100;
/// The most characters of a comment.
pub const MOST_COMMENT: usize = 2000;

/// A pin's emphasis (`oa pin set --emphasis`): its title larger, as it is, or quieter.
pub const EMPHASES: [&str; 3] = ["strong", "standard", "quiet"];
/// A pin's hue (`oa pin set --hue`), by the look's tab-group colours, in their order
/// (`Palette::group_colors`): what a pin belongs to, never a state.
pub const HUES: [&str; 8] = ["red", "orange", "yellow", "green", "teal", "blue", "purple", "gray"];
/// A pin's density (`oa pin set --density`).
pub const DENSITIES: [&str; 2] = ["compact", "standard"];

/// A band: a named group of a project's pins that its lead defines, drawn as a heading over
/// them in the order the project keeps its bands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinBand {
    pub name: String,
    /// How it starts for everyone: folded to its heading (`oa pin band add --folded`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub folded: bool,
    /// Each person's own fold of it, where they chose one: theirs wins for them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folded_by: BTreeMap<String, bool>,
}

impl PinBand {
    /// Whether it is folded for `person` (none: as it starts).
    pub fn is_folded_for(&self, person: Option<&str>) -> bool {
        person.and_then(|p| self.folded_by.get(p).copied()).unwrap_or(self.folded)
    }
}

/// The name a person's fold of the Resolved band is kept by, among their folds of bands.
pub const RESOLVED_BAND: &str = "";

/// Whether `name` is taken by the board itself: Resolved, and `none`, which means no band.
pub fn band_name_reserved(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("resolved") || name.eq_ignore_ascii_case("none")
}

/// `name` as a band's name: trimmed; refused, in words, where it is empty, too long, holds a
/// control character, or is the board's own.
pub fn band_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("A band needs a name.".into());
    }
    if name.chars().count() > MOST_BAND_NAME {
        return Err(format!("A band's name is at most {MOST_BAND_NAME} characters."));
    }
    if name.chars().any(|c| c.is_control() || crate::pin_view::unseen(c)) {
        return Err("A band's name is one line of characters that show as themselves.".into());
    }
    if band_name_reserved(name) {
        return Err(format!("“{name}” is the board's own: choose another name."));
    }
    Ok(name.to_owned())
}

/// What is asked of a project's bands ([`crate::Request::PinBands`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PinBandAsk {
    List,
    /// A band added: last, or before or after another.
    Add {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        folded: bool,
    },
    Rename {
        name: String,
        to: String,
    },
    /// A band taken away: its pins stay on the board, in no band.
    Remove {
        name: String,
    },
}

/// Where a pin is put in its band ([`PinArrange::at`]). It stays there as pins
/// come, till it is put elsewhere or by its date.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinAt {
    First,
    Last,
    Before(String),
    After(String),
    /// No place of its own again: by when it was made, among the pins nobody placed.
    ByDate,
}

/// Where a pin sits on the board and how it looks, each left as it is where not given
/// (with its set: [`crate::Request::PinSet`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PinArrange {
    /// Its band by name (`""` or `none`: no band; put in another, it has no place yet).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<PinAt>,
    /// One of [`EMPHASES`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emphasis: Option<String>,
    /// One of [`HUES`], or `none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hue: Option<String>,
    /// One of [`DENSITIES`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub density: Option<String>,
}

/// Who resolved a pin or a thread, and when (ms since the epoch).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinResolved {
    pub by: String,
    pub at: i64,
}

/// Who writes or reads a thread: a person, or an agent by its handle. Never known by the name
/// alone, since an agent may be called what a person is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reader {
    Person(String),
    Agent(String),
}

impl Reader {
    /// The one `name` is, by a comment's `role` ([`PinComment::role`]).
    pub fn of(name: &str, role: &str) -> Reader {
        if role == "person" { Reader::Person(name.to_owned()) } else { Reader::Agent(name.to_owned()) }
    }

    pub fn name(&self) -> &str {
        match self {
            Reader::Person(name) | Reader::Agent(name) => name,
        }
    }

    /// What a thread's `seen` keeps this reader by.
    pub fn key(&self) -> String {
        match self {
            Reader::Person(name) => format!("person:{name}"),
            Reader::Agent(handle) => format!("agent:{handle}"),
        }
    }
}

/// What a pin's board says of its thread ([`PinInfo::thread`]): each comment's id and
/// author, whether the thread is resolved, and how far each reader has read. The words are
/// asked for apart ([`crate::Request::PinComments`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinThread {
    #[serde(default)]
    pub comments: Vec<PinThreadEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<PinResolved>,
    /// The last comment each reader has seen, by [`Reader::key`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seen: BTreeMap<String, u64>,
}

/// One comment of a [`PinThread`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinThreadEntry {
    pub id: u64,
    pub by: String,
    /// Whether an agent wrote it, not a person.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

impl PinThreadEntry {
    pub fn is_by(&self, who: &Reader) -> bool {
        self.agent == matches!(who, Reader::Agent(_)) && self.by == who.name()
    }
}

impl PinThread {
    /// How many comments it has, a deleted one's line not among them.
    pub fn size(&self) -> usize {
        self.comments.iter().filter(|c| !c.deleted).count()
    }

    /// How many of its comments are new to `reader`, as every count of them has it: those they
    /// haven't seen, in an open thread. A resolved one asks nothing of anybody.
    pub fn new_for(&self, reader: &Reader) -> usize {
        if self.resolved.is_some() { 0 } else { self.unseen_by(reader) }
    }

    /// How many of its comments `reader` hasn't seen, resolved or not: others', after the last
    /// they saw.
    pub fn unseen_by(&self, reader: &Reader) -> usize {
        let seen = self.seen_by(reader);
        self.comments.iter().filter(|c| !c.deleted && !c.is_by(reader) && c.id > seen).count()
    }

    /// The last of its comments `reader` has seen; 0 for none.
    pub fn seen_by(&self, reader: &Reader) -> u64 {
        self.seen.get(&reader.key()).copied().unwrap_or(0)
    }

    /// Whether it is open: it has comments and isn't resolved.
    pub fn is_open(&self) -> bool {
        self.resolved.is_none() && self.size() > 0
    }
}

/// What is asked of a pin's thread ([`crate::Request::PinComment`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PinCommentAsk {
    Add { text: String },
    /// Comment `id`'s words set again, made from those of its revision `rev`
    /// ([`PinComment::rev`]): refused ([`COMMENT_CHANGED`]) where it has another by then.
    /// Without it, set whatever they are.
    Edit {
        id: u64,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<u64>,
    },
    Remove { id: u64 },
    Resolve,
    Reopen,
    /// Seen by the one asking to comment `to`, the last they were shown; without it, all of
    /// it as it is now.
    Read {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<u64>,
    },
}

/// Which threads [`crate::Request::PinComments`] gives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinCommentsWhich {
    #[default]
    All,
    Open,
    Resolved,
    /// The open ones with comments the one asking hasn't seen.
    New,
    /// None of them: who is asking alone ([`PinThreads::reader`]), for what counts the comments
    /// new to them and shows none.
    Reader,
}

/// The code an edit is refused with where the comment has other words than those it was made
/// from ([`PinCommentAsk::Edit`]).
pub const COMMENT_CHANGED: &str = "comment_changed";

/// Why a comment couldn't go to an agent, as its receipt keeps it ([`PinReceipt::why`]): the
/// agent has left the project. Each reader says it in its own words; any other reason is the
/// daemon's, in words already.
pub const LEFT: &str = "left";
/// The agent is a command (a person's terminal among them), which takes no messages.
pub const TAKES_NO_WORDS: &str = "terminal";

/// What became of a comment for one of the agents it went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    /// The agent has it.
    Delivered,
    /// The agent is in the middle of a step, and reads it when the step ends.
    Waiting,
    /// The agent isn't running: it is kept until it runs again.
    Kept,
    /// It couldn't go (the agent has left the project): `why` says.
    NotDelivered,
}

impl ReceiptState {
    /// How far it has gone, least first: the order a comment's receipt lines are in.
    pub fn rank(self) -> u8 {
        match self {
            Self::NotDelivered => 0,
            Self::Kept => 1,
            Self::Waiting => 2,
            Self::Delivered => 3,
        }
    }
}

/// A comment's going to one agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinReceipt {
    pub to: String,
    pub state: ReceiptState,
    /// When it was delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// One comment, as the Comments pane and `oa pin comments` show it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinComment {
    pub id: u64,
    pub by: String,
    /// `person`, `lead` or `agent`, as it was when it was written.
    pub role: String,
    pub at: i64,
    /// Its words; empty once deleted.
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<i64>,
    /// How many times its words were set again (none: from a host that doesn't say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    /// Where it went, for each agent it went to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<PinReceipt>,
}

impl PinComment {
    pub fn author(&self) -> Reader {
        Reader::of(&self.by, &self.role)
    }
}

/// A pin's whole thread ([`crate::ResponseData::PinComments`],
/// [`crate::ServerPush::PinCommentsUpdated`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinThreadFull {
    pub pin: String,
    pub title: String,
    #[serde(default)]
    pub comments: Vec<PinComment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<PinResolved>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seen: BTreeMap<String, u64>,
}

impl PinThreadFull {
    /// What the board keeps of it ([`PinThread`]).
    pub fn summary(&self) -> PinThread {
        PinThread {
            comments: self.comments.iter().map(|c| PinThreadEntry { id: c.id, by: c.by.clone(), agent: matches!(c.author(), Reader::Agent(_)), deleted: c.deleted.is_some() }).collect(),
            resolved: self.resolved.clone(),
            seen: self.seen.clone(),
        }
    }
}

/// The threads asked for ([`crate::ResponseData::PinComments`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinThreads {
    /// When they were read: a number that rises with each answer and push of threads of one
    /// run of the daemon, so an app that hears two out of order keeps the later one.
    #[serde(default)]
    pub said: u64,
    /// Who asked, as the daemon knows them: whose comments are new.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader: Option<Reader>,
    #[serde(default)]
    pub threads: Vec<PinThreadFull>,
}

/// The rank a pin sorts by in its band, highest first: where it was put, else when it was
/// made, so a band is newest first until its lead places a pin.
pub fn rank(pin: &PinInfo) -> f64 {
    pin.place.unwrap_or(pin.created_at as f64)
}

/// The rank of a pin put first in its band, and, under nought, of one put last: past any
/// time a pin is made at, so it stays there as pins come.
const KEPT: f64 = 1e15;

/// Which part of its band a rank is in: over the pins in the order they were made (1: a pin
/// put first, or beside one), among them (0), or under them (-1).
fn part(rank: f64) -> i8 {
    if rank > KEPT / 2.0 {
        1
    } else if rank < -KEPT / 2.0 {
        -1
    } else {
        0
    }
}

/// Pins highest rank first, then by name.
fn by_rank(a: &&PinInfo, b: &&PinInfo) -> std::cmp::Ordering {
    rank(b).total_cmp(&rank(a)).then_with(|| a.name.cmp(&b.name))
}

/// A group of the board, in the order it is drawn.
#[derive(Debug)]
pub enum Group<'a> {
    /// The pins in no band (or a band the project no longer has), above the first heading.
    Loose(Vec<&'a PinInfo>),
    Band(&'a PinBand, Vec<&'a PinInfo>),
    /// The resolved pins, last, the latest resolved first.
    Resolved(Vec<&'a PinInfo>),
}

impl<'a> Group<'a> {
    pub fn pins(&self) -> &[&'a PinInfo] {
        match self {
            Group::Loose(pins) | Group::Band(_, pins) | Group::Resolved(pins) => pins,
        }
    }
}

/// The board's order of `pins` under `bands`: the loose pins first, then each band in the
/// project's order, then Resolved. In each, the pins set wide first, then the rest, each
/// highest [`rank`] first. A group with no pins isn't given.
pub fn page_order<'a>(pins: &'a [PinInfo], bands: &'a [PinBand]) -> Vec<Group<'a>> {
    let in_order = |mut group: Vec<&'a PinInfo>| {
        group.sort_by(by_rank);
        let (wide, rest): (Vec<_>, Vec<_>) = group.into_iter().partition(|p| p.is_wide());
        wide.into_iter().chain(rest).collect::<Vec<_>>()
    };
    let band_of = |pin: &PinInfo| pin.band.as_deref().and_then(|b| bands.iter().position(|band| band.name == b));
    let open: Vec<&PinInfo> = pins.iter().filter(|p| p.resolved.is_none()).collect();
    let mut groups = Vec::new();
    let loose = in_order(open.iter().copied().filter(|p| band_of(p).is_none()).collect());
    if !loose.is_empty() {
        groups.push(Group::Loose(loose));
    }
    for (i, band) in bands.iter().enumerate() {
        let held = in_order(open.iter().copied().filter(|p| band_of(p) == Some(i)).collect());
        if !held.is_empty() {
            groups.push(Group::Band(band, held));
        }
    }
    let mut resolved: Vec<&PinInfo> = pins.iter().filter(|p| p.resolved.is_some()).collect();
    resolved.sort_by(|a, b| {
        let at = |p: &PinInfo| p.resolved.as_ref().map_or(0, |r| r.at);
        at(b).cmp(&at(a)).then_with(|| a.name.cmp(&b.name))
    });
    if !resolved.is_empty() {
        groups.push(Group::Resolved(resolved));
    }
    groups
}

/// The pins of `pins` in the board's order, one list ([`page_order`]).
pub fn in_page_order<'a>(pins: &'a [PinInfo], bands: &'a [PinBand]) -> Vec<&'a PinInfo> {
    page_order(pins, bands).iter().flat_map(|g| g.pins().to_vec()).collect()
}

/// Where pin `moving` goes among `band` (the band's pins, any order, `moving` among them or
/// not) to be `at`: each pin whose [`PinInfo::place`] changes and what it becomes, `moving`
/// among them. First and last hold as pins come, and one put before or after another stays
/// beside it. The pins set wide stand above the rest ([`page_order`]), so a pin is placed
/// among those of its own width, and first and last are of those. Refused, in words, where
/// `at` names a pin that isn't in the band or is of the other width.
pub fn placed(band: &[&PinInfo], moving: &PinInfo, at: &PinAt) -> Result<Vec<(String, Option<f64>)>, String> {
    let mut others: Vec<&PinInfo> = band.iter().copied().filter(|p| p.name != moving.name).collect();
    others.sort_by(by_rank);
    let mut ranks: Vec<f64> = others.iter().map(|p| rank(p)).collect();
    let beside = |name: &str, said: &str| {
        let i = others.iter().position(|p| p.name == name).ok_or_else(|| format!("pin `{name}` isn't in that band"))?;
        let moved = &moving.name;
        let why = |wide: &str, instead: String| {
            format!("Pin `{moved}` can't go {said} `{name}`: `{wide}` is wide, and wide pins stand above the others in a band. Use {instead}, or put the two in different bands.")
        };
        match (moving.is_wide(), others[i].is_wide()) {
            (false, true) => Err(why(name, format!("--first to put `{moved}` directly under them"))),
            (true, false) => Err(why(moved, format!("--last to put `{moved}` directly above the others"))),
            _ => Ok(i),
        }
    };
    // (Ranked among every pin of the band, whatever its width: no two pins are at one rank,
    // and a pin whose width changes keeps its place.)
    let (i, step) = match at {
        PinAt::First => return Ok(vec![(moving.name.clone(), Some(ranks.first().filter(|r| part(**r) == 1).map_or(KEPT, |r| r + 1.0)))]),
        PinAt::Last => return Ok(vec![(moving.name.clone(), Some(ranks.last().filter(|r| part(**r) == -1).map_or(-KEPT, |r| r - 1.0)))]),
        PinAt::ByDate => return Ok(vec![(moving.name.clone(), None)]),
        PinAt::Before(name) => (beside(name, "before")?, 1.0),
        PinAt::After(name) => (beside(name, "after")?, -1.0),
    };
    // (Half way from the pin named to the next one on that side in the same part of the band,
    // else a step from it. None where the two are too close for a rank between them.)
    let next = if step > 0.0 { i.checked_sub(1) } else { Some(i + 1).filter(|n| *n < ranks.len()) };
    let between = |ranks: &[f64]| match next.map(|n| ranks[n]).filter(|n| part(*n) == part(ranks[i])) {
        Some(next) => Some(ranks[i] / 2.0 + next / 2.0).filter(|mid| *mid != ranks[i] && *mid != next),
        None => Some(ranks[i] + step),
    };
    let mut moved = Vec::new();
    let place = match between(&ranks) {
        Some(place) => place,
        None => {
            let (from, to) = (next.map_or(i, |n| n.min(i)), next.map_or(i, |n| n.max(i)));
            for (n, rank) in room_made(&ranks, from, to) {
                ranks[n] = rank;
                moved.push((others[n].name.clone(), Some(rank)));
            }
            between(&ranks).ok_or_else(|| "There is no room there: put one of its pins elsewhere first.".to_owned())?
        }
    };
    moved.push((moving.name.clone(), Some(place)));
    Ok(moved)
}

/// Room made between the ranks at `from` and `to` of `ranks` (highest first), their order
/// kept: each rank that changes, by its place in `ranks`. Those over or under the pins in the
/// order they were made are ranked again, 1024 from each to the next. Among those, only the
/// pins of the same millisecond move, and only within it, so none of them passes a pin made at
/// another time, now or once one is put by its date.
fn room_made(ranks: &[f64], from: usize, to: usize) -> Vec<(usize, f64)> {
    let kept_part = part(ranks[from]);
    let group = |n: usize| match kept_part {
        0 => ranks[n].ceil(),
        part => f64::from(part),
    };
    let mut changed = Vec::new();
    let mut one = |of: std::ops::Range<usize>| {
        let many = of.len() as f64;
        let (top, step) = match kept_part {
            0 => (group(of.start), 1.0 / many),
            1 => (KEPT + 1024.0 * many, 1024.0),
            _ => (-KEPT, 1024.0),
        };
        for (i, n) in of.enumerate() {
            let rank = top - step * i as f64;
            if rank != ranks[n] {
                changed.push((n, rank));
            }
        }
    };
    let alike = |n: usize| {
        let same = |m: &usize| part(ranks[*m]) == kept_part && group(*m) == group(n);
        let start = (0..=n).rev().take_while(same).last().unwrap_or(n);
        start..(n..ranks.len()).take_while(same).last().unwrap_or(n) + 1
    };
    let first = alike(from);
    let second = alike(to);
    if second != first {
        one(second);
    }
    one(first);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(name: &str, created_at: i64) -> PinInfo {
        serde_json::from_value(serde_json::json!({
            "tree_id": "t", "name": name, "title": name, "owner": "a", "view": {}, "data": {},
            "created_at": created_at, "updated_at": created_at, "data_updated_at": created_at,
        }))
        .unwrap()
    }

    fn names(groups: &[Group<'_>]) -> Vec<Vec<String>> {
        groups.iter().map(|g| g.pins().iter().map(|p| p.name.clone()).collect()).collect()
    }

    /// The one order the app draws, `oa pin outline` prints and the daemon places by. (Faults:
    /// a band's pins oldest first, a wide pin under the columns, a pin of a band since
    /// removed lost from the board, an empty band's heading drawn, Resolved not last or in the
    /// order made.)
    #[test]
    fn the_board_is_newest_first_in_its_bands_with_resolved_last() {
        let band = |name: &str| PinBand { name: name.into(), folded: false, folded_by: BTreeMap::new() };
        let bands = vec![band("This Week"), band("Empty"), band("Release")];
        let mut pins = vec![pin("old", 1), pin("new", 3), pin("mid", 2), pin("gone", 4), pin("wide", 1), pin("rel", 5), pin("done1", 6), pin("done2", 7)];
        pins[1].band = Some("This Week".into());
        pins[2].band = Some("This Week".into());
        pins[4].band = Some("This Week".into());
        pins[4].wide = true;
        pins[3].band = Some("Removed".into());
        pins[5].band = Some("Release".into());
        pins[6].resolved = Some(PinResolved { by: "dana".into(), at: 20 });
        pins[7].resolved = Some(PinResolved { by: "dana".into(), at: 10 });
        pins[6].band = Some("Release".into());
        let groups = page_order(&pins, &bands);
        assert_eq!(names(&groups), [vec!["gone", "old"], vec!["wide", "new", "mid"], vec!["rel"], vec!["done1", "done2"]]);
        assert!(matches!(groups[1], Group::Band(b, _) if b.name == "This Week"));
        assert!(matches!(groups.last(), Some(Group::Resolved(_))));
    }

    /// Pin `name` of `pins` put `at`, as the daemon puts it.
    fn put(pins: &mut [PinInfo], name: &str, at: PinAt) -> Result<(), String> {
        let moving = pins.iter().find(|p| p.name == name).unwrap().clone();
        for (n, place) in placed(&pins.iter().collect::<Vec<_>>(), &moving, &at)? {
            pins.iter_mut().find(|p| p.name == n).unwrap().place = place;
        }
        Ok(())
    }

    fn order(pins: &[PinInfo]) -> Vec<String> {
        in_page_order(pins, &[]).iter().map(|p| p.name.clone()).collect()
    }

    /// Where a lead puts a pin it stays, as pins come: first and last, in a band that was
    /// empty too, and beside the pin named, however often two others are parted; put by its
    /// date, it is one of the others again. (Faults: a pin put first under every pin made
    /// after it, and last of all where the band was empty; two pins at one rank, swapped at
    /// random; the pins put first under a new one once the band was ranked again; a place
    /// that can't be let go; a name outside the band taken; a pin nobody placed given a place
    /// for good as another was put beside it, so that one put by its date stood over a newer
    /// one.)
    #[test]
    fn a_pin_stays_where_its_lead_puts_it() {
        let put = |pins: &mut [PinInfo], name: &str, at: PinAt| put(pins, name, at).unwrap();
        // (Times as pins are made at, milliseconds since 1970.)
        let now = 1_797_923_311_000;
        let mut pins = vec![pin("decisions", now), pin("notes", now + 1)];
        put(&mut pins[..1], "decisions", PinAt::First);
        put(&mut pins, "notes", PinAt::Last);
        pins.extend([pin("standup", now + 2), pin("moved-in", 5), pin("release", now + 3)]);
        assert_eq!(order(&pins), ["decisions", "release", "standup", "moved-in", "notes"]);
        put(&mut pins, "release", PinAt::After("decisions".into()));
        put(&mut pins, "moved-in", PinAt::Before("standup".into()));
        pins.push(pin("new", now + 4));
        assert_eq!(order(&pins), ["decisions", "release", "new", "moved-in", "standup", "notes"]);
        for i in 0..100 {
            put(&mut pins, ["release", "standup"][i % 2], PinAt::After("decisions".into()));
        }
        pins.push(pin("newer", now + 5));
        assert_eq!(order(&pins), ["decisions", "standup", "release", "newer", "new", "moved-in", "notes"]);
        put(&mut pins, "newer", PinAt::First);
        assert_eq!(order(&pins)[..2], ["newer", "decisions"]);
        put(&mut pins, "newer", PinAt::ByDate);
        pins.push(pin("newest", now + 6));
        assert_eq!(order(&pins)[..5], ["decisions", "standup", "release", "newest", "newer"]);
        assert!(super::placed(&pins.iter().collect::<Vec<_>>(), &pins[0], &PinAt::After("zz".into())).is_err());

        // (Two made in one millisecond, and one put between them.)
        let mut pins = vec![pin("a", now), pin("b", now), pin("c", now - 1000), pin("d", now - 2000)];
        put(&mut pins, "d", PinAt::After("a".into()));
        assert_eq!(order(&pins), ["a", "d", "b", "c"]);
        assert_eq!(pins[2].place, None, "a pin made at another time was given a place");
        put(&mut pins, "c", PinAt::First);
        put(&mut pins, "c", PinAt::ByDate);
        assert_eq!(order(&pins), ["a", "d", "b", "c"], "put by its date, over a newer pin");
        for i in 0..200 {
            put(&mut pins, ["c", "d"][i % 2], PinAt::After("a".into()));
        }
        assert_eq!(order(&pins), ["a", "d", "c", "b"]);
    }

    /// The wide pins stand above the rest, and each pin is put among those of its own width:
    /// beside one of them it is right beside it on the board, first and last are the ends of
    /// its width, beside one of the other width is refused, in words, and a pin whose width
    /// changes keeps its place among its new neighbours. (Faults: a place taken and not to be
    /// seen on the board; the refusal judged by what the pin's agent asked for and not by the
    /// person's Full Width, or missed for a pin that comes from another band; two pins at one
    /// rank once a width changes.)
    #[test]
    fn a_pin_is_placed_among_those_of_its_own_width() {
        let wide = |name: &str, at: i64| PinInfo { wide: true, ..pin(name, at) };
        let mut pins = vec![wide("w1", 60), pin("n1", 50), wide("w2", 40), pin("n2", 30), wide("w3", 20), pin("n3", 10)];
        let start = pins.clone();
        for (moving, others) in [("w1", ["w2", "w3"]), ("w3", ["w1", "w2"]), ("n1", ["n2", "n3"]), ("n3", ["n1", "n2"])] {
            for other in others {
                for (at, ahead) in [(PinAt::Before(other.into()), 1), (PinAt::After(other.into()), 0)] {
                    pins = start.clone();
                    put(&mut pins, moving, at.clone()).unwrap();
                    let order = order(&pins);
                    let place = |name: &str| order.iter().position(|n| n == name).unwrap();
                    assert_eq!(place(moving) + ahead, place(other) + 1 - ahead, "{moving} {at:?}: {order:?}");
                }
            }
            for (at, end) in [(PinAt::First, [0, 3]), (PinAt::Last, [2, 5])] {
                pins = start.clone();
                put(&mut pins, moving, at.clone()).unwrap();
                assert_eq!(order(&pins)[end[usize::from(moving.starts_with('n'))]], moving, "{at:?}");
            }
        }

        pins = start.clone();
        let refused = put(&mut pins, "n1", PinAt::Before("w2".into())).unwrap_err();
        assert_eq!(
            refused,
            "Pin `n1` can't go before `w2`: `w2` is wide, and wide pins stand above the others in a band. Use --first to put `n1` directly under them, or put the two in different bands."
        );
        let refused = put(&mut pins, "w1", PinAt::After("n2".into())).unwrap_err();
        assert_eq!(
            refused,
            "Pin `w1` can't go after `n2`: `w1` is wide, and wide pins stand above the others in a band. Use --last to put `w1` directly above the others, or put the two in different bands."
        );
        // (A person's Full Width, and a pin that comes from another band.)
        let mut elsewhere = pin("moved", 5);
        let band: Vec<&PinInfo> = pins.iter().collect();
        assert!(placed(&band, &elsewhere, &PinAt::After("w1".into())).is_err());
        elsewhere.wide_by_person = Some(true);
        assert!(placed(&band, &elsewhere, &PinAt::After("w1".into())).is_ok() && placed(&band, &elsewhere, &PinAt::After("n1".into())).is_err());

        put(&mut pins, "n3", PinAt::First).unwrap();
        pins[5].wide = true;
        assert_eq!(order(&pins), ["n3", "w1", "w2", "w3", "n1", "n2"], "put first, then made wide");
        pins[5].wide = false;
        assert_eq!(order(&pins), ["w1", "w2", "w3", "n3", "n1", "n2"]);
        put(&mut pins, "n1", PinAt::After("n2".into())).unwrap();
        let mut ranks: Vec<f64> = pins.iter().map(rank).collect();
        ranks.sort_by(f64::total_cmp);
        assert!(ranks.windows(2).all(|r| r[0] != r[1]), "two pins at one rank: {ranks:?}");
    }
}
