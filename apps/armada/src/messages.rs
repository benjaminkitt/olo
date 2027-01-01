//! What people wrote to an agent and what it replied, over the message bar that writes to it:
//! a line with the newest, always there, and pressed, all of them in a well
//! ([`drawer::Drawer`]) over the bar.
//!
//! - The line is there under every agent that takes messages, so a reply never changes the
//!   terminal's size. Only what the person does sizes it: messages opened or closed, their
//!   divider let go.
//! - An agent's page, Status and Agent Pins each keep whether they are open and how tall, and
//!   show those of the agent their own bar writes to.
//! - Where the well doesn't fit under what the page shows (a terminal's
//!   [`TERMINAL_ROWS`], [`PAGE_KEEPS`] of Status or of the pins), open messages take its
//!   place. Where even the line doesn't, it isn't there, and how many replies are new stands
//!   at the agent's head.
//! - Which replies are new is the host's to say, for every app of the person's
//!   ([`RepliesNew`]). One is seen once its first line has been on screen, open, in the
//!   window in use.
//! - A reply being written (the bar's "Replying to b-api") is kept for that agent and that
//!   bar, and through a reload.

use std::collections::BTreeMap;

use olo_armada_proto::pin_board::ReceiptState;
use olo_armada_proto::replies::{AgentMessages, CONVERSATIONS_PAGE, RepliesNew, ThreadMessage};
use olo_kit::widgets::{Glyph, GlyphButton, Split, split_grip};

use super::*;
use crate::attachments::Attached;
use crate::message_row::{MessageFrom, MessageTo, Unsent};
use crate::pins::comments::{author_mark, count_disc, ink_over, receipt_mark, when_said};

mod drawer;
pub(crate) use drawer::Place;
use drawer::{Drawer, DrawerEvent, HEAD, HEAD_GAP, Shown};
mod thread;
pub(crate) use thread::{Thread, ThreadEvent};

/// The latch, and where the words after it are.
const LATCH: f32 = 9.0;
const LATCH_WORDS: f32 = 14.0;
/// The line, and the room over and under it.
const LINE: f32 = m::LABEL_ROW;
const AROUND: f32 = m::SPACING;
/// The open messages' divider: the room over their heading.
const GRIP: f32 = 14.0;
/// The least the well is tall.
const WELL_LEAST: f32 = 96.0;
/// What the messages leave of a terminal, in rows.
pub(crate) const TERMINAL_ROWS: u16 = 8;
/// And of Status and the pins, under the page's head.
pub(crate) const PAGE_KEEPS: f32 = 160.0;
/// The bar's row that says what it answers, and its room over the bar.
const CHIP: f32 = m::LABEL_ROW;
const CHIP_GAP: f32 = 4.0;
/// How many agents' messages the window holds.
const HELD: usize = 12;

/// One agent's messages, as the host said them last.
#[derive(Default)]
struct Held {
    /// The agent's id: another of its name since has none of these.
    agent_id: String,
    messages: Option<Rc<Vec<ThreadMessage>>>,
    more: bool,
    trouble: Option<String>,
    /// The connection they were asked over ([`ArmadaApp::connect_generation`]).
    asked: Option<u64>,
    under_way: bool,
    /// They have changed since they were asked for.
    stale: bool,
    /// The older ones couldn't be read.
    no_older: bool,
}

/// A page's own: an agent's, Status, Agent Pins.
struct Page {
    open: bool,
    split: Split,
    /// The person sized it. Until then it is three eighths of the room (`auto`).
    sized: bool,
    auto: f32,
    drawer: Option<Child<Drawer>>,
    /// Where it opens.
    place: Place,
    /// It has the keyboard as it opens.
    keyboard: bool,
    /// How tall what is under the page's head is, the bar with it, as laid out last.
    foot: Option<f32>,
    /// What was over its bar, laid out last.
    over: Over,
}

impl Page {
    fn new(saved: Option<&SavedPage>) -> Page {
        let height = saved.and_then(|s| s.height);
        Page {
            open: saved.is_some_and(|s| s.open),
            split: Split::new(height.unwrap_or(WELL_LEAST), WELL_LEAST).stays(),
            sized: height.is_some(),
            auto: WELL_LEAST,
            drawer: None,
            place: Place::New,
            keyboard: false,
            foot: None,
            over: Over::Bare,
        }
    }
}

/// The message a bar's words answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Answers {
    pub(crate) id: String,
    /// The agent it is with: another can have its name later.
    pub(crate) agent_id: String,
    pub(crate) handle: String,
    pub(crate) cli: CliKind,
    /// Who wrote it: whether an agent, and its name.
    agent: bool,
    name: String,
    /// Its first words.
    words: String,
}

/// Files being chosen, or files or text being read from the clipboard, for a draft.
#[derive(Default)]
struct Coming {
    /// How many panels and pastes haven't ended.
    under_way: usize,
    /// The words of the answer it was went meanwhile: that stays for what is coming alone.
    sent: bool,
}

/// Where events have their numbers from: a host, a project of it, and the connection to it
/// ([`ArmadaApp::connect_generation`]).
type NumbersOf = (String, String, u64);

/// Events told seen, and the last list of news asked for before the host had heard so.
struct Told {
    of: NumbersOf,
    seqs: Vec<u64>,
    heard: Option<u64>,
}

pub(crate) struct Messages {
    held: HashMap<String, Held>,
    /// By [`MessageFrom::index`].
    pages: [Page; 3],
    /// Each agent's new replies, of project `new_of` (a host and a tree).
    new: HashMap<String, Vec<u64>>,
    new_of: (String, String),
    told: Vec<Told>,
    /// What each bar's draft answers ([`draft_of`]).
    answers: BTreeMap<String, Answers>,
    /// And the files and text on their way to it ([`ArmadaApp::coming`]).
    coming: HashMap<String, Coming>,
    /// And the messages sent from it that weren't taken, the oldest first, where something else
    /// was begun in it since.
    unsent: BTreeMap<String, Vec<Unsent>>,
    /// All three bars share the status line. A receipt for an earlier send must leave
    /// the warning about a new recipient in place.
    pub(crate) recipient_notice: u64,
    /// How many replies are new to the person from the agent whose page has no room for the
    /// line: its head says it.
    at_head: usize,
    /// The agent's page has the line, or its messages open: who is typing is said there.
    says_typing: bool,
}

/// A page's messages, as they were left.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SavedPage {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    open: bool,
    /// None: never sized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    height: Option<f32>,
}

/// What a reload keeps.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Saved {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pages: BTreeMap<String, SavedPage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    answers: BTreeMap<String, Answers>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unsent: BTreeMap<String, Vec<Unsent>>,
}

