//! A tree's Activity: what happened that concerns its people, as one list (the app's
//! Activity tab, `oa activity`). A view over the daemon's own events (`EventKind`), the
//! kinds a person is to see, and nothing kept of its own but each person's marks (seen,
//! archived): a fact is written once, and `oa watch`, a lead's cursor and the list read the
//! one row. What an item is now (an approval answered, a file taken off the host, a pin
//! removed) is read from what is there when it is listed.

use serde::{Deserialize, Serialize};

use crate::files::Delivery;

/// Project history names the program and affected agent. Account IDs,
/// labels and the list of other projects stay in the operator view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum AccountStep {
    ChangeRequested,
    WaitingForHandoffs,
    ModeChanged {
        mode: crate::provider_accounts::Mode,
    },
    ModeBlocked,
    Added {
        /// The person signed in again to an account that was already there. This is no step
        /// of its own, because an earlier app can't read a list with a step it doesn't know.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replaced: bool,
    },
    NotAdded,
    LoginBlocked,
    PauseRequested,
    Stopping {
        missing: usize,
    },
    Saved,
    MissingHandoff,
    RepairTranscript,
    SaveBlocked {
        /// Nobody can save it any more. The account needs a new sign-in. (An earlier app reads
        /// this as the step alone, as it does `replaced`.)
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        given_up: bool,
    },
    PauseBlocked,
    StopBlocked,
    SwitchBlocked,
    WaitingForQuota {
        wake: Option<i64>,
        expected: Option<i64>,
    },
    Changed,
    Resumed,
    RestartBlocked {
        /// Another agent of the program runs with the account. (An earlier app reads this as the
        /// step alone.)
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        another_runs: bool,
    },
    Finished,
}

/// How far back a tree's list reaches: its newest this many events of the kinds it shows.
/// Older ones are still kept, by the tree's retention alone; they just aren't listed.
pub const ACTIVITY_REACH: usize = 5_000;

/// The most items one [`crate::Request::ActivityList`] answers with.
pub const ACTIVITY_PAGE_MAX: u32 = 500;

/// What an item is about, which is also what the list filters by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// A file an agent sent the people of its tree.
    File,
    /// A pin added, changed or removed.
    Pin,
    /// An agent asks something of the person: an approval, a question, a decision.
    WantsYou,
    /// An agent stopped on a failure, ran out of quota or was cut off from the daemon, or
    /// a top-level agent waits for the person.
    Agent,
    /// A job that failed.
    Job,
    /// What a person did (sent an agent words, started, stopped or paused it, changed its
    /// settings or reminders, answered it, pressed a pin, changed the Status Board): listed
    /// for every person of the tree, their own come to them seen, and none is counted as
    /// new (the tab's count is what concerns the person). Sent to a reader of wire level 3
    /// and up ([`crate::WIRE_LEVEL`]).
    People,
    /// An agent's reply to a person, or a message between agents. (A person's message to an
    /// agent stays [`Self::People`], and has [`ActivityItem::message`].) Asked for, it lists
    /// every message, people's too; a list of every kind leaves out those between agents.
    /// Sent to a reader of wire level 7 and up ([`crate::replies::REPLIES_WIRE`]).
    Message,
    /// A kind this build doesn't know, from a newer daemon.
    #[serde(other)]
    Unknown,
}

/// Where pressing an item goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "to", rename_all = "snake_case")]
pub enum ActivityTarget {
    /// The file (Save, Open, Show in Folder).
    File { item_id: String },
    /// The Agent Pins tab, this pin shown.
    Pin { name: String },
    /// The agent's box, to answer.
    Approval { handle: String, approval_id: String },
    Question { handle: String, question_id: String },
    /// The Status Board, this entry shown.
    Decision { entry_id: String },
    /// The agent's terminal.
    Agent { handle: String },
    /// Status ▸ Jobs, this job shown.
    Job { job_id: String },
    /// The agent's Advanced… window, its Conversation section: the conversation it resumes
    /// to choose (ARMADA-HOST-20).
    Conversation { handle: String },
    /// Host update flow / Agent Screens tab (held, failed, needs helper, or completed catch-up).
    HostUpdate,
    #[serde(other)]
    Unknown,
}

/// What an item is now, as what it is about stands when it is listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    #[default]
    Open,
    /// What it asked of the person is answered (or no longer asked).
    Answered,
    /// What it is about is gone: its file taken off the host, its pin removed.
    Removed,
    /// Its agent runs again now (an agent's stop, its quota run out).
    RunningAgain,
    /// Said as its event put it when it was written (an older build's, whose payload today's
    /// types can't read): how it stands now isn't known, and it offers nothing that would
    /// need what couldn't be read (its agent, where it names one).
    AsItStood,
    #[serde(other)]
    Unknown,
}

/// The sender named in an unknown-screen notice. Only the displayed
/// names belong here. The envelope can also hold account details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActivitySender {
    Person { name: Option<String> },
    Peer { name: String },
    Relayed { name: String, via: String },
    #[serde(other)]
    Unknown,
}

/// Parts of the line for a reader who speaks another language. The actor is
/// already on the item. Keep the subject here even if its agent is gone and
/// the row no longer has a target. New kinds fall back to the English line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActivityWording {
    ShareExpired { item: String },
    ShareRefused { item: String, caller: String },
    Signed { repo: String, tag: String, role: String, item: String },
    HostUpdated { target: String, skills: bool, screens: bool, from: Option<String> },
    HostNeedsHelper { target: String },
    HostHeld { target: String, screens: Vec<String> },
    HostFailed { target: String, reason: String },
    HostScreensReloaded {
        release: String,
        names: Vec<String>,
    },
    CodexMenu { outcome: String },
    Settings {
        whose: crate::Whose,
        clauses: Vec<crate::BringsClause>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unread: Vec<crate::Unread>,
    },
    Waiting { excerpt: Option<String> },
    // The latest pending change can have a different writer than the indexed event.
    PinChanged { title: String, last: String, multiple: bool },
    FileSent { name: String, size: u64, note: Option<String> },
    PinAdded { title: String },
    PinRemoved { title: String },
    PinTransferred { title: String, from: String, to: String },
    PinSourceOff { title: String },
    PinSourceSet { title: String, command: String, seconds: u64, cwd: String },
    Question { prompt: String, dialog: Option<String> },
    ApprovalNeeded { summary: String, call: Option<String>, silent: bool },
    UnreadApproval { tool: Option<String>, call: String },
    PinAsked { title: String, waits: Option<crate::PinWaitsOn>, why: String },
    DecisionAsked { text: String },
    Quota { provider: String, menu: bool },
    CutOff { why: Option<String> },
    ExitAtStart { code: i64, first: String },
    Exited { code: i64 },
    Lost,
    ChooseConversation,
    UnknownScreen { kept: u64, tries: u64, sender: Option<ActivitySender>, excerpt: Option<String>, inspect: Option<String> },
    JobResult { name: String, status: crate::JobStatus, code: Option<i32> },
    JobAsking { name: String },
    Generic,
    AccountHold { hold: crate::AccountHold },
    Account { program: crate::CliKind, step: AccountStep },
    PortForwarded { port: u16, person: String },
    PortChanged { port: u16, person: String },
    PortStopped { port: u16, person: String },
    Pressed { action: String, title: String },
    Command { handle: String, text: String },
    Message { handle: String, text: String },
    /// As [`Self::Message`], in answer to a message of `to`'s: a person's name, or an agent's
    /// handle.
    Replied { to: String, text: String },
    Started { handle: String },
    Paused { handle: String },
    WindDown { handle: String },
    Approval { handle: String, label: String },
    Board { section: crate::BoardSection, text: String, removed: bool },
    Conversation { handle: String, fresh: bool },
    MadeProject { name: String, folder: String },
    RenamedProject { from: String, to: String },
    MovedProject { name: String, folder: String },
    /// The project's accent colour set: its name in [`crate::project::ACCENTS`].
    ChangedAccent { name: String, accent: String },
    RemovedAccent { name: String },
    AppliedManifest { name: String },
    MadeLead { handle: String, fork: bool },
    Resumed { handle: String },
    Stopped { handle: String },
    Removed { handle: String },
    Answered { handle: String },
    FoldPin { title: String, fold: Option<bool> },
    FoldPins { count: u64, fold: Option<bool> },
    FoldSection { title: String, section: String, fold: Option<bool> },
    FoldSections { title: String, count: u64, fold: Option<bool> },
    Acknowledged { title: String },
    Switched { handle: String, setting: String, on: bool },
    KeepGoingMessage { handle: String },
    ChangedSettings { handle: String, settings: Vec<String> },
    HeldCountdown { handle: String },
    AddedReminder { handle: String, text: String },
    EditedReminder { handle: String, text: String },
    RemovedReminder { handle: String, text: String },
    GaveReminder { handle: String, text: String },
    ChangedHarness { handle: String, from: String, from_model: Option<String>, entry: bool, to: String, to_model: Option<String> },
    Elevated { handle: String, minutes: u64, until: i64 },
    ResetElevation { handle: String, until: i64 },
    EndedElevation { handle: String },
    /// How many lines of history every terminal on the host keeps, set.
    SetScrollback {
        lines: u32,
    },
    #[serde(other)]
    Unknown,
}

/// One item of a tree's Activity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityItem {
    /// The newest event it stands for (the list's order, and where its page goes on from).
    pub seq: u64,
    /// Every event it stands for: a pin changed again and again while unseen is one item.
    /// Marks are put on all of them.
    pub seqs: Vec<u64>,
    /// When its newest event was, and its oldest ("changed 37 times since 14:02").
    pub at_ms: i64,
    pub since_ms: i64,
    pub kind: ActivityKind,
    /// The agent whose doing it is, where an agent's.
    #[serde(default)]
    pub by: Option<String>,
    /// The person whose doing it is, where a person's (a pin set, a decision put on the
    /// board, from the app or `oa`): the "Who" of a row no agent made.
    #[serde(default)]
    pub person: Option<String>,
    /// How the host knew that person as they did it; none where the record doesn't say (one
    /// an older host wrote). Never told to an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_by: Option<crate::KnownBy>,
    /// Who answered what a Wants You item asked, where a person did (an approval, a question
    /// or a decision; none where Auto Approve answered, or the record doesn't say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<PersonNamed>,
    /// What happened, in a line.
    pub line: String,
    /// Absent on older hosts and where the event lacks the parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wording: Option<Box<ActivityWording>>,
    pub target: ActivityTarget,
    #[serde(default)]
    pub state: ActivityState,
    /// How many changes it stands for (a pin's; 1 for the rest).
    #[serde(default = "one")]
    pub count: u32,
    /// The person's marks (an agent is told neither).
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub archived: bool,
    /// How far a pin's changes go that this row counts, written and not yet: what a mark put on
    /// the row has seen of them (`ActivityMark`'s `counted_to`). None where it counts none, to
    /// an agent, and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counted_to: Option<u64>,
    /// The person keeps it unread ([`crate::Request::ActivityMark`]'s `unread`): not seen,
    /// and not marked seen as they look, till they read, open or archive it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept_unread: bool,
    /// The tab's count of new items ([`ActivityPage::unseen`]) leaves this one out: a search
    /// found it past the list's reach, or it is only for the record (a finished update of the
    /// host's Olo). Read, unread or archived, it changes no count. What people did is never
    /// counted either, and is known by its kind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncounted: bool,
    /// The id of the message it is, where it is one: what the app shows it by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// That message is one agent's to another: not among those people and an agent wrote to
    /// each other ([`crate::Request::AgentMessages`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub between_agents: bool,
    /// A file's item, while its file is on the host: what Save needs.
    #[serde(default)]
    pub file: Option<Delivery>,
}

fn one() -> u32 {
    1
}

/// A person a record names, and how the host knew them as they did what it says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonNamed {
    pub name: String,
    /// Never told to an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_by: Option<crate::KnownBy>,
}

/// A page of a tree's Activity, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityPage {
    pub items: Vec<ActivityItem>,
    /// Items the asking person hasn't seen, of every kind the list reaches (archived ones
    /// apart): the tab's count. 0 for an agent.
    pub unseen: u32,
    /// Of those asked for (their kinds, archived or not as asked): not seen, and all.
    pub unseen_here: u32,
    pub total: u32,
    /// There are older ones: asked for with `before_seq` the last item's `seq`.
    pub more: bool,
    /// The list is a person's: its items' marks and the counts of what isn't seen say
    /// something (an agent's has none).
    #[serde(default)]
    pub marked: bool,
    /// Asked for with `news_after`: the items not seen and not archived newer than that
    /// event, of every kind, newest first, at most [`NEWS_MAX`].
    #[serde(default)]
    pub news: Vec<ActivityItem>,
    /// The newest event the list reaches, of every kind: what `news_after` is asked from.
    #[serde(default)]
    pub newest: u64,
    /// The host is still reading its older history for Activity, once after an update: no
    /// item is listed until it has read it all (a list of part of it would leave out what
    /// is still asked of the person, and count pins' changes wrong).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<ActivityReading>,
    /// The tree's pins the asking person hasn't seen as they are: pinned, or changed, since
    /// they last looked (their items not seen and not archived; pins still there). The Pins
    /// tab's badge counts those `added`, marks each by its title, and showing them marks
    /// their `seqs` seen. The newest [`PINS_NEW_MOST`]. None for an agent, nor from an
    /// older daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins_new: Vec<PinNew>,
    /// The replies to the asking person they have not seen, by the agent that wrote them: the
    /// sidebar's counts. None for an agent, nor from an older daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replies_new: Vec<crate::replies::RepliesNew>,
    /// Asked as a search ([`crate::Request::ActivitySearch`]): what it found, past the list's
    /// reach. None for a list, and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found: Option<ActivityFound>,
    /// Asked with `counts`: how many items the tree keeps, however far back, not archived,
    /// and of them of each kind and by each who, what a search's filters show beside their
    /// values. None where not asked, from an older daemon, and while the host still counts
    /// what is older than a list reaches: as it has, the apps are told
    /// ([`crate::ServerPush::ActivityRead`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<ActivityCounts>,
}