impl Saved {
    pub(crate) fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.answers.is_empty() && self.unsent.is_empty()
    }
}

const PAGES: [(MessageFrom, &str); 3] = [(MessageFrom::Agent, "agent"), (MessageFrom::Status, "status"), (MessageFrom::Pins, "pins")];

impl SavedWindowState {
    pub(super) fn match_draft_hosts(&mut self, config: &ClientConfig) {
        let mut hosts = HashMap::new();
        for host in &config.hosts {
            if host.id.is_empty() || host.address.is_empty() || host.id.contains(['\n', '\u{1f}']) {
                continue;
            }
            let compatible = self.navigation.as_ref().is_none_or(|visits| visits.agrees_with_host(host, &config.user.handle));
            let destination = compatible.then(|| ArmadaApp::key_of_host(host));
            hosts.entry(host.id.as_str()).and_modify(|slot| *slot = None).or_insert(destination);
        }

        for (from, drafts) in [(MessageFrom::Agent, &mut self.message_drafts), (MessageFrom::Status, &mut self.status_drafts), (MessageFrom::Pins, &mut self.pins_drafts)] {
            let prefix = draft_of(from, "");
            let related = self.messages.answers.keys().chain(self.messages.unsent.keys()).filter_map(|k| k.strip_prefix(&prefix).map(str::to_owned));
            let keys: std::collections::BTreeSet<_> = drafts.keys().cloned().chain(related).collect();
            for old in keys {
                let Some((id, rest)) = old.split_once('\u{1f}') else { continue };
                let Some(Some(host)) = hosts.get(id) else { continue };
                let next = format!("{host}\u{1f}{rest}");
                let before = draft_of(from, &old);
                let after = draft_of(from, &next);
                // Move the text, the message it answers and every failed send
                // together. Keep all the old keys if any destination is in use.
                if drafts.contains_key(&next) || self.messages.answers.contains_key(&after) || self.messages.unsent.contains_key(&after)
                    || self.messages.unsent.get(&before).is_some_and(|pending| pending.iter().any(|p| p.message.key != old)) {
                    continue;
                }
                if let Some(text) = drafts.remove(&old) {
                    drafts.insert(next.clone(), text);
                }
                if let Some(answer) = self.messages.answers.remove(&before) {
                    self.messages.answers.insert(after.clone(), answer);
                }
                if let Some(mut pending) = self.messages.unsent.remove(&before) {
                    for unsent in &mut pending {
                        unsent.message.key.clone_from(&next);
                    }
                    self.messages.unsent.insert(after, pending);
                }
            }
        }
    }
}

impl Messages {
    pub(crate) fn new(saved: Option<&Saved>) -> Messages {
        Messages {
            held: HashMap::new(),
            pages: PAGES.map(|(_, name)| Page::new(saved.and_then(|s| s.pages.get(name)))),
            new: HashMap::new(),
            new_of: Default::default(),
            told: Vec::new(),
            answers: saved.map(|s| s.answers.clone()).unwrap_or_default(),
            coming: HashMap::new(),
            unsent: saved.map(|s| s.unsent.clone()).unwrap_or_default(),
            recipient_notice: 0,
            at_head: 0,
            says_typing: false,
        }
    }

    pub(crate) fn saved(&self) -> Saved {
        let page = |p: &Page| SavedPage { open: p.open, height: p.sized.then(|| p.split.height()) };
        let pages = PAGES.iter().map(|(from, name)| ((*name).to_owned(), page(&self.pages[from.index()]))).filter(|(_, p)| p.open || p.height.is_some()).collect();
        let mut unsent = self.unsent.clone();
        unsent.retain(|_, kept| {
            kept.retain(Unsent::outlives_reload);
            !kept.is_empty()
        });
        Saved { pages, answers: self.answers.clone(), unsent }
    }

    /// Every page's open as the app starts (`--open messages`).
    pub(crate) fn start_open(&mut self) {
        self.pages.iter_mut().for_each(|p| p.open = true);
    }

    fn page(&mut self, from: MessageFrom) -> &mut Page {
        &mut self.pages[from.index()]
    }

    /// The agents of `gone` (ids) have left: their messages go.
    pub(crate) fn agents_left(&mut self, gone: &[Option<&str>]) {
        self.held.retain(|_, held| !gone.contains(&Some(held.agent_id.as_str())));
    }
}

/// What is over a page's message bar, by the room there is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Over {
    /// Nothing: nobody to write to, a host with no replies, or no room for the line.
    Bare,
    Line,
    /// The messages, their well this tall, under what the page shows.
    Under(f32),
    /// The messages, in the place of what the page shows.
    Instead,
}

impl Over {
    /// How much of the room between the page's head and the bar it takes. (Instead of what
    /// the page shows, all of it.)
    pub(crate) fn height(self) -> f32 {
        match self {
            Over::Bare | Over::Instead => 0.0,
            Over::Line => LINE + 2.0 * AROUND,
            Over::Under(well) => GRIP + HEAD + HEAD_GAP + well + AROUND,
        }
    }
}

#[derive(Clone)]
pub(crate) enum MessagesMsg {
    /// The line or the latch of a page pressed, or its command.
    Toggle(MessageFrom),
    /// The divider moved, or was let go.
    Sized(MessageFrom),
    /// The messages of an agent as they were asked for.
    Came(Asked, Result<AgentMessages, String>),
    /// Whether the host heard that these replies of its were seen.
    Told(NumbersOf, Vec<u64>, bool),
    /// What a bar answers let go.
    LetGo(MessageFrom),
}

/// Whose messages were asked for, by the agent's key and its id, over which connection, and
/// before which conversation (none: the newest).
#[derive(Clone)]
pub(crate) struct Asked {
    key: String,
    agent_id: String,
    generation: u64,
    before: Option<String>,
}

/// What the line shows.
#[derive(Clone, Hash)]
struct Line {
    /// Who wrote it: whether an agent, and its name.
    by: Option<(bool, String)>,
    words: String,
    /// How many replies are new.
    new: usize,
    /// Who is typing, or why the person's message waits.
    end: Option<(End, String)>,
    when: String,
    value: String,
    open: bool,
}

/// What the line says before its count and its time, with the mark it has.
#[derive(Clone, Hash, PartialEq)]
pub(crate) enum End {
    /// The handle and the name of the person typing, the first of several.
    Typing(String, String),
    Stands(u8),
}

/// How a message stands, by [`End::Stands`]'s number.
fn stands(n: u8) -> ReceiptState {
    [ReceiptState::Waiting, ReceiptState::Kept, ReceiptState::NotDelivered][usize::from(n).min(2)]
}