/// How many items a tree's whole list has ([`ActivityPage::counts`]), as the person or
/// agent asking may see it: those not archived (`all`), of them of each kind and by each
/// who (an agent's handle, a person's name: the Who column), and the archived apart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityCounts {
    pub all: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<(ActivityKind, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<(String, u32)>,
    #[serde(default)]
    pub archived: u32,
}

/// What a search of Activity's history found ([`ActivityPage::found`]); the page's `total`
/// is how many.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityFound {
    /// More matched than a search lists ([`FIND_MOST`]): these are the newest of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capped: bool,
    /// The host is still storing its older history's words for searching, once after an
    /// update: what it found by words, or by who, is of what it has stored, this far. As it
    /// ends the apps are told ([`crate::ServerPush::ActivityRead`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<ActivityReading>,
}

/// The tool an approval asks about, as typed data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DetailTool {
    /// The harness's trust prompt for a folder (`FOLDER_TRUST_TOOL`).
    FolderTrust,
    /// A named harness tool (e.g. "Bash", "Edit").
    Named { name: String },
    #[serde(other)]
    Unknown,
}

/// Who answered a Wants You item, as typed data so the app words it in the person's language.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DetailAnsweredBy {
    /// A person (name and how the host knew them; `known_by` is stripped for agent callers).
    Person {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known_by: Option<crate::KnownBy>,
    },
    /// An agent, by its handle.
    Agent { handle: String },
    /// The daemon's Auto Approve policy.
    AutoApprove,
    /// A matching allow rule.
    AllowRule,
    #[serde(other)]
    Unknown,
}

/// What answered a Wants You item, as typed data so the app words it in the person's language.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DetailAnswer {
    /// Verbatim answer text or choice label from the person or harness.
    Text { text: String },
    /// Approval answered yes without a button label.
    Yes,
    /// Approval answered no without a button label.
    No,
    /// Approval answered by 1-based choice number when no label was kept.
    Choice { index: usize },
    /// Status Board decision dismissed (removed).
    Dismissed,
    /// Status Board decision moved to `section`.
    MovedTo { section: crate::BoardSection },
    /// Pin ask answered by pressing `action`.
    PinPressed { action: String },
    /// Pin ask acknowledged with Got It.
    GotIt,
    /// Agent's conversation prompt resolved by resuming `conversation`.
    ResumedConversation { conversation: String },
    /// Agent's conversation prompt resolved by starting a new conversation.
    NewConversation,
    #[serde(other)]
    Unknown,
}

/// One file attached to a sent message, as data (basename and size in bytes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailAttachedFile {
    pub name: String,
    pub size: u64,
}

/// A person's press on a pin (`EventKind::PeerMessage` with `"pin"`): title, action, and
/// field values read from the owner's inbox message by `msg_id` (never duplicated in the
/// event payload). The app builds the heading in the person's language.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailPinPress {
    pub title: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<(String, String)>,
}

/// One secondary fact on an [`ActivityDetail`], as typed data so the app words it through the
/// catalogs in all 13 languages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DetailNote {
    Agent { handle: String },
    ToAgent { handle: String },
    ExitCode { code: i64 },
    LostOnRestart,
    Provider { provider: String },
    Folder { path: String },
    RunsEvery { secs: u64 },
    FilesAttached { count: u64 },
    AttachedFiles { files: Vec<DetailAttachedFile> },
    SentAsCommand,
    RemovedFromSection { section: crate::BoardSection },
    BoardSection { section: crate::BoardSection },
    Owner { owner: String },
    BoxTaller,
    ReadFromScreen,
    #[serde(other)]
    Unknown,
}

/// Structured detail for an unled agent holding kept messages behind an unknown screen
/// (`EventKind::DaemonNotice` with `unknown_screen_hold` and `no_lead`). `screen_tail` and
/// `first_words` are given to people, the tree's lead and the agents above the one that stalled.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailUnknownScreen {
    /// Stalled agent's handle.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub handle: String,
    /// Number of kept messages held behind the unknown screen.
    pub kept: u64,
    /// Last lines of the agent's screen when the stall was reported.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub screen_tail: String,
    /// True when the stalled agent's screen had no visible text (so the app words it through
    /// its language catalogs instead of sending a host-made English placeholder).
    #[serde(default, skip_serializing_if = "is_false")]
    pub screen_blank: bool,
    /// First words of the oldest held message.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub first_words: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Full preview detail for one Activity item ([`crate::Request::ActivityDetail`]): what the
/// list row leaves out (the whole words of an approval, question, decision, person's action
/// or agent event; what was answered; choices or options offered). Asked on demand when an
/// item is selected so listing and sorting stay light. Every daemon-originated fact is typed
/// data so the desktop app words it in the person's language through its catalogs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityDetail {
    /// The item's full verbatim words (prompt, message body, decision text, agent's last
    /// message), never cut to a single line or 240 characters, and never a host-made sentence.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// Structured pin press (title, action, and fields read from the owner's inbox message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_press: Option<DetailPinPress>,
    /// Structured unknown-screen stall detail (kept count, screen tail, oldest message's first
    /// words), worded by the app through all 13 catalogs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_screen: Option<DetailUnknownScreen>,
    /// Tool an approval asks about, where present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<DetailTool>,
    /// Full command or tool input (for an approval or a pin's self-updating source).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Choices offered by an approval or options offered by a question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// What answered a Wants You item, as typed data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<DetailAnswer>,
    /// Who answered a Wants You item, as typed data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<DetailAnsweredBy>,
    /// When it was answered, ms since epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at_ms: Option<i64>,
    /// Secondary facts as typed data (rendered by the app in the person's language).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<DetailNote>,
    /// A message's: its conversation, in order, itself among them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thread: Vec<crate::replies::ThreadMessage>,
    /// How many messages that conversation has, where it is too long for `thread` to have all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_of: Option<u32>,
}

/// An order a person chose for a tree's Activity ([`crate::Request::ActivityList`]'s
/// `sort`; none: newest first, the host's own). `up`: oldest first, A to Z. Items alike in
/// it go newest first either way; an item with no one under Who goes after those with
/// someone, either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivitySort {
    pub by: ActivitySortBy,
    pub up: bool,
}

/// What a tree's Activity is sorted by: the app's columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySortBy {
    /// When it happened: its newest event's place in the host's record.
    When,
    /// Who did it: the agent's handle, or the person's name as the host knows them.
    Who,
    /// What it is: its kind, in the order of the app's Show menu (files, pins, what wants
    /// the person, agents, jobs, what people did), then its line.
    What,
}

impl ActivitySort {
    /// Where item `a` goes against `b` in this order.
    pub fn cmp(self, a: &ActivityItem, b: &ActivityItem) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let turned = |o: Ordering| if self.up { o } else { o.reverse() };
        let newest = b.seq.cmp(&a.seq);
        match self.by {
            ActivitySortBy::When => turned(a.seq.cmp(&b.seq)),
            ActivitySortBy::Who => {
                fn who(i: &ActivityItem) -> Option<&str> {
                    i.by.as_deref().or(i.person.as_deref()).filter(|w| !w.is_empty())
                }
                match (who(a), who(b)) {
                    (Some(x), Some(y)) => turned(natural_cmp(x, y)),
                    (x, y) => x.is_none().cmp(&y.is_none()),
                }
                .then(newest)
            }
            ActivitySortBy::What => turned(kind_place(a.kind).cmp(&kind_place(b.kind)).then_with(|| natural_cmp(&a.line, &b.line))).then(newest),
        }
    }
}