/// The line, `width` across.
fn line_control(line: Line, width: f32) -> olo_kit::widgets::Control {
    let (name, value, open, look) = (line.words.clone(), line.value.clone(), line.open, line.clone());
    olo_kit::widgets::control("messages line", width, LINE, move |g, b, state| {
        let p = theme::palette();
        let ground = p.panel_background;
        let (ink, quiet, y) = (style::c(p.panel_text), style::secondary_text(&p), b.center().y);
        let small = style::ui_font(FontWeight::NORMAL);
        style::latch(g, Bounds::new(b.origin, size(px(LATCH), b.size.height)), line.open, if state.hovered || state.pressed { ink } else { quiet });
        let baseline = style::baseline_at(g, y, style::PLAIN_SIZE);
        let mut left = b.left() + px(LATCH_WORDS);
        if let Some((agent, by)) = &line.by {
            author_mark(g, point(left, y), *agent, by, by, ground);
            left += px(olo_kit::person::MARK_ROW + m::MARK_GAP);
        }
        // (From the right: the time, how many are new, who is typing or why it waits. The
        // words give way to them, to a third of the line. Then those go, the last first.)
        let mut right = b.right();
        let least = px((f32::from(b.size.width) / 3.0).min(120.0));
        let fits = |right: Pixels, w: f32| right - px(w) - left >= least;
        let when_w = f32::from(style::text_width(SharedString::from(line.when.clone()), style::SMALL_SIZE, small.clone())).ceil();
        if !line.when.is_empty() && fits(right, when_w) {
            style::label_on_baseline(g, right, baseline, style::Align::Right, line.when.clone(), style::SMALL_SIZE, small.clone(), quiet);
            right -= px(when_w + m::MARK_GAP);
        }
        if line.new > 0 {
            let (figure, fill) = (style::thousands(line.new), crate::badges::slate());
            let w = style::count_width(&figure);
            style::count(g, right - px(w), y, &figure, style::c(fill), style::c(ink_over(fill)), (b.top(), b.bottom()));
            right -= px(w + m::MARK_GAP);
        }
        if let Some(end) = &line.end
            && let Some(at) = draw_end(g, end, b, right, right - left - least, ground)
        {
            right = at - px(m::MARK_GAP);
        }
        let Some((_, by)) = &line.by else {
            let words = style::label_on_baseline_fit(g, left, baseline, style::Align::Left, line.words.clone(), style::PLAIN_SIZE, small, quiet, right - left);
            focus_line(g, words, state.focused, &p);
            return;
        };
        let room = right - left;
        let by_font = style::ui_font(FontWeight::BOLD);
        let by_w = style::text_width(SharedString::from(by.clone()), style::PLAIN_SIZE, by_font.clone()).min(room);
        let named = style::label_on_baseline_fit(g, left, baseline, style::Align::Left, by.clone(), style::PLAIN_SIZE, by_font, ink, by_w);
        left = named.right() + px(m::MARK_GAP);
        if right - left >= px(24.0) {
            let font = style::ui_font(if line.new > 0 { FontWeight::BOLD } else { FontWeight::NORMAL });
            let words = style::label_on_baseline_fit(g, left, baseline, style::Align::Left, line.words.clone(), style::PLAIN_SIZE, font, ink, right - left);
            focus_line(g, Bounds::from_corners(named.origin, words.bottom_right()), state.focused, &p);
        } else {
            focus_line(g, named, state.focused, &p);
        }
    })
    .look(look)
    .focusable()
    .agent_value("Button", name, value)
    .agent_checked(open)
}

/// `end` in row `b`, ending at `right` with `room` before it: its mark, then its words, or the
/// mark alone where both don't fit. Where the mark begins; none where even that has no room.
fn draw_end(g: &mut Painter, (end, said): &(End, String), b: Bounds<Pixels>, right: Pixels, room: Pixels, ground: olo_theme::Rgba) -> Option<Pixels> {
    let p = theme::palette();
    let (y, quiet, small) = (b.center().y, style::secondary_text(&p), style::ui_font(FontWeight::NORMAL));
    let mark = if matches!(end, End::Typing(..)) { olo_kit::person::MARK_ROW } else { 9.0 };
    let said_w = f32::from(style::text_width(SharedString::from(said.clone()), style::SMALL_SIZE, small.clone())).ceil();
    let whole = px(mark + m::MARK_GAP + said_w) <= room;
    if !whole && px(mark) > room {
        return None;
    }
    let mut at = right - px(mark);
    if whole {
        let baseline = style::baseline_at(g, y, style::PLAIN_SIZE);
        style::label_on_baseline(g, right, baseline, style::Align::Right, said.clone(), style::SMALL_SIZE, small, quiet);
        at -= px(said_w + m::MARK_GAP);
    } else {
        g.note_cut(said.clone().into(), Bounds::new(point(at, b.top()), size(px(mark), b.size.height)));
    }
    match end {
        End::Typing(handle, name) => author_mark(g, point(at, y), false, handle, name, ground),
        End::Stands(n) => receipt_mark(g, point(at + px(mark / 2.0), y), stands(*n), quiet, style::c(olo_theme::readable(p.failure, ground, 4.5))),
    }
    Some(at)
}

/// Who of `typing` the line, and the open messages' heading, say is typing.
fn typing_end(typing: &[(olo_kit::person::Someone, olo_armada_proto::presence::TypingInto)]) -> Option<(End, String)> {
    let said = people::typing_said(typing)?;
    let (first, _) = typing.first()?;
    Some((End::Typing(first.handle.to_string(), first.name.to_string()), said))
}

fn focus_line(g: &mut Painter, words: Bounds<Pixels>, focused: bool, p: &olo_theme::Palette) {
    if focused {
        style::hline(g, words.left(), words.right(), words.bottom() - px(1.0), style::c(p.keyboard_navigation));
    }
}

impl ArmadaApp {
    /// Whether this host's agents reply to messages.
    pub(crate) fn replies_kept(&self) -> bool {
        self.conn.is_some() && self.status.as_ref().is_some_and(|s| s.replies)
    }

    /// Whose messages bar `from` shows, where that agent's are kept: whom it writes to.
    fn messages_to(&self, from: MessageFrom) -> Option<MessageTo> {
        self.message_row(from).with.clone().filter(|to| self.replies_kept() && to.cli != CliKind::Command)
    }

    /// The bar's messages can be shown: what the View menu offers.
    pub(crate) fn messages_here(&self) -> Option<MessageFrom> {
        self.visible_bar().filter(|from| self.messages_to(*from).is_some())
    }

    /// Whom the bar in front writes to, where its line shows their messages.
    pub(crate) fn messages_with(&self) -> Option<MessageTo> {
        self.messages_here().and_then(|from| self.messages_to(from))
    }

    pub(crate) fn messages_open(&self, from: MessageFrom) -> bool {
        self.messages.pages[from.index()].open
    }

    /// The replies of agent `handle` of the project shown that are new to the person, by
    /// their events.
    pub(crate) fn replies_new(&self, tree: &str, handle: &str) -> Vec<u64> {
        let here = self.messages.new_of.0 == self.host_key() && self.messages.new_of.1 == tree;
        let mut new: Vec<u64> = if here { self.messages.new.get(handle).cloned().unwrap_or_default() } else { Vec::new() };
        // (One that came with the messages before the list of news had it.)
        let key = self.message_key(tree, handle);
        if let Some(messages) = self.messages.held.get(&key).and_then(|h| h.messages.as_ref()) {
            let newest = if here { self.activity.newest } else { u64::MAX };
            new.extend(messages.iter().filter(|m| m.new).filter_map(|m| m.seq).filter(|seq| *seq > newest));
        }
        if !new.is_empty() && !self.messages.told.is_empty() {
            let of = self.numbers_of(tree);
            new.retain(|seq| !self.messages.told.iter().any(|t| t.of == of && t.seqs.contains(seq)));
        }
        new
    }

    fn numbers_of(&self, tree: &str) -> NumbersOf {
        (self.host_key(), tree.to_owned(), self.connect_generation)
    }

    /// The agents listed are all the project has: its list has been read.
    pub(crate) fn agents_read(&self) -> bool {
        self.conn.is_some() && !self.reading_project && self.project_unread.is_none()
    }

    /// The list of agents changed: the messages of one whose name another has now go, and the
    /// answer to one that has left where nothing is written with it. (With words or files it
    /// stays, or while files are on their way to it: they were for that one alone.)
    pub(crate) fn messages_follow_agents(&mut self, cx: &Cx<Self>) {
        if !self.messages.held.is_empty() {
            let now: HashMap<String, &str> = self.agents.iter().map(|a| (self.message_key(&a.tree_id, &a.handle), a.agent_id.as_str())).collect();
            self.messages.held.retain(|key, held| now.get(key).is_none_or(|now| *now == held.agent_id));
        }
        if self.messages.answers.is_empty() || !self.agents_read() {
            return;
        }
        let here = self.message_key(self.active_tree.as_deref().unwrap_or_default(), "");
        let mut gone = Vec::new();
        for (draft, answers) in &self.messages.answers {
            let Some((from, key)) = PAGES.iter().find_map(|(from, _)| Some((*from, draft.strip_prefix(&draft_of(*from, ""))?))) else { continue };
            let left = !self.agents.iter().any(|a| a.agent_id == answers.agent_id);
            if left && key.starts_with(&here) && !self.messages.coming.contains_key(draft) && !self.draft_written(from, key, cx) {
                gone.push(draft.clone());
            }
        }
        self.messages.answers.retain(|draft, _| !gone.contains(draft));
    }

    /// The replies the person hasn't seen, as the host's list says now.
    pub(crate) fn replies_came(&mut self, new: Vec<RepliesNew>, cx: &mut Cx<Self>) {
        let list = self.activity.asks;
        self.messages.told.retain(|t| t.heard.is_none_or(|last| list <= last));
        let of = (self.host_key(), self.activity.tree_id.clone().unwrap_or_default());
        let new: HashMap<String, Vec<u64>> = new.into_iter().map(|r| (r.handle, r.seqs)).collect();
        if (&self.messages.new, &self.messages.new_of) != (&new, &of) {
            (self.messages.new, self.messages.new_of) = (new, of);
            cx.invalidate();
        }
    }

    /// What people wrote to an agent, or what it replied, changed: read again where they are
    /// shown, and as they are next.
    pub(crate) fn messages_changed(&mut self, tree: &str, handle: &str, cx: &mut Cx<Self>) {
        let key = self.message_key(tree, handle);
        if let Some(held) = self.messages.held.get_mut(&key) {
            held.stale = true;
        }
        // (Activity's preview says where a message stands too.)
        self.activity.preview.forget_threads();
        cx.invalidate();
    }

    /// The messages of `to` asked for: the newest, as far back as those read before, or those
    /// before conversation `before`.
    fn messages_ask(&mut self, to: &MessageTo, before: Option<String>, cx: &mut Cx<Self>) {
        let Some(conn) = self.conn.clone() else { return };
        let (key, generation) = (to.key(), self.connect_generation);
        if self.messages.held.len() >= HELD && !self.messages.held.contains_key(&key) {
            let shown: Vec<String> = PAGES.iter().filter_map(|(from, _)| Some(self.message_row(*from).with.as_ref()?.key())).collect();
            self.messages.held.retain(|key, held| held.under_way || shown.contains(key));
        }
        let held = self.messages.held.entry(key.clone()).or_default();
        if held.agent_id != to.agent_id {
            *held = Held { agent_id: to.agent_id.clone(), ..Default::default() };
        }
        if held.under_way {
            return;
        }
        held.under_way = true;
        let had = held.messages.as_ref().filter(|_| before.is_none()).map_or(&[][..], |m| m.as_slice());
        let (oldest, conversations) = (had.first().map(|m| m.thread.clone()), had.chunk_by(|a, b| a.thread == b.thread).count());
        if before.is_none() {
            (held.asked, held.stale, held.no_older) = (Some(generation), false, false);
        }
        let (tree_id, handle, limit) = (to.tree_id.clone(), to.handle.clone(), CONVERSATIONS_PAGE.max(conversations as u32));
        let asked = Asked { key, agent_id: to.agent_id.clone(), generation, before: before.clone() };
        cx.work(
            move || {
                let read = |before: Option<String>| {
                    let reply = conn.call_reply(Request::AgentMessages { tree_id: tree_id.clone(), handle: handle.clone(), before: before.clone(), limit })?;
                    match reply.data {
                        Some(ResponseData::AgentMessages(mut page)) if reply.ok => {
                            // (Nothing older came: there is no more, or it would be asked for again
                            // and again.)
                            page.more &= before.is_none_or(|before| page.messages.first().is_some_and(|m| m.thread < before));
                            Ok(page)
                        }
                        _ if !reply.ok => Err(olo_kit_base::words::of_said(reply.error.as_deref().unwrap_or(olo_kit::en!("daemon error"))).to_string()),
                        _ => Err(olo_kit::tr!("The host’s answer wasn’t understood.").to_owned()),
                    }
                };
                let mut page = read(before)?;
                // (A page has as much as fits one answer: page after page, till all there was
                // is read again. They come at once, so nothing in view goes in between.)
                while let Some(oldest) = &oldest
                    && page.more
                    && let Some(first) = page.messages.first().map(|m| m.thread.clone()).filter(|first| first > oldest)
                {
                    let older = read(Some(first))?;
                    page.more = older.more;
                    page.messages.splice(0..0, older.messages);
                }
                Ok(page)
            },
            move |answer| Msg::Messages(MessagesMsg::Came(asked, answer)),
        );
    }