/// A kind's place when sorted by what: the Show menu's order.
fn kind_place(kind: ActivityKind) -> u8 {
    match kind {
        ActivityKind::File => 0,
        ActivityKind::Pin => 1,
        ActivityKind::WantsYou => 2,
        ActivityKind::Agent => 3,
        ActivityKind::Job => 4,
        ActivityKind::Message => 5,
        ActivityKind::People => 6,
        ActivityKind::Unknown => 7,
    }
}

/// Words in the order people expect: ignoring case, and runs of digits by their value
/// ("b-web2" before "b-web10"); alike otherwise, in plain order. (The kit's
/// `files::natural_cmp`, which the daemon, built with none of the kit, can't reach.)
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let run = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut digits = String::new();
                    while let Some(&c) = it.peek().filter(|c| c.is_ascii_digit()) {
                        digits.push(c);
                        it.next();
                    }
                    digits.trim_start_matches('0').to_owned()
                };
                let (m, n) = (run(&mut x), run(&mut y));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(&n));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// The most items a search of Activity finds ([`crate::Request::ActivitySearch`]): the most
/// one mark takes. Where more match, the newest are listed and the page says so
/// ([`ActivityFound::capped`]).
pub const FIND_MOST: usize = ACTIVITY_REACH;

/// The filters a search of Activity knows, as `key:value` in its text: what kind of item
/// (`kind:`, [`find_kind`]'s words, and `archived`), who did it (`by:`, an agent's handle
/// or a person's name, whole; `who:` the same), when (`today`, `yesterday`, `week`, the
/// past 7 days, `month`, the past 30), and whether it is new for the person ([`is_new`]:
/// `is:new`, `is:seen`).
pub const FIND_KEYS: &[&str] = &["kind", "by", "who", "when", "is"];

/// The kinds `kind:` names by `word`, as the search's Kind filter says them (`files`,
/// `pins`, `wants-you`, `agents` for agents and jobs, `messages`, `people`), or as `oa --kind` does;
/// none where it names none.
pub fn find_kind(word: &str) -> Option<&'static [ActivityKind]> {
    Some(match word {
        "files" | "file" => &[ActivityKind::File],
        "pins" | "pin" => &[ActivityKind::Pin],
        "wants-you" | "wants" => &[ActivityKind::WantsYou],
        "agents" | "agent" => &[ActivityKind::Agent, ActivityKind::Job],
        "jobs" | "job" => &[ActivityKind::Job],
        "messages" | "message" => &[ActivityKind::Message],
        "people" => &[ActivityKind::People],
        _ => return None,
    })
}

/// The most terms, and the longest value, a search takes: what a person types, with room.
pub const FIND_TERMS_MOST: usize = 32;
pub const FIND_VALUE_MOST: usize = 256;

/// One part of a search ([`ActivityFind`]): any of `any` among an item's words, or under
/// `key` (`who`, `is`); with `not`, none of them. Values lower-cased.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindTerm {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub any: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not: bool,
}

impl FindTerm {
    /// The parts of `text`, but for those still without a value.
    fn all(text: &str) -> Vec<FindTerm> {
        find_tokens(text)
            .into_iter()
            .filter_map(|(key, values, not)| {
                let any: Vec<String> = values.into_iter().filter(|v| !v.is_empty()).map(|v| v.to_lowercase()).collect();
                (!any.is_empty()).then_some(FindTerm { key, any, not })
            })
            .collect()
    }
}

/// A search of a tree's Activity, its whole history ([`crate::Request::ActivitySearch`]),
/// in the query language every Olo app searches with (`olo_kit::search`): every term
/// holds, and the item happened in `since_ms..until_ms` where given (`when:`, turned into
/// times by the asker, whose clock says when today began). Its `kind:` is taken out of its
/// terms ([`ActivityFind::kinds`]): what a list is asked for by `kinds` and `archived`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityFind {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terms: Vec<FindTerm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    /// `kind:`'s kinds (none: every kind), and whether it asks for the archived.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<ActivityKind>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
}

const DAY_MS: i64 = 86_400_000;

/// Why a text or its terms make no search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoSearch {
    /// It has more than [`FIND_TERMS_MOST`] words and filters, or one is over
    /// [`FIND_VALUE_MOST`] bytes.
    TooLong(String),
    /// It names a filter, or a filter's value, that there isn't.
    Unknown(String),
}

impl std::fmt::Display for NoSearch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (NoSearch::TooLong(why) | NoSearch::Unknown(why)) = self;
        f.write_str(why)
    }
}

impl From<NoSearch> for String {
    fn from(why: NoSearch) -> String {
        why.to_string()
    }
}

/// When local day `day` (whole days since 1970) begins, by `offset_at`: how many seconds local
/// time is ahead of UTC at a time. Midnight, or the first moment after it where the clocks skip
/// midnight; the first of two midnights where they go back over it.
fn day_begins(day: i64, offset_at: &impl Fn(i64) -> i64) -> i64 {
    let local = day * DAY_MS;
    let noon = |local_noon: i64| offset_at(local_noon - offset_at(local_noon) * 1000);
    // (The offsets before and after a change of the clocks near it: one of them is midnight's.)
    let (before, after) = (local - noon(local - DAY_MS / 2) * 1000, local - noon(local + DAY_MS / 2) * 1000);
    let on_day = |at: &i64| (at + offset_at(*at) * 1000).div_euclid(DAY_MS) == day;
    [before.min(after), before.max(after)].into_iter().find(on_day).unwrap_or(after)
}

impl ActivityFind {
    /// `text` as a search, `now_ms` and the asker's time zone saying when today and yesterday
    /// began (`offset_at`: how many seconds their local time is ahead of UTC at a time, which
    /// changes where the clocks do). The kit's language (`olo_kit::search::tokens`, which the
    /// static daemon and `oa` build without): words, `"phrases"`, `-word`, and
    /// [`FIND_KEYS`] as `key:value`, `key:a,b` for either, `-key:value` to leave out.
    pub fn parse(text: &str, now_ms: i64, offset_at: impl Fn(i64) -> i64) -> Result<ActivityFind, NoSearch> {
        ActivityFind::from_terms(FindTerm::all(text), now_ms, offset_at)
    }

    /// [`Self::parse`] of what `oa activity --find` is given. A first word that begins with
    /// `--` is looked for as it stands, its quotes too: there it is an option's name, and not
    /// a word to leave out.
    pub fn parse_given(text: &str, now_ms: i64, offset_at: impl Fn(i64) -> i64) -> Result<ActivityFind, NoSearch> {
        let text = text.trim_start();
        let option = text.split(char::is_whitespace).next().filter(|word| word.starts_with("--")).unwrap_or_default();
        let mut terms = FindTerm::all(&text[option.len()..]);
        if !option.is_empty() {
            terms.insert(0, FindTerm { key: None, any: vec![option.to_lowercase()], not: false });
        }
        ActivityFind::from_terms(terms, now_ms, offset_at)
    }

    /// A search of `terms` (as the kit's `Query` parses them), its `when:` turned into
    /// times: the newest start and the latest end of the values chosen.
    fn from_terms(terms: Vec<FindTerm>, now_ms: i64, offset_at: impl Fn(i64) -> i64) -> Result<ActivityFind, NoSearch> {
        // (Every word and filter counted, `kind:` and `when:` too, which are no terms after.)
        if terms.len() > FIND_TERMS_MOST {
            return Err(NoSearch::TooLong(format!("a search takes at most {FIND_TERMS_MOST} words and filters: {} were given", terms.len())));
        }
        let mut find = ActivityFind::default();
        let day = (now_ms + offset_at(now_ms) * 1000).div_euclid(DAY_MS);
        let begins = |day: i64| day_begins(day, &offset_at);
        for mut term in terms {
            // (`who:` is `by:`'s other name.)
            if term.key.as_deref() == Some("who") {
                term.key = Some("by".into());
            }
            if term.key.as_deref() == Some("kind") {
                if term.not {
                    return Err(NoSearch::Unknown("-kind: isn't offered: choose the kinds to list (files, pins, wants-you, agents, people, archived)".into()));
                }
                for value in &term.any {
                    match (value.as_str(), find_kind(value)) {
                        ("archived", _) => find.archived = true,
                        (_, Some(kinds)) => {
                            for kind in kinds {
                                if !find.kinds.contains(kind) {
                                    find.kinds.push(*kind);
                                }
                            }
                        }
                        (other, None) => return Err(NoSearch::Unknown(format!("no kind:{other}: files, pins, wants-you, agents, people or archived"))),
                    }
                }
                continue;
            }
            if term.key.as_deref() != Some("when") {
                find.terms.push(term);
                continue;
            }
            if term.not {
                return Err(NoSearch::Unknown("-when: isn't offered: choose when it happened (today, yesterday, week or month)".into()));
            }
            let (mut since, mut until) = (i64::MAX, Some(i64::MIN));
            for value in &term.any {
                let (from, to) = match value.as_str() {
                    "today" => (begins(day), None),
                    "yesterday" => (begins(day - 1), Some(begins(day))),
                    "week" => (now_ms - 7 * DAY_MS, None),
                    "month" => (now_ms - 30 * DAY_MS, None),
                    other => return Err(NoSearch::Unknown(format!("no when:{other}: today, yesterday, week or month"))),
                };
                since = since.min(from);
                until = match (until, to) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            }
            // (Two `when:` terms: both hold.)
            find.since_ms = Some(find.since_ms.map_or(since, |s| s.max(since)));
            find.until_ms = match (find.until_ms, until) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        find.check()?;
        Ok(find)
    }

    /// Whether it is a search the daemon takes: its filters known, their values too, and
    /// its size bounded.
    pub fn check(&self) -> Result<(), NoSearch> {
        let unknown = |why: String| Err(NoSearch::Unknown(why));
        if self.terms.len() > FIND_TERMS_MOST {
            return Err(NoSearch::TooLong(format!("a search takes at most {FIND_TERMS_MOST} words and filters: {} were given", self.terms.len())));
        }
        for term in &self.terms {
            if term.any.is_empty() || term.any.len() > FIND_TERMS_MOST || term.any.iter().any(|v| v.is_empty() || v.len() > FIND_VALUE_MOST) {
                return Err(NoSearch::TooLong(format!("a search's words are 1 to {FIND_VALUE_MOST} bytes long, at most {FIND_TERMS_MOST} to a filter")));
            }
            match term.key.as_deref() {
                None | Some("by" | "who") => {}
                Some("is") => {
                    if let Some(other) = term.any.iter().find(|v| !matches!(v.as_str(), "new" | "seen")) {
                        return unknown(format!("no is:{other}: new or seen"));
                    }
                }
                Some("when") => return unknown("when: is given as times (since_ms, until_ms)".into()),
                Some("kind") => return unknown("kind: is given as kinds (kinds, archived)".into()),
                Some(other) => return unknown(format!("no filter {other}: in Activity: kind, by, when or is")),
            }
        }
        Ok(())
    }

    /// Whether it asks for nothing: the list whole, as far back as a list reaches.
    pub fn is_empty(&self) -> bool {
        *self == ActivityFind::default()
    }

    /// Whether it asks for no more than kinds, or the archived: no words, who, when or what
    /// is new.
    pub fn only_kinds(&self) -> bool {
        self.terms.is_empty() && self.since_ms.is_none() && self.until_ms.is_none()
    }

    /// Whether it is matched by the words stored with each event (words, or who did it): what
    /// an event of an older database has only once they are stored
    /// ([`ActivityFound::reading`]).
    pub fn reads_words(&self) -> bool {
        self.terms.iter().any(|t| matches!(t.key.as_deref(), None | Some("by" | "who")))
    }

    /// Whether it asks what the person has seen (`is:`): a person's to ask, an agent having
    /// no marks.
    pub fn asks_seen(&self) -> bool {
        self.terms.iter().any(|t| t.key.as_deref() == Some("is"))
    }

    /// Whether an item passes the search's `is:` filters: `seen` says that it is no longer
    /// new ([`is_new`]).
    pub fn matches_seen(&self, seen: bool) -> bool {
        self.terms.iter().filter(|t| t.key.as_deref() == Some("is")).all(|t| t.any.iter().any(|v| (v == "seen") == seen) != t.not)
    }

    /// Its words and names lower-cased, as an item's are kept ([`search_words`]): what a
    /// search from a program that didn't is matched by.
    pub fn lowered(mut self) -> ActivityFind {
        for value in self.terms.iter_mut().flat_map(|t| t.any.iter_mut()) {
            *value = value.to_lowercase();
        }
        self
    }

    /// Whether an item matches: `words` its words, `who` who did it (both lower-cased, as
    /// [`search_words`] makes them), `at_ms` when, and `seen` whether it is no longer new
    /// ([`is_new`]).
    pub fn matches(&self, words: &str, who: &str, at_ms: i64, seen: bool) -> bool {
        self.since_ms.is_none_or(|s| at_ms >= s)
            && self.until_ms.is_none_or(|u| at_ms < u)
            && self.terms.iter().all(|t| {
                let has = |v: &String| match t.key.as_deref() {
                    None => words.contains(v.as_str()),
                    Some("by" | "who") => who == v,
                    Some("is") => (v == "seen") == seen,
                    _ => false,
                };
                t.any.iter().any(has) != t.not
            })
    }
}

/// Whether an item is new for the person, which is what `is:new` finds and the app draws in
/// bold with a dot. An archived item never is. Any other is new until it is seen, and after
/// that while the app still draws it new (`drawn`): the app marks what it lists seen as the
/// person looks, and draws it new until they leave the tab.
pub fn is_new(seen: bool, archived: bool, drawn: bool) -> bool {
    !archived && (!seen || drawn)
}

/// An item's words for a search, lower-cased: each of `parts` on a line of its own (its
/// line, what its event said, the names it carries), each said once.
pub fn search_words<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let lower = part.to_lowercase();
        if out.split('\n').any(|line| line.contains(&lower)) {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&lower);
    }
    out
}