    /// Asked for where they are shown and never were, or have changed since.
    fn messages_read(&mut self, to: &MessageTo, cx: &mut Cx<Self>) {
        let generation = self.connect_generation;
        if self.messages.held.get(&to.key()).is_none_or(|h| h.agent_id != to.agent_id || h.asked != Some(generation) || h.stale) {
            self.messages_ask(to, None, cx);
        }
    }

    pub(crate) fn messages_msg(&mut self, message: MessagesMsg, cx: &mut Cx<Self>) {
        match message {
            MessagesMsg::Toggle(from) => {
                let open = !self.messages_open(from);
                self.show_messages(from, open.then_some(Place::New), false, cx);
            }
            MessagesMsg::Sized(from) => {
                let page = self.messages.page(from);
                // (A double click on the divider puts them away.)
                if page.split.collapsed() {
                    page.split.toggle();
                    self.show_messages(from, None, false, cx);
                    return;
                }
                page.sized |= page.split.height() != page.auto;
                // (Let go: the terminal is made the size it shows at, once.)
                if from == MessageFrom::Agent && !page.split.dragging() {
                    self.terminal.update(cx, |t, cx| t.divider_let_go(cx));
                }
                cx.invalidate();
            }
            MessagesMsg::Came(Asked { key, agent_id, generation, before }, answer) => {
                // (Asked for before another agent had its name.)
                let Some(held) = self.messages.held.get_mut(&key).filter(|h| h.agent_id == agent_id) else { return };
                held.under_way = false;
                cx.invalidate();
                if generation != self.connect_generation {
                    return;
                }
                let page = match answer {
                    Ok(page) => page,
                    Err(_) if before.is_some() => {
                        held.no_older = true;
                        return;
                    }
                    Err(why) => {
                        held.trouble = Some(why);
                        return;
                    }
                };
                held.trouble = None;
                held.more = page.more;
                let had = held.messages.take().unwrap_or_default();
                let mut all = page.messages;
                if before.is_some() {
                    all.retain(|m| !had.iter().any(|h| h.id == m.id));
                    all.extend(had.iter().cloned());
                }
                held.messages = Some(if all == *had { had } else { Rc::new(all) });
            }
            MessagesMsg::Told(of, seqs, heard) => {
                let Some(at) = self.messages.told.iter().position(|t| t.of == of && t.seqs == seqs) else { return };
                // (Of another host, or a connection before this one: nothing here has its numbers.)
                let heard = heard && (&of.0, of.2) == (&self.host_key(), self.connect_generation);
                if heard && self.activity.asking {
                    self.messages.told[at].heard = Some(self.activity.asks);
                    self.activity_seen_there(cx);
                    return;
                }
                self.messages.told.remove(at);
                if heard {
                    // (The list there is now may be from before: they are off it.)
                    for new in self.messages.new.values_mut() {
                        new.retain(|seq| !seqs.contains(seq));
                    }
                    for held in self.messages.held.values_mut() {
                        if let Some(messages) = &mut held.messages
                            && messages.iter().any(|m| m.new && m.seq.is_some_and(|seq| seqs.contains(&seq)))
                        {
                            Rc::make_mut(messages).iter_mut().filter(|m| m.seq.is_some_and(|seq| seqs.contains(&seq))).for_each(|m| m.new = false);
                        }
                    }
                    self.activity_seen_there(cx);
                }
                cx.invalidate();
            }
            MessagesMsg::LetGo(from) => {
                self.let_answer_go(from, cx);
            }
        }
    }

    /// Page `from`'s messages opened, at `place`, or closed (none). `keyboard`: it goes to
    /// them. (Pressed open, it stays in the message bar where it was there.)
    pub(crate) fn show_messages(&mut self, from: MessageFrom, place: Option<Place>, keyboard: bool, cx: &mut Cx<Self>) {
        let writing = self.message_row(from).field.is_focused(cx);
        // (Whose they are as they are next drawn: an agent just chosen isn't named by its bar yet.)
        let whose = match from {
            MessageFrom::Agent => self.draft_key(from),
            _ => self.message_row(from).with.as_ref().map(MessageTo::key),
        };
        let page = self.messages.page(from);
        let Some(place) = place else {
            let had = page.drawer.take().is_some_and(|d| d.is_focused(cx));
            page.open = false;
            if had {
                self.message_row(from).field.focus(cx);
            }
            cx.invalidate();
            return;
        };
        page.open = true;
        page.keyboard = keyboard || !writing;
        match &page.drawer {
            Some(drawer) if whose.is_none_or(|key| drawer.read(cx).shows(&key)) => {
                let to_it = std::mem::take(&mut page.keyboard) && keyboard;
                drawer.update(cx, move |d, cx| {
                    d.go(place, cx);
                    if to_it {
                        d.takes_keyboard(cx);
                    }
                });
            }
            // (Another agent's are in it, or it isn't there: brought there with this one's.)
            _ => page.place = place,
        }
        cx.invalidate();
    }

    /// View ▸ Next New Reply: the oldest the person hasn't seen, chosen in the messages of
    /// the page in front.
    pub(crate) fn next_new_reply(&mut self, cx: &mut Cx<Self>) {
        let Some(from) = self.messages_here() else { return };
        let Some(to) = self.messages_to(from) else { return };
        let new = self.replies_new(&to.tree_id, &to.handle);
        let oldest =
            self.messages.held.get(&to.key()).and_then(|h| h.messages.as_ref()).and_then(|messages| messages.iter().find(|m| m.seq.is_some_and(|seq| new.contains(&seq)))).map(|m| m.id.clone());
        self.show_messages(from, Some(oldest.map_or(Place::New, Place::Message)), true, cx);
    }

    /// Agent `handle`'s page shown, its messages open at `message`: a note pressed, a line of
    /// Activity's or Status's.
    pub(crate) fn show_message(&mut self, handle: String, message: String, cx: &mut Cx<Self>) {
        self.choose_agent(handle);
        self.message(Msg::SelectTab(MainTab::Agent.index()), cx);
        self.show_messages(MessageFrom::Agent, Some(Place::Message(message)), true, cx);
    }

    /// The window is the one in use, or no longer.
    pub(crate) fn messages_window_active(&mut self, active: bool, cx: &mut Cx<Self>) {
        for page in &self.messages.pages {
            if let Some(drawer) = &page.drawer {
                drawer.update(cx, |d, cx| d.window_active(active, cx));
            }
        }
    }

    /// The words of the message chosen in the well that has the keyboard.
    pub(crate) fn message_to_copy(&self, cx: &Cx<Self>) -> Option<String> {
        self.messages.pages.iter().find_map(|page| page.drawer.as_ref()?.read(cx).copies(cx))
    }

    fn drawer_event(&mut self, from: MessageFrom, event: DrawerEvent, cx: &mut Cx<Self>) {
        let Some(to) = self.messages_to(from) else { return };
        match event {
            DrawerEvent::Close => self.show_messages(from, None, false, cx),
            DrawerEvent::Leave => self.message_row(from).field.focus(cx),
            DrawerEvent::Again => self.messages_ask(&to, None, cx),
            DrawerEvent::Older => {
                let before = self.messages.held.get(&to.key()).filter(|h| h.more && !h.no_older).and_then(|h| Some(h.messages.as_ref()?.first()?.thread.clone()));
                if before.is_some() {
                    self.messages_ask(&to, before, cx);
                }
            }
            DrawerEvent::Activity(seq) => self.activity_messages(seq, cx),
            DrawerEvent::Reply(id) => {
                let Some(message) = self.messages.held.get(&to.key()).and_then(|h| h.messages.as_ref()?.iter().find(|m| m.id == id)) else { return };
                // (Last words stand in for a reply: the message they stand under is answered.)
                let id = message.reply_to.clone().filter(|_| message.last_words).unwrap_or(id);
                let words = crate::message_words::first_words(&message.text);
                let answers = Answers { id, agent_id: to.agent_id, handle: to.handle, cli: to.cli, agent: !message.from.is_person(), name: message.from.name().to_owned(), words };
                let Some(key) = self.message_row(from).holds().map(str::to_owned) else { return };
                self.answers_put(from, &key, answers);
                self.message_row(from).field.focus(cx);
                cx.invalidate();
            }
            DrawerEvent::Seen(seqs) => {
                let Some(conn) = self.conn.clone() else { return };
                let Some(under_way) = crate::activity_marks::UnderWay::begin() else { return };
                let tree = to.tree_id;
                let of = self.numbers_of(&tree);
                self.messages.told.push(Told { of: of.clone(), seqs: seqs.clone(), heard: None });
                self.replies_seen(&tree, &to.handle);
                self.activity_replies_seen(&seqs);
                cx.work(
                    move || crate::activity_marks::looked(conn, &tree, seqs.clone(), Vec::new(), under_way).is_ok().then_some(seqs.clone()).ok_or(seqs),
                    move |heard| {
                        let ok = heard.is_ok();
                        Msg::Messages(MessagesMsg::Told(of, heard.unwrap_or_else(|seqs| seqs), ok))
                    },
                );
            }
        }
        cx.invalidate();
    }

    /// What is over bar `from`, in a page with `room` points between its head and that bar
    /// (as tall as a line), `keep` of them at least for what the page shows. (The bar built
    /// first: it says whom it writes to.)
    pub(crate) fn messages_over(&mut self, from: MessageFrom, room: f32, keep: f32) -> Over {
        let over = self.messages_fit(from, room, keep);
        self.messages.page(from).over = over;
        over
    }

    /// Whether the messages have the place of what page `from` shows.
    pub(crate) fn messages_instead(&self, from: MessageFrom) -> bool {
        self.messages.pages[from.index()].over == Over::Instead
    }

    fn messages_fit(&mut self, from: MessageFrom, room: f32, keep: f32) -> Over {
        if self.messages_to(from).is_none() {
            return Over::Bare;
        }
        let page = self.messages.page(from);
        if !page.open {
            return if room - Over::Line.height() >= keep { Over::Line } else { Over::Bare };
        }
        if !page.sized && !page.split.dragging() {
            page.split.set_height((room * 3.0 / 8.0).round());
            page.auto = page.split.height();
        }
        let well = page.split.shown(room - Over::Under(0.0).height(), keep);
        if page.split.gave_way() { Over::Instead } else { Over::Under(well) }
    }

    /// What the agent's head says for the line, where its page hasn't room for one.
    pub(crate) fn messages_said_at_head(&mut self, over: Over) {
        let to = self.messages_to(MessageFrom::Agent);
        self.messages.says_typing = to.is_some() && over != Over::Bare;
        self.messages.at_head = to.filter(|_| over == Over::Bare).map_or(0, |to| self.replies_new(&to.tree_id, &to.handle).len());
    }

    /// Whether the page's line, or its open messages, say who is typing to the agent.
    pub(crate) fn messages_say_typing(&self) -> bool {
        self.messages.says_typing
    }

    /// How much taller the messages of page `from` are than as their divider was pressed.
    pub(crate) fn messages_dragged(&self, from: MessageFrom, over: Over) -> f32 {
        match (over, self.messages.pages[from.index()].split.dragged_from()) {
            (Over::Under(well), Some(was)) => well - was,
            _ => 0.0,
        }
    }

    /// How tall what is under the page's head was laid out last, `or` before it has been.
    pub(crate) fn messages_foot(&self, from: MessageFrom, or: f32) -> f32 {
        self.messages.pages[from.index()].foot.unwrap_or(or)
    }

    /// Laid out `height` tall.
    pub(crate) fn messages_foot_is(&mut self, from: MessageFrom, height: f32, cx: &mut Cx<Self>) {
        if self.messages.page(from).foot != Some(height) {
            self.messages.page(from).foot = Some(height);
            cx.invalidate();
        }
    }

    /// Bar `from` with what is over it, `width` across, `gap` under what the page shows where
    /// that is nothing.
    pub(crate) fn messages_and_bar(&mut self, from: MessageFrom, over: Over, bar: Element, gap: f32, width: f32, cx: &mut Cx<Self>) -> Element {
        let to = self.messages_to(from);
        if let Some(to) = &to {
            self.messages_read(to, cx);
        }
        let col = div().flex().flex_col().w_full();
        let Some(to) = to.filter(|_| over != Over::Bare) else { return col.flex_shrink_0().pt(px(gap)).child(bar).into_element() };
        if over == Over::Line {
            let line = line_control(self.message_line(&to), width).on_click(cx.msg(Msg::Messages(MessagesMsg::Toggle(from)))).into_element().keeps_focus();
            return col.flex_shrink_0().pt(px(AROUND)).child(line).child(div().pt(px(AROUND)).child(bar)).into_element();
        }
        let drawer = self.drawer(from, &to, width, cx);
        let bar = div().flex_shrink_0().pt(px(AROUND)).child(bar);
        let Over::Under(well) = over else {
            return col.flex_1().min_h_0().child(div().flex_1().min_h_0().w_full().child(drawer)).child(bar).into_element();
        };
        let grip = split_grip(&self.messages.pages[from.index()].split, "Messages", cx.msg(Msg::Messages(MessagesMsg::Sized(from))));
        col.flex_shrink_0().child(div().w_full().h(px(GRIP)).child(grip)).child(div().w_full().h(px(HEAD + HEAD_GAP + well)).child(drawer)).child(bar).into_element()
    }