/// The pieces of a search's text: each a filter's key (one of [`FIND_KEYS`], lower-cased)
/// or none, its values, and whether it is left out. As `olo_kit_base::search::tokens` reads
/// them.
fn find_tokens(text: &str) -> Vec<(Option<String>, Vec<String>, bool)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(first) = text[i..].chars().next() {
        let start = i;
        i += first.len_utf8();
        if first.is_whitespace() {
            continue;
        }
        let not = first == '-';
        let word = if not { i } else { start };
        let word_end = text[i..].find(char::is_whitespace).map_or(text.len(), |e| i + e);
        let key = text[word..word_end]
            .find(':')
            .map(|k| (&text[word..word + k], word + k))
            .filter(|(k, _)| !k.is_empty() && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') && FIND_KEYS.iter().any(|known| known.eq_ignore_ascii_case(k)));
        let mut at = key.map_or(word, |(_, end)| end + 1);
        let mut values = Vec::new();
        loop {
            let range = if b.get(at) == Some(&b'"') {
                let from = at + 1;
                let end = text[from..].find('"').map_or(text.len(), |e| from + e);
                i = if end < text.len() { end + 1 } else { end };
                from..end
            } else {
                i = if key.is_some() { text[at..].find(|c: char| c.is_whitespace() || c == ',').map_or(text.len(), |e| at + e) } else { word_end };
                at..i
            };
            values.push(text[range].to_owned());
            if key.is_none() || b.get(i) != Some(&b',') {
                break;
            }
            at = i + 1;
        }
        out.push((key.map(|(k, _)| k.to_lowercase()), values, not));
    }
    out
}

/// One item of a tree's Activity whole ([`crate::Request::ActivityShow`], `oa activity TREE
/// show SEQ`): its row and what the row leaves out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityShown {
    pub item: ActivityItem,
    /// The whole words, the answer and the notes ([`ActivityDetail`]); none where the host
    /// keeps nothing more than the row says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ActivityDetail>,
    /// Where the files a person's message carried are, told to the agent whose own folder
    /// holds them alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_in: Option<String>,
}

/// Items of a tree's Activity whole, as asked by their `seq` ([`crate::Request::ActivityShow`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityShowing {
    pub items: Vec<ActivityShown>,
    /// Those asked for that the asker can't be shown: gone (by the tree's retention) or not
    /// theirs to see, which it doesn't tell apart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<u64>,
}

/// The most items one [`crate::Request::ActivityShow`] asks for.
pub const SHOW_MOST: usize = 100;

/// A reference to an Activity item, to paste to an agent: where it is and what it is, then
/// the command that shows it whole (`oa activity TREE show SEQ`), as Armada's Copy Reference
/// of an agent ends with `oa agent show`. It names the item's kind, who and when, never its
/// own words: a line can quote a message, which the agent reads through `oa`, as what it may
/// see.
pub fn reference(tree_id: &str, project: &str, item: &ActivityItem, host: Option<&str>) -> String {
    let one_line = |label: &str| label.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect::<String>();
    let kind = match item.kind {
        ActivityKind::File => "file",
        ActivityKind::Pin => "pin",
        ActivityKind::WantsYou => "request",
        ActivityKind::Agent => "agent event",
        ActivityKind::Job => "job",
        ActivityKind::Message => "message",
        ActivityKind::People if item.message.is_some() => "message",
        ActivityKind::People => "action",
        ActivityKind::Unknown => "item",
    };
    let who = item.by.as_deref().or(item.person.as_deref()).filter(|w| !w.is_empty()).map(|w| format!(" by {}", one_line(w))).unwrap_or_default();
    let host = host.map(|label| format!(", host “{}”", one_line(label))).unwrap_or_default();
    let seq = item.seq;
    format!("{tree_id}/activity/{seq} (project “{}”, {kind}{who}, {}{host}). oa activity {tree_id} show {seq}", one_line(project), utc_said(item.at_ms))
}

/// `at_ms` as a date and time in UTC, to the minute: "2026-12-21 14:02 UTC".
pub fn utc_said(at_ms: i64) -> String {
    let secs = at_ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // (A civil date from days since 1970: Howard Hinnant's `civil_from_days`.)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", rest / 3600, rest % 3600 / 60)
}

/// The most pins a page says are new to the person ([`ActivityPage::pins_new`]): the
/// newest. Each carries two events at most (its pinning and its run of changes, which
/// marked seen marks the run's older changes too), so all of them are marked at once
/// (`ActivityMark` takes [`ACTIVITY_REACH`]); those past them come on a page after.
pub const PINS_NEW_MOST: usize = 500;

/// A pin a person hasn't seen as it is ([`ActivityPage::pins_new`]): its name, whether
/// they haven't seen it pinned (else changed), and the events that, marked seen, say they
/// have.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinNew {
    pub name: String,
    #[serde(default)]
    pub added: bool,
    pub seqs: Vec<u64>,
    /// How far its changes go ([`PinCounted::to`]): a pin drawn from before that shows less than
    /// is new of it. None from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counted_to: Option<u64>,
}

/// How far a pin's changes go. Its host numbers them, and the pin's making and removal, each
/// higher than any before it of a pin of that name. (What is done of its source, which changes
/// nothing it shows, has the last one's.) `to` is the last one's: of those written as
/// events, and of those of the last minute, counted and shown on the newest event's row until
/// they are written as an event of their own. 0 where an older host wrote its last. (With no
/// number, a mark sent as a pin changed again marked that change seen, which nobody had.)
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinCounted {
    pub name: String,
    pub to: u64,
}

/// How far a host has come reading its older history for Activity: events read, of how many.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityReading {
    pub read: u64,
    pub of: u64,
}

impl ActivityReading {
    /// How far, in whole percent: never 100 until it is all read.
    pub fn percent(&self) -> u64 {
        if self.read >= self.of { 100 } else { (self.read * 100 / self.of.max(1)).min(99) }
    }
}

/// The most items a page's `news` carries.
pub const NEWS_MAX: usize = 20;