    /// The open messages of `to` on page `from`.
    fn drawer(&mut self, from: MessageFrom, to: &MessageTo, width: f32, cx: &mut Cx<Self>) -> Element {
        let new = self.replies_new(&to.tree_id, &to.handle);
        let here = self.agents.iter().any(|a| a.tree_id == to.tree_id && a.handle == to.handle);
        let held = self.messages.held.get(&to.key());
        let shown = Shown {
            key: to.key(),
            handle: to.handle.clone(),
            messages: held.and_then(|h| h.messages.clone()),
            more: held.is_some_and(|h| h.more && !h.no_older),
            reading: held.is_none_or(|h| h.under_way),
            trouble: held.and_then(|h| h.trouble.clone()),
            new,
            here,
            typing: typing_end(self.people.typing(&to.tree_id, &to.handle)),
            width,
        };
        let active = cx.is_window_active();
        let page = &mut self.messages.pages[from.index()];
        let drawer = match &page.drawer {
            Some(drawer) if drawer.read(cx).shows(&shown.key) => {
                drawer.update(cx, |d, cx| d.set(shown, cx));
                drawer
            }
            had => {
                if had.is_none() {
                    let drawer = cx.new_view(|_| Drawer::new());
                    cx.subscribe(&drawer, move |app: &mut ArmadaApp, event: &DrawerEvent, cx| app.drawer_event(from, event.clone(), cx));
                    page.drawer = Some(drawer);
                }
                let (place, keyboard) = (std::mem::replace(&mut page.place, Place::New), std::mem::take(&mut page.keyboard));
                let drawer = page.drawer.as_ref().expect("made above");
                drawer.update(cx, |d, cx| {
                    d.window_active(active, cx);
                    d.open_at(shown, place, cx);
                    if keyboard {
                        d.takes_keyboard(cx);
                    }
                });
                drawer
            }
        };
        drawer.element()
    }

    /// The line's words for agent `to`.
    fn message_line(&self, to: &MessageTo) -> Line {
        let new = self.replies_new(&to.tree_id, &to.handle);
        let mut end = typing_end(self.people.typing(&to.tree_id, &to.handle));
        let messages = self.messages.held.get(&to.key()).and_then(|h| h.messages.as_deref()).map_or(&[][..], Vec::as_slice);
        // (The newest reply that is new to the person, else the newest message.)
        let newest = |of: &dyn Fn(&&ThreadMessage) -> bool| messages.iter().filter(|m| of(m)).max_by_key(|m| m.at);
        let shown = newest(&|m| m.seq.is_some_and(|seq| new.contains(&seq))).or_else(|| newest(&|_| true));
        let Some(message) = shown else {
            let value = end.as_ref().map(|(_, said)| said.clone()).unwrap_or_default();
            return Line { by: None, words: drawer::nothing_yet(&to.handle), new: 0, end, when: String::new(), value, open: false };
        };
        if end.is_none()
            && message.from.is_person()
            && let Some((n, said)) = match message.state {
                Some(ReceiptState::Waiting) => Some((0, olo_kit::tr!("{} is in the middle of a step", to.handle).to_owned())),
                Some(ReceiptState::Kept) => Some((1, olo_kit::tr!("Kept for {} until it runs again", to.handle).to_owned())),
                Some(ReceiptState::NotDelivered) => Some((2, olo_kit::tr!("Not delivered to {}", to.handle).to_owned())),
                _ => None,
            }
        {
            end = Some((End::Stands(n), said));
        }
        let when = when_said(message.at);
        let mut value = vec![message.from.name().to_owned(), drawer::role_of(message).to_owned(), when.clone()];
        if !new.is_empty() {
            value.push(olo_kit::words::count(new.len() as u64, "1 new", "{n} new"));
        }
        if message.reply_to.is_some() {
            value.push(olo_kit::tr!("reply to {}", message.to.name()).to_owned());
        }
        value.extend(end.iter().map(|(_, said)| said.clone()));
        Line {
            by: Some((!message.from.is_person(), message.from.name().to_owned())),
            words: crate::message_words::first_words(&message.text),
            new: new.len(),
            end,
            when,
            value: value.join(", "),
            open: false,
        }
    }

    /// The new replies' count at an agent's head, where its page has no room for the line:
    /// pressed, the messages open.
    pub(crate) fn messages_at_head(&self, cx: &mut Cx<Self>) -> Option<(Element, f32)> {
        let n = self.messages.at_head;
        if n == 0 {
            return None;
        }
        let (figure, said) = (style::thousands(n), olo_kit::words::count(n as u64, "1 new reply", "{n} new replies"));
        let w = style::count_width(&figure);
        let disc = div().id("messages at head").flex_shrink_0().on_click(cx.msg(Msg::Messages(MessagesMsg::Toggle(MessageFrom::Agent)))).child(count_disc(figure, said));
        Some((disc.into_element(), w))
    }

    /// What bar `from`'s words answer, of the agent it writes to.
    pub(crate) fn answers(&self, from: MessageFrom, key: &str) -> Option<&Answers> {
        self.messages.answers.get(&draft_of(from, key))
    }

    /// The bar's answer let go. False: it wasn't one.
    pub(crate) fn let_answer_go(&mut self, from: MessageFrom, cx: &mut Cx<Self>) -> bool {
        let Some(key) = self.message_row(from).holds().map(str::to_owned) else { return false };
        let Some(answers) = self.messages.answers.remove(&draft_of(from, &key)) else { return false };
        self.now_goes_to(from, &key, &answers.agent_id, cx);
        cx.invalidate();
        true
    }

    /// What is written in bar `from`, in its draft of `key`, was for agent `was`: whom it goes
    /// to is said, where that is another. (The bar's hint, which has the name, is behind the
    /// words.)
    pub(crate) fn now_goes_to(&mut self, from: MessageFrom, key: &str, was: &str, cx: &Cx<Self>) {
        let to = self.bar_addressed(from).to.filter(|to| to.agent_id != was);
        if let Some(to) = to.filter(|_| self.draft_written(from, key, cx)) {
            self.messages.recipient_notice = self.messages.recipient_notice.wrapping_add(1);
            self.message_said(from, (olo_kit::tr!("What you wrote now goes to {}.", to.handle), false));
        }
    }