/// What an event is to a tree's Activity, each with what it is about: kept by the daemon
/// with the event as it is written, and read by an app to know which events may change its
/// list ([`activity_of`]).
pub mod act {
    /// A file an agent sent: its item's id.
    pub const FILE: &str = "file";
    /// A pin made or removed, or its source set or taken off: its name.
    pub const PIN: &str = "pin";
    /// A pin's changes (counted a minute at a time): its name. A run of them is one item.
    pub const PIN_CHANGED: &str = "pin_changed";
    /// An approval, a question (their ids) or a decision (its entry's) asked of a person;
    /// an agent's conversation to choose (`conversation:` and its handle).
    pub const WANTS: &str = "wants";
    /// An agent stopped on a failure, lost as the daemon restarted, out of quota, or cut off
    /// from the daemon (its sockets gone for good): its handle.
    pub const AGENT: &str = "agent";
    /// A job that failed, or one a person asked for or ran again, ended; or one may be
    /// waiting at its terminal for an answer: its id.
    pub const JOB: &str = "job";
    /// An agent's turn's end: its handle (a top-level agent's is its "waiting for you").
    pub const IDLE: &str = "idle";
    /// What a person did: what it is about (the agent's handle; the approval's or the
    /// question's id, the board entry's, where it answered one).
    pub const PEOPLE: &str = "people";
    /// A message between agents. (Its own act, listed by its key's index: the list of the
    /// other kinds never reads past hundreds of them a day.)
    pub const MESSAGE: &str = "message";
    /// The `act_key` of every one of those, so that they are listed and counted by it alone.
    pub const AGENTS_MESSAGES: &str = "agents:";
    /// The `act_key` of a person's message to an agent ([`PEOPLE`]).
    pub const PERSONS_MESSAGE: &str = "message:";
    /// Before the name of the person answered, the `act_key` of an agent's reply ([`PEOPLE`]).
    pub const REPLY_TO: &str = "reply:";
}

/// Whether event `kind` with `payload` says a message sent to an agent, one with a conversation
/// to show: not a press on a pin, nor a reminder (`oa send --pin`).
pub fn says_message(kind: crate::EventKind, payload: &serde_json::Value) -> bool {
    use crate::EventKind as K;
    matches!(kind, K::PeerMessage | K::RelayedMessage) && !press_or_reminder(payload) && payload.get("msg_id").and_then(|v| v.as_str()).is_some_and(|id| !id.is_empty())
}

fn press_or_reminder(payload: &serde_json::Value) -> bool {
    payload.get("pin").is_some() || payload.get("reminder").is_some()
}

/// What event `kind` of `handle` with `payload` is to a tree's Activity, and what it is
/// about; none where it is nothing to it (a clean exit, a job that succeeded).
pub fn activity_of(kind: crate::EventKind, handle: Option<&str>, payload: &serde_json::Value) -> Option<(&'static str, String)> {
    use crate::EventKind as K;
    let text = |key: &str| payload.get(key).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_owned);
    match kind {
        K::FileSent => Some((act::FILE, text("item_id")?)),
        K::PinAdded | K::PinRemoved | K::PinSourceSet | K::PinSourceOff => Some((act::PIN, text("name")?)),
        K::PinChanged => Some((act::PIN_CHANGED, text("name")?)),
        K::DecisionAsked => Some((act::WANTS, text("entry_id")?)),
        K::PinAsked => Some((act::WANTS, format!("pin-ask:{}", text("ask_id")?))),
        K::ApprovalNeeded | K::QuestionNeeded => match text("kind")?.as_str() {
            "waiting_approval" => Some((act::WANTS, text("approval_id")?)),
            "waiting_question" | "queued_question" => Some((act::WANTS, text("question_id")?)),
            _ => None,
        },
        K::AgentExited => {
            let handle = handle?.to_owned();
            // (Lost as the daemon restarted: an agent stopped not of its own will. A clean end,
            // or one a person or a stop made (130 Ctrl-C, 143 SIGTERM), is no failure; nor a
            // terminal's end, a person's own shell.)
            if payload.get("terminal").and_then(|v| v.as_bool()) == Some(true) {
                return None;
            }
            if payload.get("reconciled_on_startup").and_then(|v| v.as_bool()) == Some(true) {
                return Some((act::AGENT, handle));
            }
            let code = payload.get("code").and_then(|v| v.as_i64())?;
            (!matches!(code, 0 | 130 | 143)).then_some((act::AGENT, handle))
        }
        // (Out of quota once: its harness's menu at the limit gone, or come again, while it
        // stays out of quota (`still`) is no second item.)
        K::StateChanged | K::DrainRequested if payload["account_step"].is_object() => {
            let key = handle.map_or_else(|| "account_step".into(), |h| format!("account_step:{h}"));
            Some((act::AGENT, key))
        }
        K::StateChanged => (text("kind").as_deref() == Some("quota_exhausted") && payload.get("still").and_then(|v| v.as_bool()) != Some(true))
            .then(|| handle.map(|h| (act::AGENT, h.to_owned())))
            .flatten(),
        // (A job's end is the person's news where it failed, or a person asked for it or ran
        // it again: one an agent asked for that passed is told to that agent alone. Quiet
        // (`--quiet`), only a failure is anyone's.)
        K::JobFinished => {
            let quiet = payload.get("quiet").and_then(|v| v.as_bool()) == Some(true);
            let persons = !quiet && (text("requested_by").is_some_and(|by| by.starts_with('@')) || text("rerun_by").is_some());
            (text("status").as_deref() == Some("failed") || persons).then(|| text("job_id").map(|id| (act::JOB, id))).flatten()
        }
        // (A job that may be waiting at its terminal for an answer: anyone's news, as a
        // failure is, once a spell. Writing again is none.)
        K::JobAsking => (payload.get("asking").and_then(|v| v.as_bool()) == Some(true)).then(|| text("job_id").map(|id| (act::JOB, id))).flatten(),
        K::AgentIdle => Some((act::IDLE, handle?.to_owned())),
        // (Its sockets gone for good: it runs on, and nothing of the daemon's reaches it till
        // a person starts it again. Its sockets made again, it is mended, and goes on: nothing.
        // A tree's notice of those cut off at once is theirs: each is its own item already.)
        K::CutOff => Some((act::AGENT, handle?.to_owned())),
        K::SocketsRemade | K::AgentsCutOff => None,
        // (What an agent's folder's settings, or the account's own Codex settings, bring,
        // told as it started (ARMADA-HOST-21): an item of its agent's, never one that wants
        // the person, keyed apart from its other items. Under `agent`, which lists already
        // reach: a list of its own would have every daemon make its index again.)
        K::FolderBringsChanged => Some((act::AGENT, format!("brings:{}", if text("whose").as_deref() == Some("account") { "account" } else { handle? }))),
        // (An agent's conversation to choose, a person's: the notice that marked it unsure,
        // not the one a tree's start passing over it said.)
        K::DaemonNotice if payload.get("conversation_to_choose").and_then(|v| v.as_bool()) == Some(true) && payload.get("passed_over").is_none() => {
            Some((act::WANTS, format!("conversation:{}", handle?)))
        }
        // (An agent with no lead holding kept messages behind an unknown screen: an item for
        // the person directing it. Agents with a lead keep this out of Activity.)
        K::DaemonNotice
            if payload.get("unknown_screen_hold").and_then(|v| v.as_bool()) == Some(true)
                && payload.get("no_lead").and_then(|v| v.as_bool()) == Some(true) =>
        {
            Some((act::AGENT, format!("unknown_screen:{}", handle?)))
        }
        // (A person's doing, where the daemon wrote it as one: `by_person` is only ever
        // written of a person's own request, never of an agent's or the daemon's.)
        K::PersonActed => Some((act::PEOPLE, text("about").or_else(|| handle.map(str::to_owned))?)),
        K::ApprovalResolved if text("by_person").is_some() => Some((act::PEOPLE, text("approval_id")?)),
        K::BoardUpdated if text("by_person").is_some() && payload.get("asks_decision").is_none() => Some((act::PEOPLE, text("entry_id")?)),
        K::AgentStarted if payload.get("terminal").and_then(|v| v.as_bool()) == Some(true) => None,
        // (A press on a pin that asked for the person answers its ask: `about` it.)
        K::PeerMessage if text("by_person").is_some() && text("about").is_some() => Some((act::PEOPLE, text("about")?)),
        K::PeerMessage if text("by_person").is_some() && !press_or_reminder(payload) => Some((act::PEOPLE, act::PERSONS_MESSAGE.to_owned())),
        K::PeerMessage | K::AgentStarted | K::DrainRequested if text("by_person").is_some() => Some((act::PEOPLE, handle?.to_owned())),
        // (An agent's reply to a person, under `people`, which lists already reach: a list of
        // its own would have every daemon make its index again.)
        K::MessageReplied => Some((act::PEOPLE, format!("{}{}", act::REPLY_TO, text("to_person")?))),
        K::PeerMessage | K::RelayedMessage if says_message(kind, payload) => Some((act::MESSAGE, act::AGENTS_MESSAGES.to_owned())),
        // (A person's choice of an agent's conversation: by the key of what asked them to.)
        K::DaemonNotice if text("by_person").is_some() && payload.get("conversation_changed").and_then(|v| v.as_bool()) == Some(true) => {
            Some((act::PEOPLE, format!("conversation:{}", handle?)))
        }
        // (Host piece sync: held, failed, or missing helper asks the person; a completed
        // upgrade is one quiet item naming every piece that moved.)
        K::DaemonNotice if payload["account_operation"].is_string() => Some((act::AGENT, "account_operation".into())),
        K::DaemonNotice if payload.get("account_hold").is_some() => Some((act::AGENT, "account_hold".into())),
        K::DaemonNotice if matches!(text("host_update").as_deref(), Some("held" | "failed" | "needs_helper")) => {
            let kind = text("host_update")?;
            let target = text("target").unwrap_or_default();
            Some((act::WANTS, format!("host_update:{kind}:{target}")))
        }
        K::DaemonNotice if text("host_update").as_deref() == Some("updated") => {
            let target = text("target").unwrap_or_default();
            Some((act::AGENT, format!("host_update:updated:{target}")))
        }
        K::DaemonNotice if text("codex_rate_limit_menu").is_some() => Some((act::AGENT, format!("codex_rate_limit_menu:{}", handle?))),
        K::DaemonNotice if text("codex_filter_handover").as_deref() == Some("handover") => {
            Some((act::AGENT, format!("codex_filter_handover:{}", handle?)))
        }
        K::DaemonNotice if matches!(text("codex_filter_handover").as_deref(), Some("stopped" | "failed")) => {
            Some((act::WANTS, format!("codex_filter_handover:{}", handle?)))
        }
        K::DaemonNotice if text("port_change").is_some() => Some((act::AGENT, text("port_change")?)),
        K::DaemonNotice if text("vault_signature").is_some() => Some((act::AGENT, text("vault_signature")?)),
        K::DaemonNotice if text("vault_share_expired").is_some() || text("vault_share_refused").is_some() => {
            Some((act::AGENT, text("vault_share_expired").or_else(|| text("vault_share_refused"))?))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    /// `when:today` and `when:yesterday` begin at the midnights of the asker's own days, also
    /// where the clocks changed since: each at the offset of its own time. (Fault: both were
    /// reckoned by the offset of now, so on a day the clocks change, and the day after, a
    /// search began an hour early or late.)
    #[test]
    fn today_and_yesterday_begin_by_the_clock_of_their_own_day() {
        // (A zone 8 hours behind UTC that goes to 7 behind at `on` and back at `back`, as
        // UTC times. Days are named by midnight as if it were UTC.)
        let begins = |text: &str, now: i64, zone: &dyn Fn(i64) -> i64| {
            let find = ActivityFind::parse(text, now, zone).unwrap();
            (find.since_ms, find.until_ms)
        };
        let day = 20_520 * DAY_MS;
        let changes = |at: i64, from: i64, to: i64| move |t: i64| if t < at { from * 3600 } else { to * 3600 };
        // (Clocks go from 02:00 to 03:00 on `day`: it has 23 hours.)
        let spring = changes(day + 10 * HOUR, -8, -7);
        let (starts, ends) = (day + 8 * HOUR, day + DAY_MS + 7 * HOUR);
        assert_eq!(begins("when:today", day + 20 * HOUR, &spring), (Some(starts), None), "the day the clocks go forward");
        assert_eq!(begins("when:yesterday", ends + 9 * HOUR, &spring), (Some(starts), Some(ends)), "the day after");
        // (From 02:00 to 01:00: 25 hours.)
        let autumn = changes(day + 9 * HOUR, -7, -8);
        let (starts, ends) = (day + 7 * HOUR, day + DAY_MS + 8 * HOUR);
        assert_eq!(begins("when:today", day + 20 * HOUR, &autumn), (Some(starts), None), "the day the clocks go back");
        assert_eq!(begins("when:yesterday", ends + 9 * HOUR, &autumn), (Some(starts), Some(ends)), "the day after");
        // (At midnight itself, forward to 01:00: the day begins at 01:00, the first moment it has.)
        let skipped = changes(day + 5 * HOUR, -5, -4);
        assert_eq!(begins("when:today", day + 20 * HOUR, &skipped).0, Some(day + 5 * HOUR), "a day with no midnight");
        assert_eq!(begins("when:yesterday", day + 20 * HOUR, &skipped), (Some(day - DAY_MS + 5 * HOUR), Some(day + 5 * HOUR)));
        // (From 01:00 back to midnight: the day has two, and begins at the first.)
        let twice = changes(day + 5 * HOUR, -4, -5);
        assert_eq!(begins("when:today", day + 20 * HOUR, &twice).0, Some(day + 4 * HOUR), "a day with two midnights");
        // (From midnight back to 23:00 of the day before: the day begins at the second midnight.)
        let again = changes(day + 4 * HOUR, -4, -5);
        assert_eq!(begins("when:today", day + 20 * HOUR, &again).0, Some(day + 5 * HOUR), "the evening before has an hour more");
        // (East of UTC, no change near.)
        assert_eq!(begins("when:today", day + 20 * HOUR, &|_| 9 * 3600).0, Some(day + 15 * HOUR), "nine hours ahead: tomorrow there already");
    }

    /// A host can be newer than the app. The app of v2027.01.01 knows `added` with no field,
    /// and one item it can't read costs it the whole list.
    #[test]
    fn an_earlier_app_reads_a_replaced_sign_in_as_an_added_account() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "step", rename_all = "snake_case")]
        enum Earlier {
            Added,
        }
        for replaced in [false, true] {
            let sent = serde_json::to_string(&AccountStep::Added { replaced }).unwrap();
            assert_eq!(serde_json::from_str::<Earlier>(&sent).unwrap(), Earlier::Added);
            assert_eq!(serde_json::from_str::<AccountStep>(&sent).unwrap(), AccountStep::Added { replaced });
        }
        assert_eq!(serde_json::from_str::<AccountStep>(r#"{"step":"added"}"#).unwrap(), AccountStep::Added { replaced: false });
    }
}