    /// What bar `from`'s draft of `key` answers, sent with its words: over the bar no longer,
    /// unless files or text are on their way to it.
    pub(crate) fn answers_sent(&mut self, from: MessageFrom, key: &str) -> Option<Answers> {
        let draft = draft_of(from, key);
        let Some(coming) = self.messages.coming.get_mut(&draft) else { return self.messages.answers.remove(&draft) };
        coming.sent = true;
        self.messages.answers.get(&draft).cloned()
    }

    /// A panel is open for files, or the clipboard is read for files or text, to go in bar
    /// `from`'s draft of `key`: a message it answers stays with it till [`Self::came`], so that
    /// nothing chosen or pasted for one agent goes in a message for another.
    pub(crate) fn coming(&mut self, from: MessageFrom, key: &str) {
        self.messages.coming.entry(draft_of(from, key)).or_default().under_way += 1;
    }

    /// Whether files are being chosen, or the clipboard is read, for bar `from`'s draft of `key`.
    pub(crate) fn expects(&self, from: MessageFrom, key: &str) -> bool {
        self.messages.coming.contains_key(&draft_of(from, key))
    }

    /// The files chosen or pasted (none: it was cancelled), attached to the draft they were for.
    pub(crate) fn files_came(&mut self, from: MessageFrom, key: &str, files: Vec<Attached>, cx: &mut Cx<Self>) {
        if !files.is_empty() {
            self.message_attach(from, key, files);
        }
        self.came(from, key, cx);
    }

    /// What was [`Self::coming`] is in its draft, or there was nothing.
    pub(crate) fn came(&mut self, from: MessageFrom, key: &str, cx: &mut Cx<Self>) {
        cx.invalidate();
        let draft = draft_of(from, key);
        let Some(coming) = self.messages.coming.get_mut(&draft) else { return };
        coming.under_way -= 1;
        if coming.under_way > 0 {
            return;
        }
        if self.messages.coming.remove(&draft).is_some_and(|coming| coming.sent) && !self.draft_written(from, key, cx) {
            self.messages.answers.remove(&draft);
        }
        self.messages_follow_agents(cx);
    }

    /// What bar `from`'s draft of `key` answers now: chosen by the person, or given back with
    /// words that weren't sent.
    pub(crate) fn answers_put(&mut self, from: MessageFrom, key: &str, answers: Answers) {
        let draft = draft_of(from, key);
        if let Some(coming) = self.messages.coming.get_mut(&draft) {
            coming.sent = false;
        }
        self.messages.answers.insert(draft, answers);
    }

    /// The oldest message sent from bar `from`'s draft of `key` that wasn't taken and is kept
    /// apart from it.
    pub(crate) fn unsent(&self, from: MessageFrom, key: &str) -> Option<&Unsent> {
        self.messages.unsent.get(&draft_of(from, key))?.first()
    }

    pub(crate) fn keep_unsent(&mut self, from: MessageFrom, key: &str, unsent: Unsent) {
        self.messages.unsent.entry(draft_of(from, key)).or_default().push(unsent);
    }

    /// [`Self::unsent`], to go back in the bar.
    pub(crate) fn take_unsent(&mut self, from: MessageFrom, key: &str) -> Option<Unsent> {
        let draft = draft_of(from, key);
        let kept = self.messages.unsent.get_mut(&draft)?;
        let first = (!kept.is_empty()).then(|| kept.remove(0));
        if kept.is_empty() {
            self.messages.unsent.remove(&draft);
        }
        first
    }

    /// The bar's row saying what its words answer, `width` across, and how tall it is with
    /// its room over the bar.
    pub(crate) fn answers_row(&self, from: MessageFrom, answers: Answers, width: f32, cx: &mut Cx<Self>) -> (Element, f32) {
        let said = olo_kit::tr!("Replying to {}: {}", answers.name, answers.words).to_owned();
        let drop_it = GlyphButton::new(olo_kit::tr!("Don’t Reply to {}", answers.name), Glyph::Close).id("let the answer go").on_click(cx.msg(Msg::Messages(MessagesMsg::LetGo(from))));
        // (Its words end where they do, the ✕ after them, no further across than a message's.)
        let wide = |text: &str, size: f32, weight: FontWeight| f32::from(style::text_width(SharedString::from(text.to_owned()), size, style::ui_font(weight)));
        let whole = wide(olo_kit::words::tr("Replying to"), style::SMALL_SIZE, FontWeight::NORMAL)
            + wide(&answers.name, style::PLAIN_SIZE, FontWeight::BOLD)
            + wide(&answers.words, style::PLAIN_SIZE, FontWeight::NORMAL)
            + olo_kit::person::MARK_ROW
            + 3.0 * m::MARK_GAP;
        let across = (whole.ceil() + 1.0).min(crate::message_words::WIDEST).min(width - CHIP - m::TIGHT).max(1.0);
        let key = style::key(("message-answers", &said, across.to_bits()));
        let words = canvas(move |g, b| {
            let p = theme::palette();
            let (y, quiet) = (b.center().y, style::secondary_text(&p));
            let baseline = style::baseline_at(g, y, style::PLAIN_SIZE);
            let lead = style::label_on_baseline(g, b.left(), baseline, style::Align::Left, olo_kit::words::tr("Replying to"), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), quiet);
            let mark = lead.right() + px(m::MARK_GAP);
            author_mark(g, point(mark, y), answers.agent, &answers.name, &answers.name, p.panel_background);
            let left = mark + px(olo_kit::person::MARK_ROW + m::MARK_GAP);
            let name = style::label_on_baseline_fit(
                g,
                left,
                baseline,
                style::Align::Left,
                answers.name.clone(),
                style::PLAIN_SIZE,
                style::ui_font(FontWeight::BOLD),
                style::c(p.panel_text),
                (b.right() - left).max(px(1.0)),
            );
            let left = name.right() + px(m::MARK_GAP);
            if b.right() - left >= px(24.0) {
                style::label_on_baseline_fit(g, left, baseline, style::Align::Left, answers.words.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), quiet, b.right() - left);
            }
            g.agent(olo_kit::agent::Node::label(said.clone(), b));
        })
        .paint_key(key)
        .w(px(across))
        .h(px(CHIP));
        let row = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().h(px(CHIP)).mb(px(CHIP_GAP)).child(words).child(drop_it);
        (row.into_element(), CHIP + CHIP_GAP + m::TIGHT)
    }
}

/// Bar `from`'s draft of `key`, among every bar's.
fn draft_of(from: MessageFrom, key: &str) -> String {
    format!("{}\u{1f}{key}", PAGES[from.index()].1)
}

#[cfg(test)]
mod tests;
