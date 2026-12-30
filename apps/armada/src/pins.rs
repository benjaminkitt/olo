//! Agent Pins: small windows of the agents' own making, pinned in a tab (Ben, 2026-12-04:
//! "the agents themselves are able to generate custom widgets to pin e.g. a 'Standup'
//! widget or a 'Burn Down' widget … build them up from primitives/building blocks with
//! the view layer and the data json layer … like rex panes that agents create but more
//! native so they can fully customize and control the ux even making it interactive so
//! that there can be forms etc on there or buttons that when clicked get sent back to
//! the agent that owns that widget").
//!
//! A pin is two layers of JSON its agent sets with `oa pin` (`olo_armada_proto::PinInfo`):
//!
//! - **the view**, a tree of blocks, each `{"type": …}`: `column` and `row` (`children`),
//!   `heading`, `text`, `stat` (a figure under its label), `progress`, `list`, `table`,
//!   `grid` (rows of words and buttons that wrap, the kit's `WrapTable`), `chart` (lines
//!   over `labels`), `picture` and `pictures` (the pin's own, `pin_pictures`), `command`
//!   (a line to copy, never run), `divider`, and what a person fills in and presses:
//!   `field`, `checkbox`, `select`, `button`, and `attach` (files for the pin's owner,
//!   sent with a press: `pin_attach.rs`);
//! - **the data**, which a string of the view reads with `{{path.to.value}}`: alone, the
//!   value itself (a list's items, a chart's values); among other words, its text.
//!
//! Every block is drawn with the kit's own controls, so a pin looks like the rest of Olo
//! in every look and at every scale, and is read and driven by agents as any window is.
//! A button says its `action` to the pin's owner, with what the pin's fields hold
//! (`Request::PinAction`: the daemon types it to that agent as the person's own words);
//! one in a grid's row says the row's `key` too, and the row says it was pressed, its
//! buttons off, until the pin is set again.
//! A block the app doesn't know is said where it would be, for its agent to see.
//!
//! A pin sits in the tab's columns, or across the whole tab above them where its agent
//! asks (`oa pin set --wide on`) or the person chooses it (its menu's Full Width: theirs
//! wins, kept by the daemon, `Request::PinPlace`).
//!
//! A pin its agent gave a source (`oa pin source`: a command of its own the daemon runs
//! while the pins are in front of someone, its output the pin's data) says so in its foot
//! (how often it updates, paused and by whom, or that its updates are failing and why),
//! and its menu updates it now, pauses or resumes its updates, and stops them
//! (`Request::PinSource`): the person's to do, whoever's agent's it is.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use olo_armada_proto::PinInfo;
use olo_armada_proto::activity::{PinCounted, PinNew};
use olo_armada_proto::pin_source::{PinSource, SourceAsk};
use olo_kit::{
    MouseDownEvent, Pixels, Point, ScrollHandle,
    widgets::{BBox, Graph, ScrollView, Series, WrapColumn, WrapTable, separator},
};
use serde_json::Value;

use super::*;
use crate::pin_pictures::{self, Failure, PinPictures, Shown, Start};

// (A pin's files: their rows, their saving.)
#[path = "pin_files.rs"]
pub(crate) mod pin_files;
pub(crate) use pin_files::FilesMsg;
// (The blocks of sections, steps, callouts, times and facts: a file of their own.)
mod blocks;
// (What became of a press, said at the control pressed.)
mod press;
// (A pin's words that may hold links.)
mod words;
pub(crate) use words::web_tip;
// (A pin's lists: their meters, and the items past `show` folded.)
mod rows;
// (The board: its bands, each pin's look, a pin folded to its line.)
mod board;
// (The Comments pane: a thread a pin.)
pub(crate) mod comments;
// (Find in Pins: its bar, its matches, its marks.)
mod find;
pub(crate) use find::{FindMsg, SavedFind};
// Local folds and board changes waiting for the host.
mod folds;
pub(crate) use folds::FoldsHere;
// (What a person has put in the pins' controls, each pin's own.)
mod forms;
use forms::ControlOf;
pub use forms::PinOf;
// (A pin's attach blocks: what a person attaches, held for the pin and its owner.)
#[path = "pin_attach.rs"]
pub(crate) mod pin_attach;

/// What the tab keeps between two drawings of it: what the person has put in each pin's
/// controls, by pin ([`PinOf`]) and by the control's id, and each table's list.
#[derive(Default)]
pub struct PinsPane {
    keys: Vec<PinKeys>,
    /// No pin's button is the window's default: the window asks something across it (the
    /// settings notice's Start Fresh?), whose answer is.
    pub(crate) defaults_held: bool,
    fields: HashMap<ControlOf, Child<TextField>>,
    /// Only the enabled buttons in the current drawing can take Return.
    buttons: HashMap<PinOf, Vec<PinsMsg>>,
    enter_hint: Option<ControlOf>,
    checks: HashMap<ControlOf, bool>,
    /// The option chosen in each select, by its words as a press says them, and the one the
    /// person last saw in it: another while its pin doesn't have the one chosen. A press sends
    /// the one seen, also once the select is folded away with its section.
    choices: HashMap<ControlOf, String>,
    seen: HashMap<ControlOf, String>,
    /// The selects of the pin being drawn that show the person's choice.
    show_choice: HashSet<String>,
    tables: HashMap<(PinOf, usize), ListModel>,
    /// The controls each pin was last drawn with, and those of the pin being drawn.
    drawn: HashMap<PinOf, forms::Drawn>,
    asks: forms::Drawn,
    /// The pins may not be those the host has: its list of them failed, or they are from a
    /// connection since lost. None of their buttons is pressed till it says.
    pub(crate) unsure: bool,
    /// Each table's column title and direction, kept for its host and pin.
    /// The list ID stays the same when an agent replaces a pin by name.
    pub(crate) sorts: std::collections::BTreeMap<String, (String, bool)>,
    scroll: ScrollHandle,
    updates: ScrollHandle,
    /// The pins' pictures, fetched and made.
    pub(crate) pictures: PinPictures,
    /// This app's presses its host doesn't show yet, by a serial of their own: on their way,
    /// refused, or sent to a host that keeps none (`press::Local`). What a press became
    /// once its host shows it is its host's, the same in every app.
    locals: std::collections::BTreeMap<u64, press::Local>,
    serial: u64,
    /// The presses said at a control of the pin being drawn, by id ("" this app's own):
    /// the line at the pin's foot says its latest only where no control did.
    said_at: HashSet<String>,
    /// A row block's buttons are being drawn: what became of their press is said under the
    /// row, not under each.
    in_row_block: bool,
    /// The grids of the pin being drawn so far: each grid's place.
    grids: usize,
    /// The connections this app has taken so far: a failure met on another is tried again.
    pub(crate) link: u64,
    /// The grid row whose cells are being drawn, and what Find brings into view of it.
    row: Option<RowDrawn>,
    row_on: Option<find::RowOn>,
    /// What is drawn came out of the pin's data, not its view: its words are as they are,
    /// never read against the data again.
    literal: bool,
    /// The pin, block and words the clipboard accepted.
    copied: Option<Arc<(PinOf, usize, u64)>>,
    /// Each command block's scroller and its longest line, by pin and place.
    commands: HashMap<(String, usize), CommandKept>,
    /// The connection its pictures are fetched on and its buttons pressed through (the
    /// app's, as it draws them), and the tree the pins are of.
    pub(crate) conn: Option<Arc<crate::transport::ArmadaConn>>,
    pub(crate) tree: Option<String>,
    /// While a pin is drawn for its agent (`pin_draw`): what each block decided to fit
    /// ("stat “Velocity”: its label on two lines"), said to the agent. None in the tab.
    pub(crate) decided: Option<Vec<String>>,
    /// The widths the tab last gave a column of pins and a pin across it, as drawn for the
    /// person (a pin drawn for its agent is drawn at them too).
    pub(crate) widths: Option<(f32, f32)>,
    /// The person the pins are drawn for (their handle): a pause of theirs is "by you". None
    /// in a pin drawn for its agent, which names them.
    pub(crate) me: Option<String>,
    /// Pins whose Update Now is on its way: their foot says so, until the daemon answers.
    updating: HashSet<(PinOf, i64)>,
    /// Stop Updating's alert, while it is open: its serial, the pin, its window; and, for
    /// the tests, what it says.
    stopping: Option<Stopping>,
    /// Its pins' files: which are saved here, and the save under way.
    pub(crate) files: pin_files::PinFiles,
    /// Each `time` block's words (and a step's `since`), by pin and place: a view of its own,
    /// so as its age's words change only they are said again (`blocks::PinTime`).
    times: HashMap<(String, usize, usize), Child<blocks::PinTime>>,
    /// Whether the host keeps a section's fold (`PINS_SECTION_FOLDS`); and what the person
    /// folded and opened that it keeps none of, by pin and what the fold is kept by
    /// ([`FoldsHere`]), gone with the window.
    pub(crate) sections_kept: bool,
    sections_here: HashMap<(String, String), bool>,
    edits: folds::Edits,
    edit_number: u64,
    checking: Option<(u64, olo_kit::TimerId)>,
    /// Where the host keeps no person's own folds (older than `board_kept`): what a link or
    /// Find opened for the person, by pin and its part (`""`: the pin itself), open in this
    /// window alone till they fold it. To its host it would be opened for everyone.
    opened_here: HashSet<(String, String)>,
    /// The project's pins as they last came, while the window has none for a listing whose pins
    /// its host failed to read: what the folds kept by their places are of, till they come again.
    folds_of: Option<Vec<PinInfo>>,
    /// Whether the host keeps a list's fold too (`PINS_LIST_FOLDS`).
    pub(crate) lists_kept: bool,
    /// Whether the host keeps the board (`PINS_BOARD`): its bands, where each pin sits and
    /// how it looks, and each person's own folds.
    pub(crate) board_kept: bool,
    /// Whether it keeps a thread of comments a pin (`PINS_COMMENTS`).
    pub(crate) comments_kept: bool,
    /// The project's bands, as the board draws them.
    pub(crate) bands: Rc<Vec<olo_armada_proto::pin_board::PinBand>>,
    /// The Comments pane.
    pub(crate) comments: comments::Comments,
    /// Find's bar, while it is open, and what it marks as the board is drawn.
    find: Option<find::PinFind>,
    find_marks: Option<find::Marks>,
    /// The path of the block being drawn, the child indexes from its view's top: which of two
    /// matches that read the same it is.
    path: Vec<usize>,
    /// The press being heard is on the latch of something Find holds open.
    latch_pressed: Rc<std::cell::Cell<bool>>,
    /// The pin under the pointer, and the last pin ⌘' brought into view.
    pointer: Option<String>,
    asked_last: Option<String>,
    /// Where each pin was laid out, from the top of what the tab scrolls, and how tall: to
    /// know which of the pins that changed are on screen.
    placed: HashMap<String, (f32, f32)>,
    /// The changed pins on screen whose dot goes once they have been there a moment, by name,
    /// and how many were timed so far.
    glimpsed: HashMap<String, Glimpse>,
    glimpses: u64,
    /// How often a place a link may go to (a pin, or a part of one that folds) has come or
    /// gone (`pins_replaced`).
    places: u64,
    /// How often a section or list may have been folded or opened, for the person
    /// (`part_folded`, `pins_replaced`): where what a pin shows is by its folds, it may show
    /// other words.
    folds: u64,
    /// How often what each pin shows has changed since this window had it (`pins_replaced`).
    /// Its times can't say: two changes may come in one millisecond.
    changes: HashMap<String, u64>,
    /// How long that is, in a test ([`SEEN_FOR`]).
    #[cfg(test)]
    seen_for: Option<std::time::Duration>,
    /// In a test that says itself when a moment has passed: those timed, waiting for that.
    #[cfg(test)]
    moments: Option<VecDeque<PinsMsg>>,
    /// Whether the host keeps that a press's item was acted on (`PinPress::acted`,
    /// `PINS_FEEDBACK`): then a grid row's or a tick's press ends by that alone, never by
    /// what its item shows now.
    pub(crate) acts_kept: bool,
    /// The pins the person hasn't seen as they are, by name, as the host last said
    /// (`ActivityPage::pins_new`): each has its dot, and counts in the sidebar, till it is
    /// seen (`ArmadaApp::pins_seen`).
    pub(crate) marks: HashMap<String, PinNew>,
    /// The pins this window has told its host are seen, and hasn't heard back of, or whose
    /// news may still be in a list asked for before the host heard: their dots stay gone.
    told_seen: Vec<Told>,
    tellings: u64,
    /// A pin to bring into view once the tab is next laid out (a note about it pressed).
    pub(crate) reveal: Option<String>,
    /// Where the last link followed goes.
    landing: Option<Landing>,
    anchor_top: Option<Pixels>,
    restore_offset: Option<f32>,
    /// How many times a pin was asked to be brought into view: the key of the node over it
    /// that says where it is, new at each, so it is laid out anew (one there before hadn't
    /// moved, and never said where it was).
    reveals: u64,
    /// Each pin owner's program and whether it runs, for its press's line (a receipt in
    /// words): the tab's, as it draws. None for a pin drawn for its agent.
    pub(crate) owners: HashMap<String, (CliKind, bool)>,
    /// The words that hold links, a view each, by pin and place (`words`): kept as `times`
    /// are, so a link's hover and keyboard stay as the pins are drawn again.
    link_views: HashMap<(String, usize, u32), Child<olo_kit::widgets::LinkText>>,
    /// What the pin being drawn may still have: links, and blocks read in the sections folded.
    left: olo_armada_proto::pin_view::links::Left,
    /// The grid cells of bare words drawn so far in the pin: each one's place among its
    /// words that may hold links.
    cell_words: u32,
    /// The sizes the pin being drawn is set in.
    set: words::Set,
    /// The words of the block being drawn make no links: they are the app's (`"words": "app"`),
    /// or past the last Find reads of a pin's folded sections.
    no_links: bool,
    /// It is in a section that Find alone holds open: each block in it is one of those read of
    /// the pin's folded sections (`left.folded`), as Find reads it.
    held_open: bool,
    /// How many of the blocks drawn before it are in such sections: what comes after one stands
    /// where it does with that folded.
    held_blocks: usize,
    /// The project's pins, as the tab draws them: what a link to a place may go to.
    pub(crate) project: Rc<Vec<PinInfo>>,
    /// What the person attached to each attach block, by its slot: this app's alone until
    /// a press sends it.
    attached: HashMap<crate::attachments::PinSlot, pin_attach::Held>,
    /// The attach block the keyboard is in, where it is: Edit ▸ Paste attaches there.
    pub(crate) attach_keyboard: Option<crate::attachments::PinSlot>,
    /// The host the pins are of (the app's key for it).
    host: String,
    /// Which agent would receive this pin's files, or why it can't take
    /// files. An offscreen pin has no recipient.
    pin_attach_target: Option<Result<String, String>>,
    /// What goes with a press on its way, by its serial, and by block: taken out of the block
    /// while it goes, as the bar's files are, and back on it where the press doesn't go.
    pressing: HashMap<u64, pin_attach::PressedFiles>,
    /// How far putting a press's files in its owner's folder is, by block.
    attach_progress: HashMap<crate::attachments::PinSlot, crate::transfers::Progress>,
    /// Why a press with a block's files didn't go, said on the block till it changes.
    attach_said: HashMap<crate::attachments::PinSlot, String>,
}

/// A changed pin on screen: the changes it has been there with (its news on the host, how
/// far the host counts them, and how often what it shows changed here), and which timing it is.
struct Glimpse {
    seqs: Vec<u64>,
    to: Option<u64>,
    changes: u64,
    nth: u64,
    /// The host couldn't be told it was seen: its dot is back, and it is timed again as its
    /// host next lists the news, or as it comes back on screen. (At once, a host that keeps
    /// refusing would be asked for ever.)
    refused: bool,
}

/// Pins told to the host as seen.
struct Told {
    nth: u64,
    pins: Vec<PinNew>,
    /// How far each of their counted changes went as they were drawn.
    to: Vec<PinCounted>,
    /// The host has heard: the last list of news asked of it before that.
    heard: Option<u64>,
}

/// Where a link in a pin's words went: to pin `pin`, or to `part` of it.
struct Landing {
    pin: String,
    /// The section's id, or that of a list that folds itself.
    part: Option<String>,
    /// The part whose latch has the keyboard (none: the pin's own).
    latch_of: Option<String>,
    /// That part isn't brought into view yet.
    seeks: Rc<std::cell::Cell<bool>>,
    /// Its latch, or the pin's, where the link was opened from the keyboard.
    latch: Option<olo_kit::FocusHandle>,
}

/// Stop Updating's alert, open.
pub(crate) struct Stopping {
    serial: u64,
    pin: PinOf,
    set_at: i64,
    window: Option<olo_kit::LocalWindow<olo_kit::widgets::Alert>>,
    #[cfg(test)]
    said: String,
}

/// The least share a block of a row is given beside the others: fewer, and the row folds
/// into lines of as many as have it.
const ROW_SHARE: f32 = 84.0;
/// The least a progress bar is beside its figure: less, and the figure goes under it.
const BAR_LEAST: f32 = 40.0;
/// How far a stat's line is under its figure's box, and a divider's rule after its label.
const STAT_DETAIL_UNDER: f32 = 2.0;
const DIVIDER_GAP: f32 = 8.0;
/// The least a table's column is, where its view gives it no width.
const TABLE_COLUMN_LEAST: f32 = 48.0;
/// The most points a chart's series has: the rest aren't drawn.
pub(crate) const MOST_POINTS: usize = olo_armada_proto::pin_view::MOST_POINTS;

/// Words a block shows: what doesn't show as itself taken out, cut to `most` characters.
fn clean(words: &str, most: usize) -> String {
    shown(words, most, false).0
}

/// A small label (a stat's, a field's) as it is drawn `width` across: on one line where it
/// fits; else on two, as many words on the first as fit, the second cut where a word ends;
/// a first word wider than the line, cut. And what was done, where it wasn't one line. In
/// its pin's small size, `size`.
fn label_lines(label: String, width: f32, size: f32) -> (Element, Option<&'static str>) {
    let measure = |t: &str| f32::from(style::text_width(SharedString::from(t.to_owned()), size, style::ui_font(FontWeight::NORMAL)));
    let line = |t: String| StringView::new(t).size(size).dim(true).cut_words(true).height(m::LABEL_ROW).into_element();
    if label.is_empty() || measure(&label) <= width {
        return (line(label), None);
    }
    let mut split = None;
    for (at, _) in label.match_indices(' ') {
        if measure(label[..at].trim_end()) > width {
            break;
        }
        split = Some(at);
    }
    let Some(at) = split else { return (line(label), Some("its label cut")) };
    let (first, second) = (label[..at].trim_end().to_owned(), label[at..].trim_start().to_owned());
    let said = if measure(&second) > width { "its label on two lines, then cut" } else { "its label on two lines" };
    (div().flex().flex_col().w_full().child(line(first)).child(line(second)).into_element(), Some(said))
}

/// How often a pin's source updates it, in words: "updates every 30 s", "updates every
/// minute", "updates every 5 min", "updates every hour", "updates every 2 h".
fn updates_every(secs: u32) -> String {
    match secs {
        60 => olo_kit::words::tr("updates every minute").to_owned(),
        3600 => olo_kit::words::tr("updates every hour").to_owned(),
        s if s % 3600 == 0 => olo_kit::tr!("updates every {} h", s / 3600),
        s if s >= 60 && s % 60 == 0 => olo_kit::tr!("updates every {} min", s / 60),
        s => olo_kit::tr!("updates every {} s", s),
    }
}

/// Who paused a pin's updates, in words: a person's pause ("@sam") is "by you" where it is
/// `me`'s, else by their name; an agent's by its handle.
fn paused_said(by: &str, me: Option<&str>) -> String {
    match by.strip_prefix('@') {
        Some(person) if Some(person) == me => olo_kit::words::tr("updates paused by you").to_owned(),
        Some(person) => olo_kit::tr!("updates paused by {}", person),
        None => olo_kit::tr!("updates paused by {}", by),
    }
}

/// `text` in at most two lines `width` across, small: the first as many words as fit, the
/// second the rest, cut where a word ends; and whether anything was cut. In the small size
/// its pin has, `size`.
fn two_lines(text: &str, width: f32, size: f32) -> (Vec<String>, bool) {
    let measure = |t: &str| f32::from(style::text_width(SharedString::from(t.to_owned()), size, style::ui_font(FontWeight::NORMAL)));
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut lines = Vec::new();
    let mut at = 0;
    while at < words.len() && lines.len() < 2 {
        let mut end = at + 1;
        while end < words.len() && measure(&words[at..=end].join(" ")) <= width {
            end += 1;
        }
        lines.push(words[at..end].join(" "));
        at = end;
    }
    let cut = at < words.len();
    if cut && let Some(last) = lines.last_mut() {
        // (Its last words given up till "…" fits after them.)
        let mut kept: Vec<&str> = last.split(' ').collect();
        while kept.len() > 1 && measure(&format!("{}…", kept.join(" "))) > width {
            kept.pop();
        }
        *last = format!("{}…", kept.join(" "));
    }
    (lines, cut)
}

/// What Stop Updating's alert says about the pin titled `title`, `source` its: what stops,
/// the command taken off in full (on its own line, wrapped, never cut: it is what the
/// person takes off), and that the pin stays.
fn stop_updating_said(title: &str, source: &PinSource) -> String {
    format!(
        "{}\n\n{}\n{}\n\n{}",
        olo_kit::tr!("Stop “{}” updating itself?", title),
        olo_kit::tr!("{}’s command is taken off:", source.set_by),
        source.command_said(),
        olo_kit::tr!("The pin stays as it is, and {} can set a command again.", source.set_by),
    )
}

/// What draws pins: the app's Pins tab, and a pin drawn for its agent where nothing shows
/// it (`pin_draw::PinPicture`). The drawing ([`PinsPane::pin_block`]) is the same; how a
/// pin's message reaches each is its own.
pub(crate) trait PinHost: View<Message: Clone + Send> + 'static {
    fn pin_msg(msg: PinsMsg) -> Self::Message;
}

/// A button block's label (its action where it has none) and its action (its label where
/// it has none), as its view and `data` say.
fn button_words(block: &Value, data: Option<&Value>) -> (String, String) {
    let label = clean(&prop_text(block, data, "label"), MOST_LABEL);
    let action = olo_armada_proto::pin_view::button_action(block, data);
    (if label.is_empty() { action.clone() } else { label }, action)
}

/// The receipt a press's answer carries, where its host gave one.
fn receipt_of(reply: olo_armada_proto::RpcReply) -> Option<olo_armada_proto::SendReceipt> {
    match reply.data {
        Some(ResponseData::Receipts(receipts)) => receipts.into_iter().next(),
        _ => None,
    }
}

/// `request` (a press) asked of the daemon on `conn`: sent, its receipt; refused, its code
/// and words; or the connection's trouble, told the window (none).
fn send_press(conn: &crate::transport::ArmadaConn, request: Request, messenger: &olo_kit::Messenger<Msg>, from: std::sync::Weak<crate::transport::ArmadaConn>) -> Result<Option<olo_armada_proto::SendReceipt>, Option<(String, String)>> {
    match conn.call_reply(request) {
        Ok(reply) if reply.ok => Ok(receipt_of(reply)),
        Ok(reply) => Err(Some((reply.error_code.unwrap_or_default(), reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into())))),
        Err(trouble) => {
            messenger.send(Msg::CallTrouble(from, trouble));
            Err(None)
        }
    }
}

impl PinHost for ArmadaApp {
    fn pin_msg(msg: PinsMsg) -> Msg {
        Msg::Pins(msg)
    }
}

/// The grid row being drawn: its grid's place, its key; whether its buttons are off (its
/// press stands) and the action pressed; and how many of its buttons are drawn so far
/// (each its own id).
pub(crate) struct RowDrawn {
    grid: usize,
    key: String,
    held: bool,
    pressed: Option<press::At>,
    buttons: usize,
    /// Its grid folded: each cell under its column's title.
    folded: bool,
}

/// A command block's: its scroller, and its longest line's width with the words it was
/// measured for (by their hash).
#[derive(Default)]
pub(crate) struct CommandKept {
    scroll: ScrollHandle,
    measured: Option<(u64, f32)>,
}

/// The most characters of the line a pin's menu says its source runs as ("Runs as b-1: sh
/// ci.sh --json"), cut at the end past them: the menu is as wide as its widest line.
const MOST_RUNS_SAID: usize = 56;

/// How long a command's Copy says "Copied".
const COPIED_FOR: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a changed pin is on screen, unfolded, before its dot goes.
const SEEN_FOR: std::time::Duration = std::time::Duration::from_millis(1500);

// Only controls in the current drawing can receive a shortcut. A folded
// section, for example, keeps its fields but cannot take the keyboard.
#[derive(Default)]
struct PinKeys {
    name: String,
    scope: olo_kit::FocusHandle,
    first: Option<PinControl>,
    sections: Vec<(olo_kit::FocusHandle, String, bool)>,
    copies: Vec<(olo_kit::FocusHandle, PinsMsg)>,
    pictures: Vec<(olo_kit::FocusHandle, PinsMsg)>,
    files: Vec<(olo_kit::FocusHandle, String)>,
}

enum PinControl {
    Field(ControlOf),
    Handle(olo_kit::FocusHandle),
}

impl PinsPane {
    fn control(&mut self, element: impl IntoElement) -> Element {
        let element = element.into_element();
        if let Some(keys) = self.keys.last_mut()
            && keys.first.is_none()
        {
            let handle = olo_kit::FocusHandle::new();
            keys.first = Some(PinControl::Handle(handle.clone()));
            return element.with_focus_handle(&handle).keeps_focus();
        }
        element
    }

    fn focused_pin(&self, cx: &Cx<ArmadaApp>) -> Option<&PinKeys> {
        self.keys.iter().find(|k| k.scope.contains_focused(cx))
    }
}

// A menu needs to know which actions are available. Wait for a choice
// before copying any block text or collecting the files to save.
#[derive(Default)]
struct PinTarget<'a> {
    control: Option<&'a PinControl>,
    pin: Option<&'a PinInfo>,
    section: Option<(&'a str, bool)>,
    file: Option<&'a String>,
    copy: Option<&'a PinsMsg>,
    picture: Option<&'a PinsMsg>,
}

impl ArmadaApp {
    pub(super) fn pin_sort_list(&self, cx: &Cx<Self>) -> Option<&ListModel> {
        self.pins_pane.tables.values().find(|model| model.is_focused(cx))
    }

    fn pin_target(&self, cx: &Cx<Self>) -> PinTarget<'_> {
        let pane = &self.pins_pane;
        let keys = pane.focused_pin(cx);
        let control = match keys {
            Some(k) => k.first.as_ref(),
            None => pane.keys.iter().find_map(|k| k.first.as_ref()),
        };
        let mut target = PinTarget { control, ..Default::default() };
        if let Some(k) = keys
            && let Some(pin) = self.pins.iter().find(|p| p.name == k.name)
        {
            target.pin = Some(pin);
            target.section = k.sections.iter().rev().find(|(h, _, _)| h.contains_focused(cx)).map(|(_, id, folded)| (id.as_str(), *folded));
            target.file = k.files.iter().find(|(h, _)| h.contains_focused(cx)).map(|(_, id)| id).filter(|id| pin.files.iter().any(|f| &f.item_id == *id));
            target.copy = k.copies.iter().find(|(h, _)| h.contains_focused(cx)).map(|(_, m)| m);
            target.picture = k.pictures.iter().find(|(h, _)| h.contains_focused(cx)).map(|(_, m)| m);
        }
        target
    }

    pub(super) fn pin_actions(&self, menu: Menu, cx: &Cx<Self>) -> Menu {
        let t = self.pin_target(cx);
        let confirmed = self.pins_confirmed();
        let files = &self.pins_pane.files;
        let can_save = self.conn.is_some() && t.pin.is_some_and(|p| self.pins_pane.saving_of(p).is_none());
        let saved = t.file.is_some_and(|id| files.saved.contains_key(id));
        let source = t.pin.and_then(|p| p.source.as_ref());
        let paused = source.is_some_and(|s| s.paused_by.is_some());
        let menu = match t.pin {
            Some(pin) => menu.heading(clean(&pin.title, 40)),
            None => menu,
        };
        let fold = match t.section {
            Some((_, true)) => "Expand Section",
            Some((_, false)) => "Collapse Section",
            None if t.pin.is_some_and(|p| self.pins_pane.folded(p)) => "Expand Pin",
            None => "Collapse Pin",
        };
        let version = self.status.as_ref().map_or(0, |s| s.pins);
        let resolved = t.pin.is_some_and(|p| p.resolved.is_some());
        menu.item("Comment…", "pins.comment")
            .enabled(self.pins_comments_kept() && self.pin_in_reach(cx).is_some())
            .separator()
            .item(fold, "pins.fold")
            .enabled(t.section.is_some() || t.pin.is_some() && version >= olo_armada_proto::PINS_FOLD)
            .item("Copy Link", "pins.link")
            .enabled(t.pin.is_some())
            .item("Copy as Text", "pins.text")
            .enabled(t.pin.is_some())
            .separator()
            .item(if resolved { "Reopen Pin" } else { "Resolve Pin" }, "pins.resolve")
            .enabled(confirmed && t.pin.is_some() && self.pins_board_kept())
            .separator()
            .item("Full Width", "pins.width")
            .checked(t.pin.is_some_and(PinInfo::is_wide))
            .enabled(confirmed && t.pin.is_some() && version >= 1)
            .separator()
            .item("Focus Pin Controls", "pins.controls")
            .enabled(t.control.is_some())
            .item("Copy Block", "pins.copy")
            .enabled(t.copy.is_some())
            .item("Open Picture", "pins.picture")
            .enabled(t.picture.is_some())
            .separator()
            .item("Save File", "pins.save")
            .enabled(can_save && t.file.is_some() && !saved)
            .item("Save All Files", "pins.save_all")
            .enabled(can_save && t.pin.is_some_and(|p| p.files.iter().any(|f| !files.saved.contains_key(&f.item_id))))
            .item("Open File", "pins.open")
            .enabled(saved)
            .item("Show File in Folder", "pins.show")
            .enabled(saved)
            .item("Stop Saving", "pins.stop_save")
            .enabled(self.pin_save_to_stop(cx).is_some())
            .separator()
            .item("Update Now", "pins.update")
            .enabled(confirmed && source.is_some() && t.pin.is_some_and(|p| !self.pins_pane.is_updating(p)))
            .item(if paused { "Resume Updates" } else { "Pause Updates" }, "pins.pause")
            .enabled(confirmed && source.is_some())
            .item("Stop Updating…", "pins.stop")
            .enabled(confirmed && source.is_some())
            .separator()
            .item("Remove Pin", "pins.remove")
            .enabled(confirmed && t.pin.is_some())
    }

    pub(super) fn pin_action_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let t = self.pin_target(cx);
        if command == "pins.controls" {
            match t.control {
                Some(PinControl::Field(key)) => {
                    if let Some(field) = self.pins_pane.fields.get(key) {
                        field.focus(cx);
                    }
                }
                Some(PinControl::Handle(handle)) => handle.focus(cx),
                None => return false,
            }
            return true;
        }
        if command == "pins.stop_save" {
            if let Some(token) = self.pin_save_to_stop(cx) {
                self.pins_message(PinsMsg::Files(FilesMsg::Stop(token)), cx);
            }
            return true;
        }
        let Some(pin) = t.pin else { return false };
        let name = pin.name.clone();
        let msg = match command {
            "pins.fold" => match t.section {
                Some((id, folded)) => PinsMsg::FoldSection(name, id.to_owned(), !folded),
                None => PinsMsg::Fold(vec![name], Some(!self.pins_pane.folded(pin))),
            },
            "pins.width" => PinsMsg::Place(name, !pin.is_wide()),
            "pins.link" => PinsMsg::CopyLink(name),
            "pins.text" => PinsMsg::CopyText(name),
            "pins.resolve" => PinsMsg::Resolve(name, pin.resolved.is_none()),
            "pins.copy" | "pins.picture" => {
                let Some(msg) = (if command == "pins.copy" { t.copy } else { t.picture }) else { return false };
                msg.clone()
            }
            "pins.save" | "pins.open" | "pins.show" => {
                let Some(id) = t.file.cloned() else { return false };
                PinsMsg::Files(match command {
                    "pins.save" => FilesMsg::Save(name, vec![id]),
                    "pins.open" => FilesMsg::Open(id),
                    _ => FilesMsg::Show(id),
                })
            }
            "pins.save_all" => PinsMsg::Files(FilesMsg::Save(name, pin.files.iter().filter(|f| !self.pins_pane.files.saved.contains_key(&f.item_id)).map(|f| f.item_id.clone()).collect())),
            "pins.update" => PinsMsg::Source(name, SourceAsk::Run),
            "pins.pause" => PinsMsg::Source(name, if pin.source.as_ref().is_some_and(|s| s.paused_by.is_some()) { SourceAsk::Resume } else { SourceAsk::Pause }),
            "pins.stop" => PinsMsg::StopUpdating(name),
            "pins.remove" => PinsMsg::Remove(name),
            _ => return false,
        };
        self.pins_message(msg, cx);
        true
    }
}

impl PinsPane {
    fn progress_bar(label: &str, figure: &str, fraction: Option<f32>) -> Element {
        Self::bar_canvas(label, figure, fraction, None).flex_1().min_w(px(BAR_LEAST)).h(px(m::LABEL_ROW)).into_element()
    }

    /// A pin's bar, 8 points high across the middle of its box: filled to `fraction` (none:
    /// a band sweeping across it) in the neutral slate, or in `tone`'s fill (`warning`'s
    /// amber, `error`'s failure red), its figure saying it too. Agents read it as a bar
    /// named `label`, `figure` its value, and the tone's word where it has one.
    fn bar_canvas(label: &str, figure: &str, fraction: Option<f32>, tone: Option<&'static str>) -> Element {
        let (named, read): (SharedString, SharedString) = (label.to_owned().into(), figure.to_owned().into());
        canvas(move |g, b| {
            let p = theme::palette();
            let fill = match tone {
                Some("warning") => crate::WARNING_AMBER,
                Some("error") => p.failure,
                _ if p.mode == ThemeMode::Dark => [0x8C, 0x9D, 0xB3, 0xFF],
                _ => [0x5E, 0x6E, 0x84, 0xFF],
            };
            let bar = style::snap(g, Bounds::from_corners(point(b.left(), b.center().y - px(4.0)), point(b.right(), b.center().y + px(4.0))));
            if let Some(fraction) = fraction {
                level_bar(g, bar, fraction, Some(style::c(fill)), &p);
            } else {
                olo_kit::widgets::status::busy_bar(g, bar, 0.0, Some(style::c(fill)), &p);
            }
            let read = match tone {
                Some(tone) => SharedString::from(format!("{read}, {tone}")),
                None => read.clone(),
            };
            g.agent(olo_kit::agent::Node { role: "ProgressBar", name: Some(named.clone()), value: Some(read), bounds: b, enabled: true, ..Default::default() });
        })
        .paint_key(style::key(("pin-progress", fraction.map(f32::to_bits), &label, &figure, tone)))
    }

    // Keep one complete report above the board even in a horizontal third.
    fn update_rows(&self, updates: &[(&PinInfo, &olo_armada_proto::PinUpdate)], width: f32, height: f32) -> Element {
        let stacked = width < 600.0;
        let row_h = if stacked { 2.0 * m::LABEL_ROW } else { m::LABEL_ROW } + m::TIGHT;
        let visible = updates.len().min(((height * 0.32 / row_h) as usize).max(1));
        let figure_w = f32::from(style::text_width("100%", style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + 2.0;
        let mut rows = div().flex().flex_col().w_full();
        if updates.len() > visible {
            rows = rows.px(px(m::STACK));
        }
        for (pin, update) in updates {
            let title = format!("{} · {}", pin.title, update.by);
            let note = update.note.as_deref().unwrap_or("");
            let figure = update.percent.map(|n| format!("{n}%")).unwrap_or_else(|| olo_kit::tr!("Updating…").to_owned());
            let bar = Self::progress_bar(&title, &figure, update.percent.map(|p| f32::from(p) / 100.0));
            let mut line = div().flex().flex_row().items_center().w_full().gap(px(m::STACK)).child(div().flex_1().min_w_0().child(StringView::new(title.clone()).height(m::LABEL_ROW).cut(true)));
            let detail = StringView::new(note.to_owned()).small(true).dim(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW).cut(true);
            let mut row = div().flex().flex_col().w_full().flex_shrink_0().h(px(row_h));
            if stacked {
                row = row.child(line);
                line = div().flex().flex_row().items_center().w_full().gap(px(m::STACK));
            }
            line = line.child(div().flex_1().min_w_0().child(detail)).child(div().w(px((width * 0.19).clamp(BAR_LEAST, 176.0))).flex_shrink_0().flex().child(bar));
            let mut value = div().w(px(figure_w)).flex_shrink_0().flex().justify_end();
            if update.percent.is_some() {
                value = value.child(StringView::new(figure).height(m::LABEL_ROW));
            }
            line = line.child(value);
            let tip = if note.is_empty() { title } else { format!("{title}\n{note}") };
            rows = rows.child(olo_kit::tip::on(row.child(line).into_element(), format!("pin update {}", pin.name), tip));
        }
        if updates.len() > visible {
            let h = visible as f32 * row_h + 4.0 + m::TIGHT;
            div().w_full().flex_shrink_0().h(px(h)).child(ScrollView::new(&self.updates).margin(m::TIGHT, 0.0).child(rows)).into_element()
        } else {
            rows.flex_shrink_0().into_element()
        }
    }

    /// The pane as the window was left: its tables sorted as the person had them.
    pub(crate) fn sorted(sorts: std::collections::BTreeMap<String, (String, bool)>) -> PinsPane {
        PinsPane { sorts, ..Default::default() }
    }

    fn table_sort_key(id: &str, host: &str, made: i64) -> String {
        format!("{id}\0{host}\0{made}")
    }

    /// Older windows saved only the list ID, pin/PROJECT/PIN/table-N.
    /// Bind each old choice to the first confirmed listing of its project.
    fn keep_table_sorts(&mut self, was: &HashMap<&str, &PinInfo>, now: &HashMap<&str, &PinInfo>) {
        let Some(tree) = &self.tree else { return };
        let here = format!("pin/{tree}/");
        let mut older = Vec::new();
        self.sorts.retain(|id, sort| {
            let Some(rest) = id.strip_prefix(&here) else { return true };
            let Some((name, table)) = rest.split_once('/') else { return false };
            if let Some((_, owner)) = table.split_once('\0') {
                let Some((host, made)) = owner.rsplit_once('\0') else { return false };
                return host != self.host || now.get(name).is_some_and(|pin| made.parse::<i64>().ok() == Some(pin.created_at));
            }
            if let Some(pin) = now.get(name).filter(|pin| was.get(name).is_none_or(|old| old.created_at == pin.created_at)) {
                older.push((Self::table_sort_key(id, &self.host, pin.created_at), sort.clone()));
            }
            false
        });
        for (id, sort) in older {
            self.sorts.entry(id).or_insert(sort);
        }
    }

    /// The text fields of the pins shown ([`ArmadaApp::edit_field`]): another project's may
    /// have the keyboard still, and what Edit pasted would go in one nobody sees.
    pub(crate) fn fields(&self) -> impl Iterator<Item = &Child<TextField>> {
        self.fields.iter().filter(|((of, _), _)| self.is_here(of)).map(|(_, field)| field).chain(self.find.iter().map(find::PinFind::field))
    }

    /// Whether `pin`'s Update Now is on its way.
    fn is_updating(&self, pin: &PinInfo) -> bool {
        pin.source.as_ref().is_some_and(|s| self.updating.contains(&(self.of(pin), s.set_at)))
    }
}

/// When a pin's source was asked of: on which connection, in which visit to the project
/// (`project_generation`), and after how many of the host's pushes (`Pushed::ask`).
#[derive(Clone)]
pub struct SourceAsked {
    from: std::sync::Weak<crate::transport::ArmadaConn>,
    project: u64,
    at: u64,
    set_at: i64,
}

#[derive(Clone)]
pub enum PinsMsg {
    Check(PinOf, String, bool),
    Choose(PinOf, String, String),
    /// A pin's button: the pin, the action it says, the grid row it is in (its grid's
    /// place in the pin, its key), and its id.
    Press {
        pin: PinOf,
        action: String,
        row: Option<(usize, String)>,
        button: String,
    },
    /// A `tick` block ticked or unticked: the pin, the tick's id and action, and the value
    /// the person gave it. A press of its own, sent with that value alone.
    Tick {
        pin: PinOf,
        id: String,
        action: String,
        on: bool,
    },
    /// The daemon's answer to press `serial` (`press::Local`): sent, with its receipt where
    /// it gave one; or refused in its words, its code first (none: the connection's
    /// trouble, said on the status line too). What became of it is said at its control.
    Sent {
        serial: u64,
        sent: Result<Option<olo_armada_proto::SendReceipt>, Option<(String, String)>>,
        /// Not sent, what may still be in the owner's folder of the files that went with it.
        left: pin_attach::FilesByBlock,
    },
    /// The person's Got It to what a pin asks of them.
    GotIt(PinOf, String),
    Remove(String),
    /// A pin's own menu, asked for over it (the right button): which pin, and where.
    Context(String, Point<Pixels>),
    /// Pins folded to their titles (`Some(true)`), opened (`Some(false)`) or let be as their
    /// views suggest (`None`): those named, or every pin where none is.
    Fold(Vec<String>, Option<bool>),
    /// A `section` block of a pin folded (true) or opened: the pin, the section's id.
    FoldSection(String, String, bool),
    /// The answer to one change on the board.
    Edited(u64, folds::Answer),
    Checked(folds::Checked),
    /// A width of a pin drawn for its agent (its ask), or why it wasn't (`pin_draw`).
    DrawnForAgent(u64, Result<olo_armada_proto::PinDrawnPicture, String>),
    /// A width of a pin drawn for its agent (its ask, its column) at a scale above 1× was a
    /// PNG of more bytes than are sent: drawn again at 1× (`pin_draw`).
    DrawnAgain(u64, f32, f32, usize),
    /// Where a pin sits, the person's choice: across the whole tab, or in the columns.
    Place(String, bool),
    /// A band (Resolved: `""`) folded (`true`) or opened, for the person.
    FoldBand(String, bool),
    /// The Comments pane shown at a pin's card (`Some`), or shown or put away (`None`);
    /// `true` to write in it, its field focused.
    ShowComments(Option<String>, bool),
    /// What is done in the Comments pane.
    Thread(comments::ThreadMsg),
    /// A pin resolved (`true`) or reopened.
    Resolve(String, bool),
    /// A link to a pin copied, as `[Title](pin:NAME)`.
    CopyLink(String),
    /// A pin's words copied as plain text.
    CopyText(String),
    /// What is done in Find's bar.
    Find(FindMsg),
    /// The changed pins timed together (each one's name, and which timing it is) have had
    /// their moment on screen.
    Glimpsed(Vec<(String, u64)>),
    /// A pin's table sorted by the person (its list's id): by the column of that title,
    /// and ascending; none, as its agent gave it.
    TableSorted(PinOf, String, Option<(String, bool)>),
    Typed(PinOf, String),
    Entered(PinOf, String),
    /// A pin's files saved, opened or shown (`pin_files`).
    Files(FilesMsg),
    /// A picture's bytes came, checked (by its SHA-256), or why not.
    Fetched(String, Result<Arc<Vec<u8>>, Failure>),
    /// A picture made at a device size, or why it couldn't be.
    Made(String, (u32, u32), Result<Arc<olo_kit::RenderImage>, String>),
    /// A picture's size (by its SHA-256) has rested.
    Rested(String, (u32, u32)),
    OpenPicture(Arc<olo_armada_proto::PinPicture>, String, String),
    /// A command block's Copy: its id, and its words.
    Copy((PinOf, usize, u64), String),
    /// A pin's source asked of, by the person (its menu): updated now (`Run`), paused,
    /// resumed, or stopped (`Off`, once Stop Updating's alert says so).
    Source(String, SourceAsk),
    /// Stop Updating…: its alert opened about the pin.
    StopUpdating(String),
    /// Stop Updating's alert answered: its serial, and whether Stop Updating was chosen.
    StopAnswered(u64, bool),
    /// The daemon's answer to a source's ask: the pin, what was asked, and when; its project's
    /// pins as they are now, or the refusal in its words (none: the connection's trouble,
    /// said on the status line).
    SourceAnswered {
        pin: PinOf,
        ask: SourceAsk,
        asked: SourceAsked,
        answer: Result<Vec<PinInfo>, Option<String>>,
    },
    /// An attach block's (`pin_attach`).
    Attach(crate::attachments::AttachMsg),
    /// A link to a place opened in a pin's words: the pin, where it goes as written (`#ID`,
    /// `pin:NAME`, `pin:NAME#ID`), and whether from the keyboard.
    Go(String, String, bool),
}

// (A view read with its data as every app draws it, and as the daemon says what its caps
// cut: one copy, in the protocol's crate.)
use olo_armada_proto::pin_view::{
    DEEPEST, MOST_BLOCKS, MOST_ITEM, MOST_LABEL, MOST_TABLE_ROWS, MOST_TEXT, bound_value, command_line, command_lines, left_out, prop, prop_flag, prop_number, prop_text, said, shown, unseen,
};

/// The most lines a command is high, scrolled past that.
const COMMAND_ROWS: usize = 12;

/// Whether `c` is a letter of a script written right to left. The kit draws a line's words
/// left to right, each in its own script's direction (it has no bidirectional ordering), so
/// a line that holds one doesn't read in the order it is copied.
fn right_to_left(c: char) -> bool {
    matches!(unicode_bidi::bidi_class(c), unicode_bidi::BidiClass::R | unicode_bidi::BidiClass::AL)
}

/// The widest a chart is drawn in a wide pin, in points.
const WIDE_CHART: f32 = 960.0;
/// The most a grid shows: rows, then "and N more"; columns.
const GRID_ROWS: usize = olo_armada_proto::pin_view::GRID_ROWS;
const GRID_COLUMNS: usize = olo_armada_proto::pin_view::GRID_COLUMNS;

/// Whether a grid's cell is its row's buttons: a button, or buttons alone.
fn is_buttons(cell: &Value) -> bool {
    let button = |b: &Value| b.get("type").and_then(Value::as_str) == Some("button");
    match cell {
        Value::Array(blocks) => !blocks.is_empty() && blocks.iter().all(button),
        other => button(other),
    }
}

/// The size of the words a grid's cell begins with, and whether they are monospaced; none
/// where it begins with anything else (a button, a picture, a chart) or holds nothing.
fn first_words(cell: &Value, set: words::Set) -> Option<(f32, bool)> {
    match cell {
        Value::Null => None,
        Value::Array(blocks) => blocks.first().and_then(|cell| first_words(cell, set)),
        Value::Object(map) => match map.get("type").and_then(Value::as_str) {
            None | Some("text") => Some((if prop_flag(cell, "small") { set.small } else { set.plain }, prop_flag(cell, "mono"))),
            Some(_) => None,
        },
        _ => Some((set.plain, false)),
    }
}

/// A `pictures` block's cell in a wide pin, and the least width two of a before-and-after
/// pair stand side by side in.
const PICTURE_CELL: f32 = 320.0;
const PAIR_BESIDE: f32 = 480.0;

/// How far a field's, a pop-up's or a figure's label is over it: a figure's line is a
/// control's, so the labels of a figure and a pop-up side by side are level (they were 3
/// pixels apart), and so are the figure and the pop-up's choice (B4). The rhythm's closest:
/// at 5 points, a figure's box stood 5.4 points under its label at 1.5×, crowded (B4's
/// pictures).
const LABEL_OVER: f32 = m::TIGHT;

impl ArmadaApp {
    /// Whether the host keeps the board ([`olo_armada_proto::PINS_BOARD`]): bands, where
    /// each pin sits and how it looks, and each person's own folds.
    pub(crate) fn pins_board_kept(&self) -> bool {
        self.conn.is_some() && self.status.as_ref().is_some_and(|s| s.pins >= olo_armada_proto::PINS_BOARD)
    }

    /// Whether the host keeps a thread of comments a pin ([`olo_armada_proto::PINS_COMMENTS`]).
    pub(crate) fn pins_comments_kept(&self) -> bool {
        self.conn.is_some() && self.status.as_ref().is_some_and(|s| s.pins >= olo_armada_proto::PINS_COMMENTS)
    }

    /// A cached pin can still be read while reconnecting. A command sent
    /// by name could reach another pin until this host confirms the list.
    fn pins_confirmed(&self) -> bool {
        !self.pins_pane.unsure && !self.leaving_host()
    }

    /// The pin `of` names, where it is one of those shown. What is pressed as the project
    /// changes, or as its pin is made again, is of the pin that was there.
    fn pin_here(&self, of: &PinOf) -> Option<&PinInfo> {
        self.pins.iter().find(|pin| self.pins_pane.is_of(of, pin))
    }

    /// The pin `of` names, where a press of it can go: not while its agent updates it, nor
    /// before the host has said that it is there still.
    fn pin_pressed(&self, of: &PinOf) -> Option<PinInfo> {
        self.pin_here(of).filter(|pin| pin.updating.is_none() && self.pins_confirmed()).cloned()
    }

    fn pin_owner_id(&self, pin: &PinInfo) -> Option<String> {
        self.agents.iter().find(|a| a.tree_id == pin.tree_id && a.handle == pin.owner).map(|a| a.agent_id.clone())
    }

    pub(crate) fn pins_message(&mut self, msg: PinsMsg, cx: &mut Cx<Self>) {
        match msg {
            PinsMsg::Typed(pin, id) => {
                // A reply clears only the fields that still hold what
                // went with its press. Later edits belong to the next one.
                for press in self.pins_pane.locals.values_mut().filter(|p| p.asking && p.of == pin) {
                    press.empties.retain(|field| *field != id);
                }
                if self.pins_pane.enter_hint.take().is_some() {
                    cx.invalidate();
                }
            }
            PinsMsg::Entered(pin, id) => {
                let Some(info) = self.pin_here(&pin) else { return };
                if !self.page_default() || self.pins_pane.sending_on(info).is_some() {
                    return;
                }
                let action = self.pins_pane.field_action(info, &id);
                if let Some(action) = action
                    && let Some(buttons) = self.pins_pane.buttons.get(&pin)
                    && let Some(press) = buttons.iter().find(|msg| matches!(msg, PinsMsg::Press { action: a, .. } if *a == action))
                {
                    self.pins_message(press.clone(), cx);
                } else {
                    self.pins_pane.enter_hint = Some((pin, id));
                    cx.invalidate();
                }
            }
            PinsMsg::TableSorted(pin, id, sort) => {
                if self.pin_here(&pin).is_none() {
                    return;
                }
                match sort {
                    Some(sort) => self.pins_pane.sorts.insert(id, sort),
                    None => self.pins_pane.sorts.remove(&id),
                };
                cx.invalidate();
            }
            PinsMsg::Files(msg) => self.pin_files_message(msg, cx),
            PinsMsg::Check(pin, id, on) => {
                self.pins_pane.checks.insert((pin, id), on);
                cx.invalidate();
            }
            PinsMsg::Choose(pin, id, chosen) => {
                self.pins_pane.seen.insert((pin.clone(), id.clone()), chosen.clone());
                self.pins_pane.choices.insert((pin, id), chosen);
                cx.invalidate();
            }
            PinsMsg::Press { pin: of, action, row, button } => {
                let Some(info) = self.pin_pressed(&of) else { return };
                self.pins_pane.enter_hint = None;
                let Some(tree_id) = self.active_tree.clone() else { return };
                let pin = info.name.clone();
                // What the pin's controls hold, by their ids: those it has now. (One its view
                // had before is kept with what was put in it, and nobody sees it.)
                let pane = &self.pins_pane;
                let controls = pane.controls(&info);
                let held = |id: &String| (of.clone(), id.clone());
                let mut values = serde_json::Map::new();
                // The fields it empties once it is sent.
                let mut empties = Vec::new();
                for (id, keeps) in &controls.fields {
                    if let Some(field) = pane.fields.get(&held(id)) {
                        values.insert(id.clone(), Value::String(field.read(cx).text().to_owned()));
                        empties.extend((!keeps).then(|| id.clone()));
                    }
                }
                for id in &controls.checks {
                    if let Some(on) = pane.checks.get(&held(id)) {
                        values.insert(id.clone(), Value::Bool(*on));
                    }
                }
                for (id, options) in &controls.selects {
                    if let Some(option) = pane.seen.get(&held(id)).filter(|seen| options.contains(*seen)) {
                        values.insert(id.clone(), Value::String(option.clone()));
                    }
                }
                let owner = info.owner.clone();
                let owner_id = self.pin_owner_id(&info);
                let Some(conn) = self.conn.clone() else {
                    self.say(olo_kit::tr!("Not connected to olo-armadad.").to_owned(), true, cx);
                    cx.invalidate();
                    return;
                };
                let (messenger, from) = (cx.messenger(), Arc::downgrade(&conn));
                let Some((grid, row)) = row else {
                    // (One press at a time a pin: pressed again, or another of its buttons,
                    // while one is on its way, nothing more is sent.)
                    if self.pins_pane.sending_on(&info).is_some() {
                        return;
                    }
                    // (What is attached to its blocks goes with it, checked again against the
                    // pin as it is shown now: what was held for another owner goes to nobody.)
                    let Ok(held) = self.press_files(&of, &controls.attachments, cx) else { return };
                    let serial = self.pins_pane.local_press(&info, &action, None, button, None, empties);
                    let files = self.files_pressed(serial, held);
                    let told = cx.messenger();
                    let file_id = owner_id.as_deref().and_then(|id| self.id_for_files(id));
                    let request = Request::PinAction {
                        tree_id: tree_id.clone(),
                        name: pin.clone(),
                        owner_id,
                        expected_created_at: Some(info.created_at),
                        action,
                        values: Value::Object(values),
                        attached: None,
                        grid: None,
                        ticked: None,
                    };
                    cx.work(
                        move || {
                            let mut request = request;
                            let mut left = pin_attach::FilesByBlock::new();
                            // (Its files put in the owner's folder first, by block: one that can't
                            // be sends none of the press.)
                            let put = match pin_attach::put_press_files(&conn, &tree_id, &owner, file_id.as_deref(), files, &told) {
                                Ok(put) => put,
                                Err((why, left)) => return (Err(Some((pin_attach::FILES_NOT_PUT.to_owned(), why))), left),
                            };
                            if let Request::PinAction { attached, .. } = &mut request {
                                attached.clone_from(&put);
                            }
                            let sent = match conn.call_reply(request) {
                                Ok(reply) if reply.ok => Ok(receipt_of(reply)),
                                Ok(reply) => {
                                    // (Refused: its files, put for it alone, taken away again.)
                                    left = pin_attach::take_press_files(&conn, &tree_id, file_id.as_deref(), put);
                                    Err(Some((reply.error_code.unwrap_or_default(), reply.error.unwrap_or_else(|| "daemon error".into()))))
                                }
                                Err(trouble) => {
                                    messenger.send(Msg::CallTrouble(from, trouble));
                                    Err(None)
                                }
                            };
                            (sent, left)
                        },
                        move |(sent, left)| Msg::Pins(PinsMsg::Sent { serial, sent, left }),
                    );
                    cx.invalidate();
                    return;
                };
                // (Pressed again before it was drawn off, two clicks in one frame: asked once.
                // A row's press stands from now, its buttons off; refused, or never answered,
                // the row stands as it was, said at its foot, and can be pressed again.)
                if self.pins_pane.row_press(&info, grid, &row).is_some_and(|at| self.pins_pane.stands(&info, &at, false)) {
                    return;
                }
                values.insert("row".into(), Value::String(row.clone()));
                let serial = self.pins_pane.local_press(&info, &action, Some((grid, row)), button, None, Vec::new());
                // (A row's press carries no files: they go with the pin's own buttons.)
                let request = Request::PinAction {
                    tree_id,
                    name: pin,
                    owner_id,
                    expected_created_at: Some(info.created_at),
                    action,
                    values: Value::Object(values),
                    attached: None,
                    grid: u32::try_from(grid).ok(),
                    ticked: None,
                };
                cx.work(move || send_press(&conn, request, &messenger, from), move |sent| Msg::Pins(PinsMsg::Sent { serial, sent, left: Default::default() }));
                cx.invalidate();
            }
            PinsMsg::Tick { pin, id, action, on } => {
                let Some(info) = self.pin_pressed(&pin) else { return };
                let Some(tree_id) = self.active_tree.clone() else { return };
                // (One press at a time a pin, as its buttons' are.)
                if self.pins_pane.sending_on(&info).is_some() {
                    return;
                }
                let pin = info.name.clone();
                let Some(conn) = self.conn.clone() else {
                    self.say(olo_kit::tr!("Not connected to olo-armadad.").to_owned(), true, cx);
                    cx.invalidate();
                    return;
                };
                // (The person's tick from the press till its agent acts on it: its host keeps
                // it, for every app.)
                let serial = self.pins_pane.local_press(&info, &action, None, format!("pin {pin} tick {id}"), Some(on), Vec::new());
                // (Its own value alone: a tick sends none of the pin's fields, as no form's
                // submit.)
                let values = serde_json::json!({ id: on });
                let (messenger, from) = (cx.messenger(), Arc::downgrade(&conn));
                // (Nor any file attached to the pin: those go with its own buttons.)
                let request = Request::PinAction {
                    tree_id,
                    name: pin,
                    owner_id: self.pin_owner_id(&info),
                    expected_created_at: Some(info.created_at),
                    action,
                    values,
                    attached: None,
                    grid: None,
                    ticked: Some(on),
                };
                cx.work(move || send_press(&conn, request, &messenger, from), move |sent| Msg::Pins(PinsMsg::Sent { serial, sent, left: Default::default() }));
                cx.invalidate();
            }
            PinsMsg::Sent { serial, sent, left } => {
                // (What went with it gone from its blocks; not sent, back on them, and why
                // said there: not at its button too. Its pin gone meanwhile, as well.)
                let went = sent.as_ref().map(|_| ()).map_err(Clone::clone);
                let said = self.press_files_ended(serial, &went, left, cx);
                let Some(own) = self.pins_pane.locals.get(&serial) else { return };
                let (of, empties) = (own.of.clone(), own.empties.clone());
                if said {
                    self.pins_pane.locals.remove(&serial);
                } else {
                    self.pins_pane.local_answered(serial, &sent, &self.pins);
                }
                // (Its fields' words went: emptied, but where the view says to keep them. Check
                // boxes and choices stay as they are; a row's press and a tick's send no field.
                // The pin's own, though another project's of its name is shown now.)
                if sent.is_ok() {
                    for id in empties {
                        if let Some(field) = self.pins_pane.fields.get(&(of.clone(), id)) {
                            field.update(cx, |f, cx| f.set_text("", cx));
                        }
                    }
                }
                cx.invalidate();
            }
            PinsMsg::GotIt(pin, id) => {
                if self.pin_here(&pin).and_then(|p| p.attention.as_ref()).is_some_and(|ask| ask.ask_id == id) {
                    self.edit_board(vec![pin.name], folds::Choice::GotIt(id), cx);
                }
            }
            PinsMsg::Fold(names, fold) => {
                if fold != Some(false) {
                    self.find_folded_over(find::Folding::Pins(&names));
                }
                if fold == Some(true) {
                    // (Open only as Find holds it: folded by letting it go, nothing to keep.)
                    match names.as_slice() {
                        [] => self.find_lets_go(),
                        [name] if self.pins_pane.let_go(name, None) => return cx.invalidate(),
                        _ => {}
                    }
                }
                // (Expand All Pins: the working ones, by name. A resolved one stays its line till
                // its own latch is pressed, and none named would be every pin to the host. All
                // of them opened at once, each is seen as it comes on screen.)
                if fold == Some(false) && names.is_empty() {
                    let working: Vec<String> = self.pins.iter().filter(|p| p.resolved.is_none()).map(|p| p.name.clone()).collect();
                    if !working.is_empty() {
                        self.fold_pins(working, fold, cx);
                    }
                    return;
                }
                // (A pin the person opens is looked at: what changed in it is seen.)
                if fold == Some(false) {
                    self.pins_seen(&names, cx);
                }
                self.fold_pins(names, fold, cx);
            }
            PinsMsg::FoldSection(pin, id, fold) => {
                if fold {
                    self.find_folded_over(find::Folding::Part(&pin, &id));
                    if self.pins_pane.let_go(&pin, Some(&id)) {
                        return cx.invalidate();
                    }
                }
                self.pins_pane.opened_here.remove(&(pin.clone(), id.clone()));
                // (Kept by the host where it keeps them: at once here, and its word, when it
                // comes, what every app shows. A host older would fold the whole pin: the
                // fold stays in this window. A list's, where its host keeps lists' too, and
                // where it has an id.)
                let list = self.pins.iter().find(|p| p.name == pin).is_none_or(|p| olo_armada_proto::pin_view::section_of(&p.view, &id).is_none());
                if !self.pins_pane.sections_kept || (list && !self.pins_pane.lists_kept) || id.starts_with(rows::LOCAL_FOLD) {
                    self.pins_pane.sections_here.insert((pin.clone(), id), fold);
                    self.part_folded(&pin);
                    cx.invalidate();
                    return;
                }
                self.edit_board(vec![pin.clone()], folds::Choice::Fold { id, mine: self.pins_board_kept(), fold: Some(fold) }, cx);
                self.part_folded(&pin);
            }
            PinsMsg::DrawnForAgent(ask, picture) => self.pin_drawn_here(ask, picture, cx),
            PinsMsg::DrawnAgain(ask, column, at, bytes) => self.pin_draw_again(ask, column, at, bytes, cx),
            PinsMsg::Edited(serial, answer) => self.board_answer(serial, answer, cx),
            PinsMsg::Checked(check) => self.board_checked(check, cx),
            PinsMsg::Place(pin, wide) => self.edit_board(vec![pin], folds::Choice::Width(wide), cx),
            PinsMsg::Fetched(sha256, got) => {
                self.pins_pane.pictures.fetched(&sha256, got);
                cx.invalidate();
            }
            PinsMsg::Made(sha256, device, img) => {
                self.pins_pane.pictures.made(&sha256, device, img);
                self.pins_pane.make_pictures(cx);
                cx.invalidate();
            }
            PinsMsg::Rested(sha256, device) => {
                self.pins_pane.pictures.rested(&sha256, device);
                self.pins_pane.make_pictures(cx);
            }
            PinsMsg::OpenPicture(pic, tree, title) => {
                if let Some(bytes) = self.pins_pane.pictures.bytes(&pic.sha256) {
                    self.open_pin_picture(pic, tree, title, bytes, cx);
                }
            }
            PinsMsg::Copy(id, words) => {
                self.pins_pane.copied = None;
                self.copy_then(words, cx, move |app, accepted, cx| {
                    if !accepted || app.pin_here(&id.0).is_none() {
                        return;
                    }
                    let id = Arc::new(id);
                    app.pins_pane.copied = Some(id.clone());
                    cx.after_do(COPIED_FOR, move |app: &mut Self, cx| {
                        if app.pins_pane.copied.take_if(|current| Arc::ptr_eq(current, &id)).is_some() {
                            cx.invalidate();
                        }
                    });
                    cx.invalidate();
                });
                cx.invalidate();
            }
            PinsMsg::Context(pin, at) => {
                let view = cx.view_ref();
                let Some(shown) = self.pins.iter().find(|p| p.name == pin) else { return };
                let of = self.pins_pane.of(shown);
                let wide = shown.is_wide();
                let folded = self.pins_pane.folded(shown);
                let resolved = shown.resolved.is_some();
                let paused = shown.source.as_ref().is_some_and(|s| s.paused_by.is_some());
                let set_at = shown.source.as_ref().map(|s| s.set_at);
                olo_kit::menu::context_menu(cx, self.pin_menu(&pin), at, move |command, wcx| {
                    let msg = match command {
                        "comment" => PinsMsg::ShowComments(Some(pin.clone()), true),
                        "fold" => PinsMsg::Fold(vec![pin.clone()], Some(!folded)),
                        "link" => PinsMsg::CopyLink(pin.clone()),
                        "text" => PinsMsg::CopyText(pin.clone()),
                        "resolve" => PinsMsg::Resolve(pin.clone(), !resolved),
                        "wide" => PinsMsg::Place(pin.clone(), !wide),
                        "update" => PinsMsg::Source(pin.clone(), SourceAsk::Run),
                        "pause" => PinsMsg::Source(pin.clone(), if paused { SourceAsk::Resume } else { SourceAsk::Pause }),
                        "stop" => PinsMsg::StopUpdating(pin.clone()),
                        "remove" => PinsMsg::Remove(pin.clone()),
                        _ => return,
                    };
                    let of = of.clone();
                    view.update(wcx, move |app, cx| {
                        let Some(pin) = app.pin_here(&of) else { return };
                        if matches!(msg, PinsMsg::Source(..) | PinsMsg::StopUpdating(_)) && pin.source.as_ref().map(|s| s.set_at) != set_at {
                            return;
                        }
                        app.message(Msg::Pins(msg), cx);
                    });
                });
            }
            PinsMsg::FoldBand(band, true) if self.find_lets_go_band(&band) => cx.invalidate(),
            PinsMsg::FoldBand(band, fold) => self.fold_band(band, fold, cx),
            PinsMsg::Find(msg) => self.find_message(msg, cx),
            PinsMsg::Glimpsed(timed) => {
                // (One that left the screen, or changed, was let go then, and its time with it.)
                self.glimpses_kept(cx);
                let glimpsed = &mut self.pins_pane.glimpsed;
                let seen: Vec<String> = timed.into_iter().filter(|(name, nth)| glimpsed.get(name).is_some_and(|g| g.nth == *nth)).map(|(name, _)| name).collect();
                for name in &seen {
                    glimpsed.remove(name);
                }
                self.pins_seen(&seen, cx);
            }
            PinsMsg::ShowComments(pin, write) => self.show_comments(pin, write, cx),
            PinsMsg::Thread(msg) => self.thread_message(msg, cx),
            PinsMsg::Resolve(pin, resolved) => {
                let who = resolved.then(|| olo_armada_proto::pin_board::PinResolved { by: self.config.user.handle.clone(), at: olo_armada_proto::now_ms() });
                self.edit_board(vec![pin], folds::Choice::Resolve(who), cx);
            }
            PinsMsg::CopyLink(pin) => {
                let Some(shown) = self.pins.iter().find(|p| p.name == pin) else { return };
                let link = olo_armada_proto::pin_view::links::to_pin(&shown.title, &shown.name);
                let of = self.pins_pane.of(shown);
                let said = olo_kit::tr!("Copied a link to the pin “{}”.", clean(&shown.title, MOST_LABEL));
                self.copy_and_say(link, said, cx, move |app| app.pin_here(&of).is_some());
            }
            PinsMsg::CopyText(pin) => {
                let Some(shown) = self.pins.iter().find(|p| p.name == pin) else { return };
                let text = board::pin_text(&self.pins_pane.words_shown(shown, &self.pins));
                let of = self.pins_pane.of(shown);
                let said = olo_kit::tr!("Copied the pin “{}” as text.", clean(&shown.title, MOST_LABEL));
                self.copy_and_say(text, said, cx, move |app| app.pin_here(&of).is_some());
            }
            PinsMsg::Remove(pin) => {
                if !self.pins_confirmed() {
                    return;
                }
                let Some(tree_id) = self.active_tree.clone() else { return };
                // (What was put in it goes with it once its host says it is gone, `pins_become`:
                // refused, the pin stays, and what is written in it.)
                let Some(title) = self.pins.iter().find(|p| p.name == pin).map(|p| &p.title) else { return };
                // (The pin of the save under way: the pins that come without it say where the
                // save is stopped, `pin_of_save_gone`. “Removed” came after those words, with
                // the host's answer, and took their place.)
                let said = if self.pin_save_will_say_gone(&pin, &tree_id) { String::new() } else { olo_kit::tr!("Removed “{}”. Its agent can pin it again.", title) };
                self.run_daemon_action(Request::PinRemove { tree_id, name: pin }, said, cx);
            }
            PinsMsg::Source(pin, ask) => self.ask_source(pin, ask, cx),
            PinsMsg::StopUpdating(pin) => self.stop_updating_alert(pin, cx),
            PinsMsg::StopAnswered(serial, stop) => {
                let Some(open) = self.pins_pane.stopping.take_if(|open| open.serial == serial) else { return };
                if stop && self.pin_here(&open.pin).and_then(|p| p.source.as_ref()).is_some_and(|s| s.set_at == open.set_at) {
                    self.ask_source(open.pin.name, SourceAsk::Off, cx);
                }
            }
            PinsMsg::SourceAnswered { pin, ask, asked, answer } => self.source_answered(&pin, &ask, &asked, answer, cx),
            PinsMsg::Attach(msg) => self.attach_message(msg, cx),
            PinsMsg::Go(from, target, keyboard) => self.pins_go(&from, &target, keyboard, cx),
        }
    }

    /// Pin `pin`'s own menu (asked for over it, the right button). Removing it is there: a
    /// link for it in every pin's frame was a standing button on something that needs
    /// nothing done. Where it sits is there too, off where the daemon is older than places;
    /// folding, where the daemon keeps it; and its updates, where its agent gave it a
    /// source: the person's to work, whoever's agent's it is, with what runs as the account
    /// said under Update Now (none where the daemon is older than sources: no pin has one).
    pub(crate) fn pin_menu(&self, pin: &str) -> Menu {
        let shown = self.pins.iter().find(|p| p.name == pin);
        let confirmed = shown.is_some() && self.pins_confirmed();
        let wide = shown.is_some_and(PinInfo::is_wide);
        let folded = shown.is_some_and(|p| self.pins_pane.folded(p));
        let resolved = shown.is_some_and(|p| p.resolved.is_some());
        let places = self.status.as_ref().is_some_and(|s| s.pins >= 1);
        let folds = self.status.as_ref().is_some_and(|s| s.pins >= olo_armada_proto::PINS_FOLD);
        // (Comment… first, its key beside it: what a person most often does to a pin.)
        let mut menu = Menu::new("Pin").item("Comment…", "comment").keyed_as("pins.comment").enabled(self.pins_comments_kept()).separator();
        if folds {
            menu = menu.item(if folded { "Expand" } else { "Collapse" }, "fold").keyed_as("pins.fold");
        }
        menu = menu
            .item("Copy Link", "link")
            .item("Copy as Text", "text")
            .separator()
            .item(if resolved { "Reopen Pin" } else { "Resolve Pin" }, "resolve")
            .enabled(confirmed && self.pins_board_kept())
            .separator()
            .item("Full Width", "wide")
            .keyed_as("pins.width")
            .checked(wide)
            .enabled(confirmed && places);
        if !places {
            let said = match self.connection_name() {
                crate::HostName::Here => olo_kit::tr!("Update Olo on this computer to place pins.").to_owned(),
                crate::HostName::Named(host) => olo_kit::tr!("Update Olo on {} to place pins.", host),
                crate::HostName::Unknown => olo_kit::tr!("Update Olo on the host to place pins.").to_owned(),
            };
            menu = menu.detail(said);
        }
        if let Some(source) = shown.and_then(|p| p.source.as_ref()) {
            let runs = olo_kit::tr!("Runs as {}: {}", source.set_by, source.command_said());
            let runs = if runs.chars().count() > MOST_RUNS_SAID { format!("{}…", runs.chars().take(MOST_RUNS_SAID - 1).collect::<String>().trim_end()) } else { runs };
            menu = menu
                .separator()
                .item("Update Now", "update")
                .enabled(confirmed && !shown.is_some_and(|p| self.pins_pane.is_updating(p)))
                .note(runs)
                .item(if source.paused_by.is_some() { "Resume Updates" } else { "Pause Updates" }, "pause")
                .enabled(confirmed)
                .item("Stop Updating…", "stop")
                .enabled(confirmed);
        }
        let mut menu = menu.separator().item("Remove Pin", "remove").enabled(confirmed);
        // (The keys as the menu bar shows them: a popup isn't given its commands' keys.)
        olo_kit::menu::resolve(std::slice::from_mut(&mut menu), true);
        menu
    }

    /// `ask` of pin `pin`'s source, on a worker: its answer comes as
    /// [`PinsMsg::SourceAnswered`]. Update Now's foot says it updates until then (one at a
    /// time a pin); its answer waits for the run, its deadline at most (30 s).
    fn ask_source(&mut self, pin: String, ask: SourceAsk, cx: &mut Cx<Self>) {
        if !self.pins_confirmed() {
            return;
        }
        let Some(info) = self.pins.iter().find(|p| p.name == pin) else { return };
        let Some(set_at) = info.source.as_ref().map(|s| s.set_at) else { return };
        let of = self.pins_pane.of(info);
        let Some(conn) = self.conn.clone() else {
            self.say(olo_kit::words::tr("Not connected to olo-armadad.").to_owned(), true, cx);
            return;
        };
        if matches!(ask, SourceAsk::Run) {
            if !self.pins_pane.updating.insert((of.clone(), set_at)) {
                return;
            }
            cx.invalidate();
        }
        let (messenger, from) = (cx.messenger(), Arc::downgrade(&conn));
        let asked = SourceAsked { from: from.clone(), project: self.project_generation, at: self.pushed.ask(), set_at };
        let request = Request::PinSource { tree_id: of.tree.clone(), name: pin, ask: ask.clone(), expected_created_at: Some(of.made), expected_set_at: Some(set_at) };
        cx.work(
            move || match conn.call_reply(request) {
                Ok(reply) if reply.ok => Ok(match reply.data {
                    Some(ResponseData::Pins(pins)) => pins,
                    _ => Vec::new(),
                }),
                Ok(reply) => Err(Some(reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into()))),
                Err(trouble) => {
                    messenger.send(Msg::CallTrouble(from, trouble));
                    Err(None)
                }
            },
            move |answer| Msg::Pins(PinsMsg::SourceAnswered { pin: of, ask, asked, answer }),
        );
    }

    /// The daemon's answer to `ask` of pin `pin`'s source, `asked` then: the project's pins as
    /// they were as it answered, unless the host has told them since, and what came of it said
    /// on the status line (a refusal in the daemon's words) while its pin is there. Once the
    /// person has left the project it is of nothing shown, though they are back in it.
    fn source_answered(&mut self, pin: &PinOf, ask: &SourceAsk, asked: &SourceAsked, answer: Result<Vec<PinInfo>, Option<String>>, cx: &mut Cx<Self>) {
        if matches!(ask, SourceAsk::Run) {
            self.pins_pane.updating.remove(&(pin.clone(), asked.set_at));
        }
        cx.invalidate();
        if asked.project != self.project_generation || !self.still_connected_by(&asked.from) {
            return;
        }
        let Some(current) = self.pin_here(pin) else { return };
        if current.source.as_ref().map(|s| s.set_at) != Some(asked.set_at) && !(matches!(ask, SourceAsk::Off) && current.source.is_none() && answer.is_ok()) {
            return;
        }
        if let Ok(pins) = &answer
            && !pins.is_empty()
            && !self.pushed.pins_since(asked.at)
        {
            self.pins_came(pins.clone(), cx);
            self.pushed.pins_loaded(asked.at);
        }
        if self.pin_here(pin).is_none() {
            return;
        }
        let pins = match answer {
            Ok(pins) => pins,
            Err(Some(why)) => return self.say(why, true, cx),
            Err(None) => return,
        };
        let Some(info) = pins.iter().find(|p| self.pins_pane.is_of(pin, p)) else { return };
        let expected = (!matches!(ask, SourceAsk::Off)).then_some(asked.set_at);
        if info.source.as_ref().map(|s| s.set_at) != expected {
            return;
        }
        let title = clean(&info.title, MOST_LABEL);
        let (said, failed) = match ask {
            SourceAsk::Run => match info.source_state.as_ref().filter(|s| s.failing_since.is_some()).and_then(|s| s.failed.clone()) {
                Some(why) => (olo_kit::tr!("“{}” couldn’t update: {}", title, why), true),
                None => (olo_kit::tr!("“{}” is up to date.", title), false),
            },
            SourceAsk::Pause => (olo_kit::tr!("“{}” no longer updates itself, until its updates are resumed.", title), false),
            SourceAsk::Resume => (olo_kit::tr!("“{}” updates itself again.", title), false),
            SourceAsk::Off => (olo_kit::tr!("“{}” no longer updates itself.", title), false),
            _ => return,
        };
        self.say(said, failed, cx);
    }

    /// Stop Updating's alert about pin `pin`: what stops, its command in full, and that the
    /// pin stays; Stop Updating and Cancel, Cancel the default and Escape's.
    fn stop_updating_alert(&mut self, pin: String, cx: &mut Cx<Self>) {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(info) = self.pins.iter().find(|p| p.name == pin) else { return };
        let Some(source) = info.source.as_ref() else { return };
        let (of, set_at, said) = (self.pins_pane.of(info), source.set_at, stop_updating_said(&clean(&info.title, MOST_LABEL), source));
        self.stop_updating_left(cx);
        let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let to = cx.messenger();
        // (Cancel last: the default, Return's and Escape's; Stop Updating never the default.)
        let window = olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &said, &["Stop Updating", "Cancel"], move |choice, _| {
            to.send(Msg::Pins(PinsMsg::StopAnswered(serial, *choice == Some(0))));
        });
        self.pins_pane.stopping = Some(Stopping {
            serial,
            pin: of,
            set_at,
            window,
            #[cfg(test)]
            said,
        });
    }

    /// Stop Updating's alert put away unanswered, where it is open.
    pub(crate) fn stop_updating_left(&mut self, cx: &mut Cx<Self>) {
        if let Some(window) = self.pins_pane.stopping.take().and_then(|open| open.window)
            && window.is_open(cx)
        {
            window.close(cx);
        }
    }

    /// The pins as the daemon has them now, told by it or listed: [`Self::pins_replaced`],
    /// and a save whose pin is not among them says so (`pin_of_save_gone`).
    pub(crate) fn pins_came(&mut self, pins: Vec<PinInfo>, cx: &mut Cx<Self>) {
        self.pins_read(pins, None, cx);
    }

    fn pins_read(&mut self, mut pins: Vec<PinInfo>, checked_through: Option<u64>, cx: &mut Cx<Self>) {
        // (One Find holds open, taken away: held no more. As the window comes back it has no
        // pins yet, and that one is still to come; after a listing whose pins couldn't be read
        // it has none either, and had those before.)
        let last = self.pins_pane.folds_of.as_ref().unwrap_or(&self.pins);
        let was_here = self.pins_pane.find_held_pin().is_some_and(|name| last.iter().any(|p| p.name == name));
        self.board_arrived(&mut pins, checked_through, cx);
        self.pins_become(pins, true, cx);
        if was_here {
            self.find_held_kept();
        }
        self.changed_seen(cx);
        self.pin_of_save_gone(cx);
    }

    /// The window's pins become `pins`: what is kept for them that they no longer name let
    /// go (pictures not shown, rows pressed on a pin set again since, the commands of pins
    /// gone); a picture that couldn't be fetched for the connection's trouble, or on a
    /// connection since let go, asked for again. Called by itself for a listing whose pins
    /// the host failed to read: it shows none, and says nothing of a pin removed.
    pub(crate) fn pins_replaced(&mut self, pins: Vec<PinInfo>, cx: &mut Cx<Self>) {
        self.pins_become(pins, false, cx);
    }

    /// [`Self::pins_replaced`]; `came`: as the host has them, so that a pin not among them is
    /// gone, and a fold of one that this window keeps goes with it.
    fn pins_become(&mut self, pins: Vec<PinInfo>, came: bool, cx: &mut Cx<Self>) {
        self.pane_knows_host();
        self.pins_pane.unsure = !came;
        self.pins_pane.buttons.clear();
        let was = std::mem::replace(&mut self.pins, pins);
        if came && self.pins_pane.stopping.as_ref().is_some_and(|open| self.pin_here(&open.pin).and_then(|p| p.source.as_ref()).is_none_or(|s| s.set_at != open.set_at)) {
            self.stop_updating_left(cx);
        }
        let pins = &self.pins;
        let (then, now) = (folds::by_name(&was), folds::by_name(pins));
        self.pins_pane.changes.retain(|name, _| now.contains_key(name.as_str()));
        // (Another pin's words hold a link to a place only while there is one.)
        let parts = |p: &PinInfo| olo_armada_proto::pin_view::section_ids(&p.view);
        let same_places = |pin: &PinInfo| then.get(pin.name.as_str()).is_some_and(|was| was.view == pin.view || parts(was) == parts(pin));
        if was.len() != pins.len() || !pins.iter().all(same_places) {
            self.pins_pane.places += 1;
        }
        let mut changed = HashSet::new();
        for pin in pins {
            // (Its pictures by their keys and their bytes, as its host tells a change: sent
            // again, the same picture is another item.)
            let repainted = |was: &PinInfo| was.pictures.iter().map(|p| (&p.key, &p.sha256)).ne(pin.pictures.iter().map(|p| (&p.key, &p.sha256)));
            let was = then.get(pin.name.as_str());
            if was.is_none_or(|was| {
                was.created_at != pin.created_at || was.title != pin.title || was.kind != pin.kind || was.view != pin.view || was.data != pin.data || was.files != pin.files || repainted(was)
            }) {
                *self.pins_pane.changes.entry(pin.name.clone()).or_default() += 1;
                changed.insert(pin.name.clone());
            }
            if was.is_some_and(|was| was.created_at != pin.created_at || was.folds != pin.folds || was.person_folds != pin.person_folds) {
                self.pins_pane.folds += 1;
            }
        }
        if came {
            // (Since the pins the folds are of, where a listing without any came between.)
            let last = self.pins_pane.folds_of.take();
            let last = last.as_deref().map(folds::by_name);
            let before = last.as_ref().unwrap_or(&then);
            self.pins_pane.folds_placed(before, &now, &changed);
            self.pins_pane.keep_table_sorts(before, &now);
            // (And what was put in it, its presses with that. A listing that failed removes none.)
            self.pins_pane.forms_kept(pins);
            self.pins_pane.locals_settled(pins);
        }
        let named: Vec<(&str, &str)> = pins.iter().flat_map(|p| p.pictures.iter().map(|pic| (pic.sha256.as_str(), pic.item_id.as_str()))).collect();
        self.pins_pane.pictures.keep(&named, self.pins_pane.link);
        self.pins_pane.commands.retain(|(of, _), _| now.contains_key(of.as_str()));
        self.pins_pane.times.retain(|(of, _, _), _| now.contains_key(of.as_str()));
        self.pins_pane.link_views.retain(|(of, _, _), _| now.contains_key(of.as_str()));
        // Only a successful listing can tell us that the host removed
        // a pin or changed who will receive its attachments.
        if came {
            self.check_comment_pin(cx);
            self.attached_kept(cx);
        } else if self.pins_pane.folds_of.is_none() {
            self.pins_pane.folds_of = Some(was);
        }
        self.find_kept();
    }

    /// Whether the Pins tab is in front, in the window the person is using.
    fn pins_in_front(&self, cx: &Cx<Self>) -> bool {
        !self.helm.active && self.tab == MainTab::Pins && cx.is_window_active()
    }

    /// Whether the board is: the tab in front, with the Comments pane not in the board's place.
    fn board_in_front(&self, cx: &Cx<Self>) -> bool {
        self.pins_in_front(cx) && !(self.pins_pane.comments.shown && self.pins_pane.comments.alone) && !self.messages_instead(crate::message_row::MessageFrom::Pins)
    }

    /// The Pins tab came in front, in the window the person is using: the pins it shows are
    /// seen once they have shown a moment, and the notes about its pins go.
    pub(crate) fn pins_looked(&mut self, cx: &mut Cx<Self>) {
        if self.pins_in_front(cx) {
            self.changed_seen(cx);
            self.arrivals_seen(MainTab::Pins, cx);
        }
    }

    /// The pins the person hasn't seen as they are, as the host says now.
    pub(crate) fn pins_new(&mut self, unseen: Vec<PinNew>, cx: &mut Cx<Self>) {
        let list = self.activity.asks;
        let told = &mut self.pins_pane.told_seen;
        told.retain(|t| t.heard.is_none_or(|last| list <= last));
        // (Told of, but for a change the list counts that came after the pin was drawn so.)
        let drawn = |t: &Told, name: &str| t.to.iter().find(|c| c.name == name).map(|c| c.to);
        let told = |p: &PinNew| p.seqs.iter().all(|seq| told.iter().any(|t| p.counted_to.is_none_or(|to| drawn(t, &p.name) >= Some(to)) && t.pins.iter().any(|p| p.seqs.contains(seq))));
        self.pins_pane.marks = unseen.into_iter().filter(|p| !told(p)).map(|p| (p.name.clone(), p)).collect();
        self.pins_pane.glimpsed.retain(|_, glimpse| !glimpse.refused);
        self.pins_looked(cx);
    }

    /// Pins `names` seen by the person as they are: their dots go, here at once and on the
    /// host for every app of theirs. (Activity's own count, of the same items, follows when
    /// its list comes again.) With no host to tell, they stay.
    fn pins_seen(&mut self, names: &[String], cx: &mut Cx<Self>) {
        if self.conn.is_none() || self.activity.tree_id.is_none() {
            return;
        }
        // (None marked, the app stays free to be upgraded: nothing is begun.)
        if !names.iter().any(|name| self.pins_pane.marks.get(name).is_some_and(|p| !p.seqs.is_empty())) {
            return;
        }
        let Some(under_way) = crate::activity_marks::UnderWay::begin() else { return };
        // (One not shown as changed yet keeps its dot: its host marks what is shown of it.)
        let seen = |name: &String| if self.pin_behind(name) { self.pins_pane.marks.get(name).cloned() } else { self.pins_pane.marks.remove(name) };
        let pins: Vec<PinNew> = names.iter().filter_map(seen).collect();
        let seqs: Vec<u64> = pins.iter().flat_map(|p| p.seqs.iter().copied()).collect();
        if !seqs.is_empty() {
            self.pins_pane.tellings += 1;
            let nth = self.pins_pane.tellings;
            let to: Vec<PinCounted> = self.pins.iter().filter(|p| names.contains(&p.name)).filter_map(|p| Some(PinCounted { name: p.name.clone(), to: p.counted_to? })).collect();
            self.pins_pane.told_seen.push(Told { nth, pins, to: to.clone(), heard: None });
            self.activity_mark_seen(seqs, to, Some(crate::activity_tab::PinsSeen::AgentPins(nth)), under_way, cx);
            cx.invalidate();
        }
    }

    /// Whether pin `name` is among the project's, with no dot.
    pub(crate) fn pin_shows_seen(&self, name: &str) -> bool {
        !self.pins_pane.marks.contains_key(name) && self.pins.iter().any(|p| p.name == name)
    }

    /// The host's answer to the `nth` telling of pins seen: heard, a list of news asked for
    /// from now on has none of theirs that isn't newer; refused, or never there, their dots
    /// are back.
    pub(crate) fn pins_told(&mut self, nth: u64, heard: bool, cx: &mut Cx<Self>) {
        let Some(at) = self.pins_pane.told_seen.iter().position(|t| t.nth == nth) else { return };
        if heard && self.activity.asking {
            self.pins_pane.told_seen[at].heard = Some(self.activity.asks);
            return;
        }
        let told = self.pins_pane.told_seen.remove(at);
        if heard {
            return;
        }
        for new in told.pins {
            if self.pins.iter().any(|p| p.name == new.name) && !self.pins_pane.marks.contains_key(&new.name) {
                self.pins_pane.glimpses += 1;
                let glimpse = Glimpse { seqs: new.seqs.clone(), to: self.pin_counted_to(&new.name), changes: self.pins_pane.changes_of(&new.name), nth: self.pins_pane.glimpses, refused: true };
                self.pins_pane.glimpsed.insert(new.name.clone(), glimpse);
                self.pins_pane.marks.insert(new.name.clone(), new);
            }
        }
        cx.invalidate();
    }

    /// `n` pins the person hasn't seen, so the sidebar counts that many.
    #[cfg(test)]
    pub(crate) fn unseen_pins(&mut self, n: u64) {
        let pin = |i: u64| serde_json::from_value(serde_json::json!({ "tree_id": "t", "name": format!("pin-{i}"), "title": "Pin", "owner": "a", "created_at": 1, "updated_at": 1, "data_updated_at": 1 })).unwrap();
        self.pins = (1..=n).map(pin).collect();
        self.pins_pane.marks = self.pins.iter().zip(1..).map(|(p, seq)| (p.name.clone(), PinNew { name: p.name.clone(), added: true, seqs: vec![seq], counted_to: None })).collect();
    }

    /// How many pins have a dot: the "2 changed" of the tab's head, and the sidebar's count.
    pub(crate) fn pins_changed(&self) -> usize {
        self.pins.iter().filter(|p| self.pins_pane.marks.contains_key(&p.name)).count()
    }

    /// A link to a place opened in pin `from`'s words: the pin it names (`pin:NAME`, else
    /// `from` itself) opened, and the section it names (`#ID`) with what is folded over it, as
    /// the person's own folds; and it brought into view, a visit of the window's history as a
    /// pin's note pressed is. Opened from the `keyboard`, its latch has the keyboard. A pin or
    /// a section gone since the link was drawn is nowhere to go.
    fn pins_go(&mut self, from: &str, target: &str, keyboard: bool, cx: &mut Cx<Self>) {
        use olo_armada_proto::pin_view::{items_of, shows, way_to};
        let (pin, part) = match target.split_once('#') {
            Some((pin, part)) => (pin, Some(part)),
            None => (target, None),
        };
        let pin = pin.strip_prefix("pin:").unwrap_or(from);
        let Some(info) = self.pins.iter().find(|p| p.name == pin) else { return };
        let way = part.map(|part| way_to(&info.view, part)).unwrap_or_default();
        let Some(to) = part.map_or(Some(None), |_| way.last().map(|to| Some(*to))) else { return };
        let is_section = |block: &Value| block.get("type").and_then(Value::as_str) == Some("section");
        // (A list's fold is of its items past its `show`: folded till the person opens it.)
        let listed = to.filter(|to| !is_section(to)).map(|list| shows(list).is_some_and(|n| n < items_of(list, Some(&info.data), "items").len()));
        let folded: Vec<String> = way
            .iter()
            .filter(|block| if is_section(block) { self.pins_pane.own_section_folded(info, block) } else { listed == Some(true) && self.pins_pane.own_list_folded(info, block).1 })
            .filter_map(|block| Some(block.get("id")?.as_str()?.to_owned()))
            .collect();
        let whole = self.pins_pane.own_folded(info);
        let (pin, part) = (pin.to_owned(), part.map(str::to_owned));
        self.open_for_me(&pin, whole, folded, cx);
        self.pin_reveal(pin.clone(), cx);
        let latch = keyboard.then(olo_kit::FocusHandle::new);
        if let Some(latch) = &latch {
            latch.focus(cx);
        }
        // (A list with nothing folded has no latch: its pin's.)
        self.pins_pane.landing = Some(Landing { pin, seeks: Rc::new(std::cell::Cell::new(part.is_some())), latch_of: part.clone().filter(|_| listed != Some(false)), part, latch });
    }

    /// Another project's pins: nothing of this one's is new, nor seen, nor gone to by a link.
    pub(crate) fn pins_new_gone(&mut self) {
        self.pins_pane.landing = None;
        self.pins_pane.marks.clear();
        self.pins_pane.glimpsed.clear();
        self.pins_pane.told_seen.clear();
    }

    /// Pin `pin` (`whole`) and its sections and lists `parts`, opened for the person by a link
    /// or by Find: their own folds, kept by the host. Where it keeps only everybody's, it is
    /// told nothing ([`PinsPane::opened_here`]).
    pub(super) fn open_for_me(&mut self, pin: &str, whole: bool, parts: Vec<String>, cx: &mut Cx<Self>) {
        if !self.pins_board_kept() {
            let parts = whole.then(String::new).into_iter().chain(parts);
            self.pins_pane.opened_here.extend(parts.map(|part| (pin.to_owned(), part)));
            self.part_folded(pin);
            return cx.invalidate();
        }
        if whole {
            self.fold_pins(vec![pin.to_owned()], Some(false), cx);
        }
        for part in parts {
            self.pins_message(PinsMsg::FoldSection(pin.to_owned(), part, false), cx);
        }
    }

    /// Pins `names` (none: all) folded to their titles, opened, or let be as their agents
    /// have them, for the person: at once here, and kept for them by the host.
    fn fold_pins(&mut self, names: Vec<String>, fold: Option<bool>, cx: &mut Cx<Self>) {
        if !self.pins_pane.opened_here.is_empty() {
            let selected = folds::selected(&names);
            self.pins_pane.opened_here.retain(|(pin, part)| !part.is_empty() || !selected(pin));
        }
        self.edit_board(names, folds::Choice::Fold { id: String::new(), mine: self.pins_board_kept(), fold }, cx);
    }

    /// Whether pin `name` shows on the tab now: unfolded by this person, its band too (one
    /// Find holds open for a moment isn't), and some of it in the scroller's view.
    fn pin_on_screen(&self, name: &str) -> bool {
        let Some(&(at, high)) = self.pins_pane.placed.get(name) else { return false };
        let Some(pin) = self.pins.iter().find(|p| p.name == name) else { return false };
        let scroll = &self.pins_pane.scroll;
        let top = -f32::from(scroll.offset().y);
        let bottom = top + f32::from(scroll.bounds().size.height);
        !self.pins_pane.own_folded(pin) && !board::band_of(pin).is_some_and(|b| self.band_folded(&b)) && at < bottom && at + high > top
    }

    /// Each changed pin now on screen is timed: its dot goes once it has been there
    /// [`SEEN_FOR`] (the design's "on screen and unfolded for a moment"), all of that time and
    /// with the same changes ([`Self::glimpses_kept`]). One not shown as changed yet is timed
    /// from when it is.
    pub(super) fn changed_seen(&mut self, cx: &mut Cx<Self>) {
        self.glimpses_kept(cx);
        // (With no host to tell, nothing is timed: its dot goes once there is.)
        if self.conn.is_none() || !self.board_in_front(cx) {
            return;
        }
        let showing: Vec<String> = self.pins_pane.marks.keys().filter(|name| !self.pins_pane.glimpsed.contains_key(*name) && self.pin_on_screen(name) && !self.pin_behind(name)).cloned().collect();
        #[cfg(not(test))]
        let wait = SEEN_FOR;
        #[cfg(test)]
        let wait = self.pins_pane.seen_for.unwrap_or(SEEN_FOR);
        if !showing.is_empty() {
            let mut timed = Vec::with_capacity(showing.len());
            for name in showing {
                self.pins_pane.glimpses += 1;
                let glimpse =
                    Glimpse { seqs: self.pins_pane.marks[&name].seqs.clone(), to: self.pin_counted_to(&name), changes: self.pins_pane.changes_of(&name), nth: self.pins_pane.glimpses, refused: false };
                timed.push((name.clone(), glimpse.nth));
                self.pins_pane.glimpsed.insert(name, glimpse);
            }
            #[cfg(test)]
            if let Some(moments) = &mut self.pins_pane.moments {
                moments.push_back(PinsMsg::Glimpsed(timed));
                return;
            }
            cx.after(wait, Msg::Pins(PinsMsg::Glimpsed(timed)));
        }
    }

    /// A pin being timed that is out of sight now (scrolled away, folded, its tab or its window
    /// left, the board behind the Comments pane), or that changed again, is timed no more: it
    /// starts anew where it comes back. Asked after each message, and as the board scrolls or
    /// is laid out.
    pub(crate) fn glimpses_kept(&mut self, cx: &Cx<Self>) {
        if self.pins_pane.glimpsed.is_empty() {
            return;
        }
        let front = self.board_in_front(cx);
        let mut timed = std::mem::take(&mut self.pins_pane.glimpsed);
        let same =
            |name: &str, was: &Glimpse| self.pins_pane.changes_of(name) == was.changes && self.pin_counted_to(name) <= was.to && self.pins_pane.marks.get(name).is_some_and(|m| m.seqs == was.seqs);
        timed.retain(|name, glimpse| front && self.pin_on_screen(name) && same(name, glimpse));
        self.pins_pane.glimpsed = timed;
    }

    /// How far pin `name`'s changes go that its host counts, as it is here.
    fn pin_counted_to(&self, name: &str) -> Option<u64> {
        self.pins.iter().find(|p| p.name == name)?.counted_to
    }

    /// Whether pin `name` is here as it was before the last of what Activity's list says is new
    /// of it: its host pushes a pin changed up to a second after it lists the change.
    fn pin_behind(&self, name: &str) -> bool {
        let new = self.pins_pane.marks.get(name).and_then(|new| new.counted_to);
        self.pin_counted_to(name).zip(new).is_some_and(|(here, new)| here < new)
    }

    /// The top of the selected pin relative to the visible part of the tab.
    pub(super) fn pin_offset(&self) -> Option<f32> {
        self.pins_pane.anchor_top.map(|top| f32::from(top + self.pins_pane.scroll.offset().y))
    }

    pub(super) fn restore_pin(&mut self, name: String, offset: Option<f32>, cx: &mut Cx<Self>) {
        self.pin_asked_for(name, cx);
        self.pins_pane.restore_offset = offset;
    }

    /// Pin `name` brought into view on the Pins tab, once it is next laid out: its band
    /// opened, and the board back where the Comments pane has its place.
    pub(crate) fn pin_reveal(&mut self, name: String, cx: &mut Cx<Self>) {
        self.board_back(cx);
        let band = self.pins.iter().find(|p| p.name == name).and_then(board::band_of);
        if let Some(band) = band
            && self.band_folded(&band)
        {
            self.fold_band(band, false, cx);
        }
        self.pin_asked_for(name, cx);
    }

    fn pin_asked_for(&mut self, name: String, cx: &mut Cx<Self>) {
        self.pins_pane.anchor_top = None;
        self.pins_pane.restore_offset = None;
        self.navigation.mark_pin(self.pins.iter().find(|p| p.name == name));
        self.pins_pane.reveal = Some(name);
        self.pins_pane.landing = None;
        self.pins_pane.reveals += 1;
        cx.invalidate();
    }

    /// Where pin `name` was laid out (in the window): brought into view in the tab's
    /// scroller where it doesn't show already, in its middle, or, taller than it, from its
    /// title. Not where a link went to a part of it, which is brought there itself.
    fn pin_laid_out(&mut self, name: &str, b: &Bounds<Pixels>, cx: &mut Cx<Self>) {
        let scroll = &self.pins_pane.scroll;
        let at = f32::from(b.origin.y - scroll.bounds().origin.y - scroll.offset().y);
        self.pins_pane.placed.insert(name.to_owned(), (at, f32::from(b.size.height)));
        self.changed_seen(cx);
        if self.pins_pane.reveal.as_deref() != Some(name) {
            return;
        }
        self.pins_pane.reveal = None;
        let scroll = &self.pins_pane.scroll;
        // (Its place in what scrolls: where it is less where the scroller is and how far it
        // is scrolled.)
        let top = b.origin.y - scroll.bounds().origin.y - scroll.offset().y;
        self.pins_pane.anchor_top = Some(top);
        if let Some(y) = self.pins_pane.restore_offset.take() {
            scroll.set_offset_once_laid_out(cx, olo_kit::point(px(0.), px(y) - top));
        } else if self.pins_pane.landing.as_ref().is_none_or(|l| l.part.is_none()) {
            scroll.reveal_in_middle(cx, top, top + b.size.height);
        }
    }

    /// Whether the Comments pane is shown, and whether it stands beside the board (where the
    /// board keeps [`comments::BOARD_LEAST`] of the page's `width`) or in its place.
    fn comments_beside(&self, width: f32) -> (bool, bool) {
        let shown = self.pins_comments_kept() && self.pins_pane.comments.shown;
        (shown, shown && width - comments::PANE_W - comments::PANE_GAP >= comments::BOARD_LEAST)
    }

    /// How wide the board is on a page `width` across, and what is over and under it: beside
    /// the Comments pane, less the pane and its gap. None where the pane has its place.
    pub(crate) fn board_width(&self, width: f32) -> Option<f32> {
        match self.comments_beside(width) {
            (true, false) => None,
            (true, true) => Some(width - comments::PANE_W - comments::PANE_GAP),
            (false, _) => Some(width),
        }
    }

    /// The tab: its head across it; under it Find's bar, what is updating, the board and the
    /// message bar (`bar`, with what is over it, how tall they are, and whether that takes the
    /// board's place; where there is room for one), one over another,
    /// and beside them the Comments pane, to the tab's foot. Where that would leave the board
    /// too narrow, the pane alone, with the way back.
    pub(crate) fn build_pins_tab(&mut self, cx: &mut Cx<Self>, bar: Option<(Element, f32, bool)>, avail_w: f32, avail_h: f32) -> Element {
        // (Drawn for this person: a pause of theirs is "by you".)
        self.pins_pane.keys.clear();
        self.pane_knows_host();
        self.resume_board(cx);
        // (One default button to a window: a comment's while it is being written.)
        self.pins_pane.defaults_held = !self.page_default() || self.comment_written(cx);
        // (A first check of each recorded file, on a worker: a walk of the pins' files as
        // the tab is drawn, and nothing more once each is checked.)
        let files = self.pin_file_keys(self.pins.iter());
        self.check_saved_paths(files, false, cx);
        self.pin_files_known();
        let width = avail_w - self.page_insets();
        let (comments_shown, beside) = self.comments_beside(width);
        self.pins_pane.comments.alone = comments_shown && !beside;
        let pane_h = avail_h - m::CONTROL_HEIGHT - m::STACK;
        let mut head = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().h(px(m::CONTROL_HEIGHT)).flex_shrink_0();
        if comments_shown && !beside {
            head = head.child(ArrowButton::back("Show Pins").on_click(cx.msg(Msg::Pins(PinsMsg::ShowComments(None, false))))).child(StringView::new("Comments").bold(true).height(m::LABEL_ROW));
            let pane = self.comments_pane(cx, width, pane_h);
            // (The board isn't on screen, nor are its pins.)
            self.pins_pane.glimpsed.clear();
            // (Escape goes back too, where nothing with the keyboard takes it.)
            let back = cx.msg::<olo_kit::KeyDownEvent>(Msg::Pins(PinsMsg::ShowComments(None, false)));
            return div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(m::STACK))
                .on_window_key_down(move |e: &olo_kit::KeyDownEvent, wcx| {
                    if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                        wcx.stop_propagation();
                        back(e, wcx);
                    }
                })
                .child(head)
                .child(div().flex_1().min_h_0().w_full().child(pane))
                .into_element();
        }
        if self.back_in_page() {
            head = head.child(ArrowButton::back("Show Agents").on_click(cx.msg(Msg::ShowSidebar)));
        }
        let known = self.conn.is_some() && self.status.as_ref().is_some_and(|s| s.pins >= olo_armada_proto::PINS_UPDATING);
        head = head.child(StringView::new("Agent Pins").bold(true).height(m::LABEL_ROW));
        // (One quiet line of counts, each part only where it isn't none: "32 pins · 2 changed
        // · 1 updating". Narrow, whole parts go from its end.)
        if !self.pins.is_empty() {
            let mut parts = vec![olo_kit::words::count(self.pins.len() as u64, "1 pin", "{n} pins")];
            let changed = self.pins_changed();
            if changed > 0 {
                parts.push(olo_kit::words::count(changed as u64, "1 changed", "{n} changed"));
            }
            let updating = self.pins.iter().filter(|p| p.updating.is_some()).count();
            if known && updating > 0 {
                parts.push(olo_kit::words::count(updating as u64, "1 updating", "{n} updating"));
            }
            head = head.child(div().flex_1().min_w_0().pl(px(m::TIGHT)).child(head_line(parts)));
        } else {
            head = head.child(div().flex_1());
        }
        if self.pins_pane.comments_kept {
            let me = self.reader_here();
            let new: usize = self.pins.iter().filter_map(|p| p.thread.as_ref().filter(|t| t.is_open())).map(|t| t.new_for(&me)).sum();
            let figure = (new > 0).then(|| style::thousands(new));
            head = head.child(Button::new("Comments").pushed(comments_shown).count(figure, crate::badges::slate()).on_click(cx.msg(Msg::Pins(PinsMsg::ShowComments(None, false)))));
        }
        let pane = beside.then(|| self.comments_pane(cx, comments::PANE_W, pane_h));
        let board_w = self.board_width(width).unwrap_or(width);
        // (What the board has of the tab's height, with the message bar under it.)
        let board_h = avail_h - bar.as_ref().map_or(0.0, |(_, h, _)| *h);
        let updating: Vec<_> = self.pins.iter().filter_map(|pin| Some((pin, pin.updating.as_ref()?))).collect();
        let updates = (known && !updating.is_empty()).then(|| self.pins_pane.update_rows(&updating, board_w, board_h));
        let find = self.pins_find_bar(cx, board_w);
        let board = if self.pins.is_empty() {
            armada_empty_well(
                "presentation",
                "Nothing Is Pinned",
                "Ask an agent for a standup, a burn-down or anything else it can keep up to date, and it pins it here (oa pin set). What you press on a pin is said to the agent that made it.",
                board_h < 330.0,
            )
        } else {
            self.pins_board_well(cx, board_w)
        };
        let mut column = div().flex_1().min_w_0().h_full().flex().flex_col();
        if bar.as_ref().is_some_and(|(_, _, instead)| *instead) {
            // (The board isn't on screen, nor are its pins.)
            self.pins_pane.glimpsed.clear();
        } else {
            column = column.child(div().flex_1().min_h_0().w_full().flex().flex_col().gap(px(m::STACK)).children(find).children(updates).child(div().flex_1().min_h_0().w_full().child(board)));
        }
        let column = column.children(bar.map(|(bar, ..)| bar));
        let body = div().flex_1().min_h_0().w_full().flex().flex_row().gap(px(comments::PANE_GAP)).child(column).children(pane);
        div().size_full().flex().flex_col().gap(px(m::STACK)).child(head).child(body).into_element()
    }

    /// The board in its well, which scrolls, `width` across (its frame and bar in it).
    fn pins_board_well(&mut self, cx: &mut Cx<Self>, width: f32) -> Element {
        // The pins, each in a box under its title: by band (`pins_board`), those set wide
        // across the whole tab, then the rest in as many columns as there is room for.
        // (In a well of their own, which scrolls: its frame is where they are cut, and
        // they stand in from it and from its bar. Cut by nothing drawn, a pin's words
        // were sliced through in mid-air in every short window.)
        let within = m::STACK;
        let inner_w = width - 4.0 - olo_kit::widgets::SCROLL_BAR - 2.0 * within;
        let across = if inner_w >= 1040.0 {
            3
        } else if inner_w >= 600.0 {
            2
        } else {
            1
        };
        let col_w = ((inner_w - GUTTER * (across as f32 - 1.0)) / across as f32).floor();
        let box_w = col_w - 2.0 * m::BOX_INSET;
        let wide_w = inner_w.floor() - 2.0 * m::BOX_INSET;
        self.pins_pane.widths = Some((col_w, inner_w.floor()));
        let pins = Rc::new(self.pins.clone());
        self.pins_pane.project = pins.clone();
        self.pins_pane.conn = self.conn.clone();
        // (Each owner as its press's receipt is said: its program, and whether it runs.)
        self.pins_pane.owners = self.agents.iter().filter(|a| pins.iter().any(|p| p.owner == a.handle)).map(|a| (a.handle.clone(), (a.cli, a.state.is_live()))).collect();
        self.pins_pane.pictures.begin_drawing();
        // (Folding is offered where the daemon keeps it: an older one would forget it. A
        // section's fold, where it keeps those too; else in this window.)
        let folds = self.status.as_ref().is_some_and(|s| s.pins >= olo_armada_proto::PINS_FOLD);
        self.pins_pane.bands = Rc::new(self.pin_bands.clone());
        self.pins_pane.find_drawing();
        let all = self.pins_board(cx, &pins, across, col_w, box_w, wide_w, folds);
        // (The drawing done: the sizes it asked for made, in turn.)
        self.pins_pane.make_pictures(cx);
        if let Some(hidden) = self.pins_pane.find_hidden() {
            cx.messenger().send(Msg::Pins(PinsMsg::Find(hidden)));
        }
        ScrollView::new(&self.pins_pane.scroll)
            .on_scroll(cx.listener(|this: &mut Self, _: &Point<Pixels>, cx| this.changed_seen(cx)))
            .child(div().w_full().p(px(within)).on_window_mouse_down(cx.listener(|this: &mut Self, e: &MouseDownEvent, cx| this.board_pressed(e, cx))).child(all))
            .into_element()
    }

    /// Of which host and project the pins are (what is put in one is kept for it), who they are
    /// drawn for (a pause of theirs is "by you") and what their host keeps, as another project
    /// is chosen, as they come and as they are drawn: what Find gathers of a pin is by its folds.
    pub(crate) fn pane_knows_host(&mut self) {
        let level = self.status.as_ref().map_or(0, |s| s.pins);
        let (board, comments) = (self.pins_board_kept(), self.pins_comments_kept());
        let (host, tree) = (self.host_key(), self.active_tree.clone());
        let pane = &mut self.pins_pane;
        (pane.host, pane.tree) = (host, tree);
        let was = (pane.sections_kept, pane.board_kept);
        pane.me = Some(self.config.user.handle.clone());
        pane.sections_kept = level >= olo_armada_proto::PINS_SECTION_FOLDS;
        pane.lists_kept = level >= olo_armada_proto::PINS_LIST_FOLDS;
        pane.acts_kept = level >= olo_armada_proto::PINS_FEEDBACK;
        (pane.board_kept, pane.comments_kept) = (board, comments);
        pane.folds += u64::from(was != (pane.sections_kept, pane.board_kept));
    }

    /// Render a single pin box as Agent Pins draws it, for Activity's preview pane.
    pub(crate) fn preview_pin_box(&mut self, cx: &mut Cx<Self>, pin: &PinInfo, box_w: f32) -> Element {
        self.pins_pane.keys.clear();
        self.pane_knows_host();
        self.pins_pane.defaults_held = !self.page_default();
        // (Checked where the preview is on screen: built behind the sidebar alone, its pin
        // is not a pin shown.)
        if self.activity.preview.drawn {
            let files = self.pin_file_keys(std::iter::once(pin));
            self.check_saved_paths(files, false, cx);
        }
        self.pin_files_known();
        self.pins_pane.conn = self.conn.clone();
        self.pins_pane.owners = self.agents.iter().filter(|a| a.handle == pin.owner).map(|a| (a.handle.clone(), (a.cli, a.state.is_live()))).collect();
        self.pins_pane.pin_attach_target = Some(self.pin_attach_target(pin).map(str::to_owned));
        self.pins_pane.pictures.begin_drawing();
        let boxed = self.pins_pane.pin_box(cx, pin, box_w, false, false);
        self.pins_pane.make_pictures(cx);
        boxed.into_element().return_to_focused_control()
    }
}

/// The head row's quiet line of counts, `parts` joined by dots, whole parts going from its
/// end where it is narrow; agents read it whole.
fn head_line(parts: Vec<String>) -> Element {
    let whole: SharedString = parts.join(" · ").into();
    let key = style::key(("pins-head-line", &whole));
    canvas(move |g, b| {
        let p = theme::palette();
        let font = style::ui_font(FontWeight::NORMAL);
        let measure = |t: &str| f32::from(style::text_width(SharedString::from(t.to_owned()), style::SMALL_SIZE, font.clone()));
        let mut kept = parts.len();
        while kept > 1 && measure(&parts[..kept].join(" · ")) > f32::from(b.size.width) {
            kept -= 1;
        }
        let shown = parts[..kept].join(" · ");
        // (On the line of the tab's name before it.)
        let baseline = style::baseline_at(g, b.center().y, style::PLAIN_SIZE);
        style::label_on_baseline_fit(g, b.left(), baseline, style::Align::Left, shown, style::SMALL_SIZE, font.clone(), style::secondary_text(&p), b.size.width);
        g.agent(olo_kit::agent::Node { role: "Status", name: Some(olo_kit::words::tr("Agent Pins").into()), value: Some(whole.clone()), bounds: b, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .w_full()
    .h(px(m::LABEL_ROW))
    .into_element()
}

impl PinsPane {
    /// The person's own folds, where the host keeps them for each person; else the one every
    /// person starts with.
    pub(super) fn reader(&self) -> Option<&str> {
        self.me.as_deref().filter(|_| self.board_kept && self.decided.is_none())
    }

    /// Whether `pin` is drawn folded to its title: as the person it is drawn for has it, but
    /// where Find holds it open.
    pub(crate) fn folded(&self, pin: &PinInfo) -> bool {
        self.own_folded(pin) && !self.holds_pin(&pin.name)
    }

    /// Whether the person `pin` is drawn for has it folded to its title.
    pub(crate) fn own_folded(&self, pin: &PinInfo) -> bool {
        match self.reader() {
            Some(me) => pin.is_folded_for(Some(me)),
            None => pin.is_folded() && !self.is_opened_here(pin, ""),
        }
    }

    /// Whether a link or Find opened `pin`'s part `part` (`""`: the pin itself) in this window
    /// alone ([`Self::opened_here`]).
    fn is_opened_here(&self, pin: &PinInfo, part: &str) -> bool {
        !self.board_kept && !self.opened_here.is_empty() && self.opened_here.contains(&(pin.name.clone(), part.to_owned()))
    }

    /// How often what pin `pin` shows has changed since this window had it.
    pub(super) fn changes_of(&self, pin: &str) -> u64 {
        self.changes.get(pin).copied().unwrap_or_default()
    }

    /// Whether the person has `pin`'s section `block` folded, whatever Find holds open: as the
    /// host keeps it; where it can't, as this window left it.
    pub(crate) fn own_section_folded(&self, pin: &PinInfo, block: &Value) -> bool {
        if block.get("id").and_then(Value::as_str).is_some_and(|id| self.is_opened_here(pin, id)) {
            return false;
        }
        let here = block.get("id").and_then(Value::as_str).filter(|_| !self.sections_kept).and_then(|id| self.sections_here.get(&(pin.name.clone(), id.to_owned())).copied());
        here.unwrap_or_else(|| match self.reader() {
            Some(me) => pin.is_section_folded_for(block, Some(me)),
            None => pin.is_section_folded(block),
        })
    }

    /// Whether the person has `pin`'s section `block`, at `path` in a grid's cell, folded: as
    /// this window left it, else as it says itself. (Its host knows no fold there.)
    fn own_cell_folded(&self, pin: &PinInfo, block: &Value, path: &[usize]) -> bool {
        let key = rows::local_fold(path);
        !self.is_opened_here(pin, &key) && self.sections_here.get(&(pin.name.clone(), key)).copied().unwrap_or_else(|| olo_armada_proto::pin_view::starts_folded(block))
    }

    /// Whether the person has folded or opened `pin`'s part `part` (`""`: the pin itself)
    /// themselves, as far as is known: an older host keeps one fold for everyone.
    fn folded_by_me(&self, pin: &PinInfo, part: &str) -> bool {
        let here = (!self.sections_kept || part.starts_with(rows::LOCAL_FOLD)) && self.sections_here.contains_key(&(pin.name.clone(), part.to_owned()));
        here || self.reader().and_then(|me| pin.person_folds.get(me)).is_some_and(|folds| folds.contains_key(part))
    }

    /// Pin `pin` in its box, `width` across within it: its title, its blocks and its foot
    /// (who made it, when it last changed). Where it `folds`, its title has the latch that
    /// folds it; `folded`, it is its title and foot alone. The tab's and the picture drawn
    /// for its agent's (`pin_draw`), the same.
    pub(crate) fn pin_box<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, width: f32, folds: bool, folded: bool) -> BBox {
        let of = self.of(pin);
        if let Some(buttons) = self.buttons.get_mut(&of) {
            buttons.clear();
        }
        self.set = words::Set::of(pin);
        let mut boxed = self.styled(BBox::new(clean(&pin.title, MOST_LABEL)), pin);
        if pin.resolved.is_some() {
            boxed = boxed.checked(olo_kit::words::tr("Resolved"));
        }
        if folds {
            let name = pin.name.clone();
            boxed = boxed.folds(format!("pin {} fold", pin.name), !folded, cx.msg_with(move |open: &bool| H::pin_msg(PinsMsg::Fold(vec![name.clone()], Some(!*open)))));
            if let Some(latch) = self.landing_latch(&pin.name, None) {
                boxed = boxed.latch_focus(latch);
            }
        }
        // (New to the person, or changed since they last looked: a mark by its title, in the
        // slate of what is new, until they have seen it.)
        if let Some(new) = self.marks.get(&pin.name) {
            boxed = boxed.marked(if new.added { olo_kit::tr!("New since you last looked") } else { olo_kit::tr!("Changed since you last looked") }, crate::badges::slate());
        }
        // (What its agent asks of the person, first, open or folded: a pin folded that asks
        // stays folded, its ask still there.)
        if let Some(ask) = &pin.attention {
            boxed = boxed.child(self.pin_ask(cx, pin, ask));
        } else if folded && folds {
            // (Folded, one line: its title, then its frame's top line running to a few quiet
            // words at its end.)
            let words = self.folded_words(cx, pin);
            return boxed.line(Some(words));
        }
        let foot = self.foot_with_thread(cx, pin, width);
        if folded {
            return boxed.child(foot);
        }
        let mut count = 0usize;
        self.asks = forms::Drawn::begin(self.drawn.remove(&of), self.controls_revision(pin), width);
        self.show_choice.clear();
        self.grids = 0;
        self.path.clear();
        self.said_at.clear();
        (self.left, self.cell_words, self.held_blocks) = (Default::default(), 0, 0);
        self.files_begin();
        let body = self.pin_block(cx, pin, &pin.view, width, &mut count, 0);
        self.drawn.insert(of, std::mem::take(&mut self.asks));
        boxed = boxed.child(body);
        if let Some(line) = self.press_line(pin) {
            boxed = boxed.child(line);
        }
        // (Its files no block placed, under its blocks and what became of a press of them.)
        if let Some(files) = self.pin_files_foot(cx, pin, width) {
            boxed = boxed.child(files);
        }
        boxed.child(foot)
    }

    /// What a pin's agent asks of the person (`oa pin set … --attention`): an alert in the
    /// box, its why in the agent's words, and Got It, which ends it. "… asks you to look" to
    /// the person; in the picture drawn for its agent, "… asks the person to look".
    fn pin_ask<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, ask: &olo_armada_proto::PinAttention) -> Element {
        // A release after a redraw goes to the current listener for the pressed button's ID.
        let of = self.of(pin);
        let id = format!("got it {of:?} {}", ask.ask_id);
        let answer = PinsMsg::GotIt(of, ask.ask_id.clone());
        let got_it = Button::new(olo_kit::tr!("Got It")).id(id).enabled(self.conn.is_some() && !self.unsure).on_click(cx.msg(H::pin_msg(answer)));
        let got_it = if self.conn.is_some() { self.control(got_it) } else { got_it.into_element() };
        let why = self.set.note(clean(&ask.why, olo_armada_proto::PIN_WORDS_MOST)).wrap(true).into_element();
        let by = clean(&ask.by, olo_armada_proto::presence::HANDLE_MOST);
        // (Drawn for its agent, it names no "you", as its foot doesn't: the agent reads it.)
        let title = if self.decided.is_some() { olo_kit::tr!("{} asks the person to look", by) } else { olo_kit::tr!("{} asks you to look", by) };
        crate::beos_alert_card("pin-ask", "warning", crate::WARNING_AMBER, title, vec![why], olo_kit::widgets::button_row().child(got_it).into_element())
    }

    /// What became of the pin's latest press, under its blocks, where no control said it
    /// (its control gone as its agent acted on it, or a press from `oa pin press`): its
    /// owner's answer; that the owner set the pin again since; the receipt's words, with
    /// the time; or why it wasn't given the agent, in the error's ink. None while one of
    /// this app's is on its way or was said at its control, or where none was made.
    fn press_line(&self, pin: &PinInfo) -> Option<Element> {
        if self.sending_on(pin).is_some() || self.said_at.contains("") {
            return None;
        }
        let press = pin.presses.last()?;
        if self.said_at.contains(&press.id) {
            return None;
        }
        let h24 = olo_kit::when::twenty_four_hour();
        let at = |ms: i64| olo_kit::when::time(ms / 1000, h24);
        // (What its host gives to show, cleaned here as the ask's why is: an older host, or
        // another's, isn't held to this daemon's bounds.)
        let words = |text: &str| clean(text, olo_armada_proto::PIN_WORDS_MOST);
        let handle = |name: &str| clean(name, olo_armada_proto::presence::HANDLE_MOST);
        let owner = handle(&pin.owner);
        let failed = press.failed.clone().or_else(|| match press.receipt.as_ref().map(|r| &r.status) {
            Some(olo_armada_proto::DeliveryStatus::Failed { reason }) => Some(reason.clone()),
            _ => None,
        });
        if let Some(why) = failed {
            return Some(olo_kit::widgets::inline_error(olo_kit::tr!("Not sent to {} at {}: {}", owner, at(press.at), words(&why))));
        }
        let changed = pin.updated_at.max(pin.data_updated_at);
        let with = (press.files > 0).then(|| olo_kit::words::count(u64::from(press.files), "1 file", "{n} files"));
        // (Its agent's answer is words to the person, in the primary ink; what became of the
        // press, the receipt's or the update's, in the secondary, as the pin's foot is.)
        let said = match (&press.answer, &press.receipt) {
            (Some(answer), _) => format!("{}: {} · {}", handle(&answer.by), words(&answer.text), at(answer.at)),
            (None, _) if changed > press.at => olo_kit::tr!("{} updated this pin at {}.", owner, at(changed)),
            (None, Some(receipt)) if !matches!(receipt.status, olo_armada_proto::DeliveryStatus::Delivered | olo_armada_proto::DeliveryStatus::TargetMoved { .. }) => {
                let receipt = olo_armada_proto::SendReceipt { handle: handle(&receipt.handle), ..receipt.clone() };
                // (Its owner's program and whether it runs, where the app lists it; else
                // words that say neither.)
                let (said, _) = match self.owners.get(&pin.owner) {
                    Some(&(cli, running)) => crate::message_row::receipt_said(&receipt, cli, running),
                    None => crate::message_row::receipt_said_unlisted(&receipt),
                };
                match &with {
                    Some(with) => format!("{said} · {with} · {}", at(press.at)),
                    None => format!("{said} · {}", at(press.at)),
                }
            }
            (None, _) => match &with {
                Some(with) => olo_kit::tr!("Sent to {} at {}, with {}.", owner, at(press.at), with),
                None => olo_kit::tr!("Sent to {} at {}.", owner, at(press.at)),
            },
        };
        Some(self.set.note(said).dim(press.answer.is_none()).wrap(true).into_element())
    }

    /// Pin `pin`'s foot, `width` across: who made it and when it last changed; with a source,
    /// how it updates (how often, paused and by whom), or that its updates are failing, in
    /// error ink, the reason under it in two lines at most (the whole of it in a tip), or
    /// that it is updating now (this app's Update Now, a spinner beside it). Where it is
    /// narrow, its parts go whole from the end, its owner last. Its age follows the clock
    /// (`blocks::FootLine`: one timer for when its words next change, none at rest).
    fn pin_foot<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, width: f32) -> Element {
        let size = self.set.small;
        let measure = |t: &str| f32::from(style::text_width(SharedString::from(t.to_owned()), size, style::ui_font(FontWeight::NORMAL)));
        let line = |parts: &[String], width: f32| blocks::foot_line(parts, width, size);
        let at = pin.data_updated_at.max(pin.updated_at);
        let Some(source) = &pin.source else {
            return self.foot_words(cx, &pin.name, at, blocks::FootLine { parts: vec![pin.owner.clone()], changed: false, width, size, right: false });
        };
        let state = pin.source_state.clone().unwrap_or_default();
        if self.is_updating(pin) {
            // (The kit's mark of a thing being done, a job's running as Armada draws it: a
            // neutral turning ring, as wide as a host step's; after the words, so they stay
            // flush with the pin's other lines and don't move as it begins and ends.)
            // (The words as wide as they are measured, the room beside the ring at most: a
            // text cut to fit has no width of its own to give a row.)
            const TURNING: f32 = 9.0;
            let room = width - TURNING - m::TIGHT;
            let said = line(&[pin.owner.clone(), olo_kit::words::tr("updating now…").to_owned()], room);
            let said_w = measure(&said).ceil().min(room);
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::TIGHT))
                .w_full()
                .child(div().w(px(said_w)).flex_shrink_0().child(self.set.note(said).dim(true).cut(true).height(m::LABEL_ROW)))
                .child(olo_kit::widgets::turning_of(TURNING))
                .into_element();
        }
        if let Some(by) = &source.paused_by {
            let said = paused_said(by, self.me.as_deref().filter(|_| self.decided.is_none()));
            return self.foot_words(cx, &pin.name, at, blocks::FootLine { parts: vec![pin.owner.clone(), said], changed: true, width, size, right: false });
        }
        if state.failing_since.is_some() {
            let p = theme::palette();
            let ink = style::c(olo_theme::readable(p.failure, p.panel_background, 4.5));
            let head = self.set.note(line(&[pin.owner.clone(), olo_kit::words::tr("its updates are failing").to_owned()], width)).color(ink).cut(true).height(m::LABEL_ROW);
            let why = state.failed.unwrap_or_default();
            let (lines, cut) = two_lines(&why, width, self.set.small);
            let mut reason = div().flex().flex_col().w_full();
            for each in lines {
                reason = reason.child(self.set.note(each).dim(true).cut_words(true).height(m::LABEL_ROW));
            }
            let reason = if cut { olo_kit::tip::on(reason.into_element(), format!("pin {} failing", pin.name), why) } else { reason.into_element() };
            return div().flex().flex_col().w_full().child(head).child(reason).into_element();
        }
        // (At rest: a minute for now, until someone moves or what it prints changes.)
        let every = match state.every_now_secs {
            Some(rests) if rests > 0 && rests != source.every_secs => olo_kit::words::tr("updates every minute for now").to_owned(),
            _ => updates_every(source.every_secs),
        };
        self.foot_words(cx, &pin.name, at, blocks::FootLine { parts: vec![pin.owner.clone(), every], changed: true, width, size, right: false })
    }

    /// The text field of a pin's `field` block is there (made the first time it is drawn,
    /// with what the block says it starts as), and kept for as long as the pin is.
    fn pin_field<H: PinHost>(&mut self, pin: &PinInfo, id: &str, hint: String, starts: String, cx: &mut Cx<H>) -> ControlOf {
        let key = (self.of(pin), id.to_owned());
        if !self.fields.contains_key(&key) {
            let (pin, id) = key.clone();
            let field = cx.new_view(|_| TextField::new().name(id.clone()).hint(hint).with_text(starts).keeps_enter());
            cx.subscribe(&field, move |this, event: &TextFieldEvent, cx| match event {
                TextFieldEvent::Entered => this.message(H::pin_msg(PinsMsg::Entered(pin.clone(), id.clone())), cx),
                TextFieldEvent::Changed | TextFieldEvent::Typed(_) => this.message(H::pin_msg(PinsMsg::Typed(pin.clone(), id.clone())), cx),
            });
            self.fields.insert(key.clone(), field);
        }
        key
    }

    /// One block of a pin's view, `width` across; `count` the blocks drawn so far.
    pub(crate) fn pin_block<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, count: &mut usize, depth: usize) -> Element {
        // (Its own for the block and what it holds, its parent's again after.)
        let past = self.held_open && self.left.folded == 0;
        self.left.folded -= usize::from(self.held_open && !past);
        let was = std::mem::replace(&mut self.no_links, past || blocks::app_words(block));
        // (What Find marks in it: a block's own words, whole. A block of parts marks each as it
        // is drawn: a section its heading, a list each item, a table each row, a command each
        // line.)
        let parts = matches!(block.get("type").and_then(Value::as_str), Some("section" | "list" | "steps" | "facts" | "table" | "grid" | "command"));
        let things = if parts { find::Own::default() } else { self.find_things(pin) };
        let found = self.found_in(pin, things.iter());
        let drawn = self.marked(found.clone(), |pane| pane.pin_block_drawn(cx, pin, block, width, count, depth));
        self.no_links = was;
        let drawn = self.landed(pin, block, drawn);
        self.find_held(found.as_ref(), drawn)
    }

    /// `drawn`, the block `block` of `pin`: where a link has just gone to it, it is brought
    /// into view as it is laid out, by a node over it keyed anew at each link followed.
    fn landed(&self, pin: &PinInfo, block: &Value, drawn: Element) -> Element {
        let id = block.get("id").and_then(Value::as_str);
        let Some(landing) = self.landing.as_ref().filter(|l| l.seeks.get() && l.pin == pin.name && l.part.is_some() && l.part.as_deref() == id) else { return drawn };
        let (seeks, scroll) = (landing.seeks.clone(), self.scroll.clone());
        let over = div().id(format!("pin link to {}", self.reveals)).absolute().inset_0().on_bounds_changed(move |b: &Bounds<Pixels>, cx| {
            if seeks.replace(false) {
                let top = b.origin.y - scroll.bounds().origin.y - scroll.offset().y;
                scroll.reveal_in_middle(cx, top, top + b.size.height);
            }
        });
        drawn.relative().child(over)
    }

    /// What gives the keyboard to the latch of pin `pin`, or of its section or list `part`,
    /// where a link opened from the keyboard went to it.
    pub(super) fn landing_latch(&self, pin: &str, part: Option<&str>) -> Option<&olo_kit::FocusHandle> {
        self.landing.as_ref().filter(|l| l.pin == pin && l.latch_of.as_deref() == part)?.latch.as_ref()
    }

    /// [`Self::pin_block`] of `child`, the `nth` of the block being drawn at `depth`.
    #[allow(clippy::too_many_arguments)]
    fn pin_child<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, nth: usize, child: &Value, width: f32, count: &mut usize, depth: usize) -> Element {
        self.path.push(nth);
        let drawn = self.pin_block(cx, pin, child, width, count, depth + 1);
        self.path.pop();
        drawn
    }

    fn pin_block_drawn<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, count: &mut usize, depth: usize) -> Element {
        *count += 1;
        let at = *count;
        let data = self.binding(pin);
        // (A block whose words are the app's: its literals said in the person's language.)
        let own = blocks::app_block(block);
        let block = own.as_ref();
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        let set = self.set;
        let note = move |what: String| set.note(what).dim(true).wrap(true).into_element();
        if depth > DEEPEST || *count - self.held_blocks > MOST_BLOCKS {
            return note(olo_kit::words::tr("(The rest of this pin is too deep or too long to draw.)").into());
        }
        let p = theme::palette();
        match kind {
            "column" | "row" => {
                // (A heading with no words isn't drawn: it stood as a gap twice a row's. The
                // others keep their places in the view.)
                let (nths, children): (Vec<usize>, Vec<Value>) =
                    block.get("children").and_then(Value::as_array).into_iter().flatten().enumerate().filter(|(_, c)| !left_out(c, data)).map(|(i, c)| (i, c.clone())).unzip();
                if kind == "column" || children.is_empty() {
                    let mut col = div().flex().flex_col().gap(px(self.set.between)).w_full();
                    for (nth, child) in nths.iter().zip(&children) {
                        col = col.child(self.pin_child(cx, pin, *nth, child, width, count, depth));
                    }
                    return col.into_element();
                }
                // (Buttons among a row's pressed: what became of the press said under the row,
                // once; where they have `pressed` words and the press stands, those words in
                // place of them.)
                let press = if self.row.is_none() && !self.in_row_block { self.row_block_press(pin, children.iter()) } else { None };
                if let Some((at, stands, Some(words))) = press.as_ref()
                    && *stands
                    && children.iter().all(|c| c.get("type").and_then(Value::as_str) == Some("button"))
                {
                    return self.pressed_in_place(pin, words.clone(), at, true, width);
                }
                let outer = self.in_row_block;
                self.in_row_block |= press.is_some();
                let row = self.pin_row(cx, pin, block, (&nths, &children), width, count, depth, at);
                self.in_row_block = outer;
                match press.and_then(|(at, stands, _)| self.press_said(pin, &at, stands, width)) {
                    Some(line) => div().flex().flex_col().gap(px(m::TIGHT)).w_full().child(row).child(line).into_element(),
                    None => row,
                }
            }
            "heading" => self.words(cx, pin, (at, 0), &prop_text(block, data, "text"), MOST_LABEL, false, words::Look { bold: true, ..Default::default() }, width),
            "text" => {
                let ink = match block.get("tone").and_then(Value::as_str) {
                    Some("warning") => Some(warning_ink_on(p.panel_background, &p)),
                    Some("error") => Some(style::c(olo_theme::readable(p.failure, p.panel_background, 4.5))),
                    _ => None,
                };
                let look = words::Look { small: prop_flag(block, "small"), dim: prop_flag(block, "dim"), mono: prop_flag(block, "mono"), bold: prop_flag(block, "bold"), ink, surface: None };
                self.words(cx, pin, (at, 0), &prop_text(block, data, "text"), MOST_TEXT, true, look, width)
            }
            "stat" => {
                let unit = clean(&prop_text(block, data, "unit"), MOST_LABEL);
                let value = clean(&prop_text(block, data, "value"), MOST_LABEL);
                let figure = if unit.is_empty() { value } else { format!("{value} {unit}") };
                // (A figure too long for its share of a narrow row is set smaller before it
                // is cut: "23 poin…" in a third of the screen's width. Cut, it is whole in its
                // tip and to agents.)
                let big = style::LEAD_SIZE + 3.0;
                let fits = |size: f32| f32::from(style::text_width(SharedString::from(figure.clone()), size, style::ui_font(FontWeight::BOLD))) <= width - 2.0;
                let figure_size = if fits(big) { big } else { style::LEAD_SIZE };
                let name = olo_armada_proto::pin_view::named(block, data, at);
                if !fits(big) {
                    self.decide(format!("{name}: its figure “{figure}” {}", if fits(style::LEAD_SIZE) { "set smaller" } else { "set smaller, and cut (whole in its tip)" }));
                }
                let (label, said) = label_lines(clean(&prop_text(block, data, "label"), MOST_LABEL), width, self.set.small);
                if let Some(said) = said {
                    self.decide(format!("{name}: {said}"));
                }
                // (The figure a little under its label: set right against it, the two read
                // as one crowded thing. In a box a control's height, its label as far over
                // it as a select's is over its field, on the line a control's words stand
                // on: in a row with a select, the figure and the select's choice are level to
                // the device pixel, and so are their labels. Centred in a box of 26 points,
                // the figure stood a pixel off the choice beside it, B4.)
                // (With a tone, the figure in a text's warning or error ink, its word to
                // agents; with a detail, its line 2 points under the figure's box, cut to the
                // stat's share, whole in its tip.)
                let tone = olo_armada_proto::pin_view::tone(block);
                let mut figure_el = StringView::new(if figure.is_empty() { "—".to_owned() } else { figure }).bold(true).size(figure_size).cut(true).height(m::CONTROL_HEIGHT).beside(style::PLAIN_SIZE);
                figure_el = match tone {
                    Some("warning") => figure_el.color(warning_ink_on(p.panel_background, &p)),
                    Some("error") => figure_el.color(style::c(olo_theme::readable(p.failure, p.panel_background, 4.5))),
                    _ => figure_el,
                };
                let figure_el = match tone {
                    Some(word) => {
                        let said = SharedString::from(olo_kit::words::tr(if word == "warning" { "Warning" } else { "Error" }).to_owned());
                        let node = canvas(move |g, b| g.agent(olo_kit::agent::Node { role: "Status", name: Some(said.clone()), bounds: b, enabled: true, ..Default::default() })).absolute().inset_0();
                        div().relative().w_full().child(node).child(figure_el).into_element()
                    }
                    None => figure_el.into_element(),
                };
                let detail = clean(&prop_text(block, data, "detail"), MOST_ITEM);
                let mut col = div().flex().flex_col().gap(px(LABEL_OVER)).w_full().child(label).child(figure_el);
                if !detail.trim().is_empty() {
                    col = col.child(div().w_full().mt(px(STAT_DETAIL_UNDER - LABEL_OVER)).child(self.set.note(detail).dim(true).cut(true).height(m::LABEL_ROW)));
                }
                col.into_element()
            }
            "progress" => {
                let value = prop_number(block, data, "value").unwrap_or(0.0);
                let given = prop_number(block, data, "max");
                let max = given.filter(|m| *m > 0.0).unwrap_or(100.0);
                let label = clean(&prop_text(block, data, "label"), MOST_LABEL);
                let figure = if block.get("max").is_some() {
                    // (Its count in the app's words, of the max as given (none of none: "0 of
                    // 0"); "done" said where the block counts what is, and its `skipped`
                    // among them as a steps block says its own.)
                    let skipped = prop_number(block, data, "skipped").filter(|n| *n > 0.0).map(|n| said(&serde_json::json!(n)));
                    let (value, max) = (said(&serde_json::json!(value)), said(&serde_json::json!(given.unwrap_or(max))));
                    match (prop_flag(block, "done"), skipped) {
                        (true, Some(skipped)) => olo_kit::tr!("{} of {} done, {} skipped", value, max, skipped),
                        (true, None) => olo_kit::tr!("{} of {} done", value, max),
                        (false, _) => olo_kit::tr!("{} of {}", value, max),
                    }
                } else {
                    format!("{:.0}%", (value / max * 100.0).clamp(0.0, 100.0))
                };
                let name = olo_armada_proto::pin_view::named(block, data, at);
                let detail = clean(&prop_text(block, data, "detail"), MOST_ITEM);
                self.bar_with_figure(label, figure, (value / max) as f32, width, &name, olo_armada_proto::pin_view::tone(block), &detail)
            }
            "list" => self.pin_list(cx, pin, block, width, at),
            "table" => {
                // Its columns: names, or {title, key, width, align}; its rows: lists, or
                // objects read by each column's key.
                let columns: Vec<(String, String, Option<f32>, bool)> = block
                    .get("columns")
                    .and_then(Value::as_array)
                    .map(|cols| {
                        cols.iter()
                            .map(|c| match c {
                                Value::Object(map) => {
                                    let title = map.get("title").map(said).unwrap_or_default();
                                    let key = map.get("key").map(said).unwrap_or_else(|| title.to_lowercase());
                                    (title, key, map.get("width").and_then(Value::as_f64).map(|w| w as f32), map.get("align").and_then(Value::as_str) == Some("right"))
                                }
                                other => (said(other), said(other).to_lowercase(), None, false),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let rows: Rc<Vec<Vec<String>>> = Rc::new(match prop(block, data, "rows") {
                    Value::Array(rows) => rows
                        .iter()
                        .take(MOST_TABLE_ROWS)
                        .map(|row| match row {
                            Value::Array(cells) => cells.iter().map(|c| clean(&said(c), MOST_ITEM)).collect(),
                            Value::Object(map) => columns.iter().map(|(_, key, ..)| clean(&map.get(key).map(said).unwrap_or_default(), MOST_ITEM)).collect(),
                            other => vec![clean(&said(other), MOST_ITEM)],
                        })
                        .collect(),
                    _ => Vec::new(),
                });
                if columns.is_empty() {
                    return note(olo_kit::words::tr("(A table needs \"columns\".)").into());
                }
                let table_w = width - 4.0 - olo_kit::widgets::SCROLL_BAR;
                // (Each column at least as wide as its title is drawn when the table is
                // sorted by it, bold with the arrow (`Column::fits_title`): the width its
                // agent gave, else 48. A burndown's "Points", given 56, read "Poi…" sorted.)
                let least: Vec<f32> = columns.iter().map(|c| Column::new(clean(&c.0, MOST_LABEL), c.2.unwrap_or(TABLE_COLUMN_LEAST)).fits_title().width).collect();
                // (Columns that don't fit at their least are dropped from the right, and
                // said under it: a wide table ran out of its box. The grid block is the
                // table that wraps.)
                let mut kept = columns.len();
                while kept > 1 && least[..kept].iter().sum::<f32>() > table_w {
                    kept -= 1;
                }
                let dropped: Vec<String> = columns[kept..].iter().map(|c| clean(&c.0, 40)).collect();
                let columns = &columns[..kept];
                // (Those given no width share the rest evenly, one whose title needs more
                // than its share given that and the others sharing what is left.)
                let mut room = table_w - (0..kept).filter(|&i| columns[i].2.is_some()).map(|i| least[i]).sum::<f32>();
                let mut at_least = vec![false; kept];
                let share = loop {
                    let sharing: Vec<usize> = (0..kept).filter(|&i| columns[i].2.is_none() && !at_least[i]).collect();
                    let share = room / sharing.len().max(1) as f32;
                    match sharing.into_iter().find(|&i| least[i] > share) {
                        Some(i) => {
                            at_least[i] = true;
                            room -= least[i];
                        }
                        None => break share.max(TABLE_COLUMN_LEAST),
                    }
                };
                let cols: Vec<Column> = columns
                    .iter()
                    .enumerate()
                    .map(|(i, (title, _, w, right))| {
                        let column = Column::new(clean(title, MOST_LABEL), if w.is_some() || at_least[i] { least[i] } else { share });
                        if *right { column.right() } else { column }
                    })
                    .collect();
                let owner = self.of(pin);
                let model = self.tables.entry((owner.clone(), *count)).or_insert_with(|| ListModel::new(false)).clone();
                let rows_shown = rows.len().clamp(1, prop_number(block, data, "show").map_or(6, |n| n as usize).clamp(1, 20));
                // (Sorted by a click on a column's title, the sort kept by the title its agent
                // gave it: a column of numbers as numbers ("9" before "10", "-2" before "1.5"),
                // any other as words, a cell with nothing in it last.)
                let id = format!("pin/{}/{}/table-{}", pin.tree_id, pin.name, *count);
                let key = Self::table_sort_key(&id, &owner.host, owner.made);
                let titles: Vec<String> = columns.iter().map(|c| clean(&c.0, MOST_LABEL)).collect();
                model.state_mut().sort = self.sorts.get(&key).and_then(|(title, up)| titles.iter().position(|t| t == title).map(|column| (column, *up)));
                // (Whether the column sorted by is one of numbers, read once a sort, the first
                // time a row's key is asked: never where the table isn't sorted.)
                let numbers = std::cell::OnceCell::new();
                model.sort_rows(cx, rows.len(), |row, column| {
                    let text = rows[row].get(column).map_or("", String::as_str);
                    let numbers = *numbers.get_or_init(|| rows.iter().filter_map(|row| row.get(column)).filter(|text| !text.trim().is_empty()).all(|text| table_number(text).is_some()));
                    if numbers { table_number(text).map_or(SortKey::None, SortKey::Number) } else { crate::sort_text(text) }
                });
                // (What Find marks in it, by row; the row it is on brought into view in it.)
                let things = self.find_things(pin);
                let (found, on) = self.found_in_rows(pin, &things, rows.len());
                if let Some(row) = on.filter(|_| self.find_seeks()).and_then(|row| model.shown_row(row)) {
                    model.reveal(cx, row);
                }
                let current = on.and_then(|row| found[row].clone());
                let (cells, order) = (rows.clone(), model.clone());
                let list = ColumnListView::new(cx, id, &model, cols, rows.len(), move |_: &H, cell: &mut Cell, g: &mut Painter| {
                    let row = order.app_row(cell.row);
                    if let Some(text) = cells.get(row).and_then(|row| row.get(cell.column)) {
                        olo_kit::found::marking(found.get(row).cloned().flatten(), || cell.text(g, text.clone()));
                    }
                })
                .empty_text("Nothing yet.");
                let sorted = model.clone();
                let list =
                    list.on_sort(cx.msg_with(move |_: &()| {
                        H::pin_msg(PinsMsg::TableSorted(owner.clone(), key.clone(), sorted.state().sort.and_then(|(column, up)| titles.get(column).map(|t| (t.clone(), up)))))
                    }));
                let table = div().h(px(olo_kit::widgets::list_height(rows_shown, m::LIST_ROW, true))).w_full().flex_shrink_0().child(list).into_element();
                let table = self.find_held(current.as_ref(), table);
                if dropped.is_empty() {
                    return table;
                }
                // (Said to the person in their language; to the agent in English, as the
                // daemon's words are.)
                let names = dropped.join(", ");
                let shown = olo_kit::words::fill(&olo_kit::words::count(dropped.len() as u64, "1 column doesn’t fit: {0}", "{1} columns don’t fit: {0}"), &[&names, &dropped.len()]);
                let english = if dropped.len() == 1 { format!("1 column doesn’t fit: {names}") } else { format!("{} columns don’t fit: {names}", dropped.len()) };
                self.decide(format!("{}: {english} at {width:.0} points", olo_armada_proto::pin_view::named(block, data, at)));
                div().flex().flex_col().gap(px(2.0)).w_full().child(table).child(self.set.note(shown).dim(true).wrap(true)).into_element()
            }
            "chart" => {
                // Lines over places along the bottom: a series a line, in the palette's hues.
                let hues = [olo_theme::Hue::Blue, olo_theme::Hue::Orange, olo_theme::Hue::Green, olo_theme::Hue::Purple, olo_theme::Hue::Teal, olo_theme::Hue::Pink];
                let labels: Rc<Vec<String>> = Rc::new(match prop(block, data, "labels") {
                    Value::Array(labels) => labels.iter().map(said).collect(),
                    _ => Vec::new(),
                });
                let mut most = 1usize;
                let mut series: Vec<Series> = Vec::new();
                for (i, one) in block.get("series").and_then(Value::as_array).into_iter().flatten().take(6).enumerate() {
                    let values: VecDeque<(f64, f64)> = match prop(one, data, "values") {
                        Value::Array(values) => {
                            values.iter().take(MOST_POINTS).enumerate().filter_map(|(at, v)| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).map(|v| (at as f64, v))).collect()
                        }
                        _ => VecDeque::new(),
                    };
                    most = most.max(values.len());
                    let hue = match one.get("hue").and_then(Value::as_str) {
                        Some("gray" | "grey") => olo_theme::Hue::Gray,
                        Some("red") => olo_theme::Hue::Red,
                        Some("green") => olo_theme::Hue::Green,
                        Some("blue") => olo_theme::Hue::Blue,
                        Some("orange") => olo_theme::Hue::Orange,
                        Some("purple") => olo_theme::Hue::Purple,
                        _ => hues[i % hues.len()],
                    };
                    series.push(Series::new(prop_text(one, data, "name"), style::c(p.hue(hue)), Rc::new(values)).fill(false).format(|v| said(&serde_json::json!(v))));
                }
                if series.is_empty() {
                    return note(olo_kit::words::tr("(A chart needs \"series\": [{\"name\": …, \"values\": …}].)").into());
                }
                let span = (most.max(2) - 1) as f64;
                let height = prop_number(block, data, "height").map_or(130.0, |h| (h as f32).clamp(60.0, 320.0));
                let names = labels.clone();
                let mut graph = Graph::new(format!("pin-{}-chart-{}", pin.name, *count), series, span).span(span).grid(1.0).y_labels(true).counts().places();
                if !names.is_empty() {
                    graph = graph.x_labels(move |at| names.get(at.round().max(0.0) as usize).cloned().unwrap_or_default());
                }
                if let Some(max) = prop_number(block, data, "max") {
                    graph = graph.max(max);
                }
                // (Across a whole wide tab, a chart's lines would be stretched past reading.)
                let chart_w = if pin.is_wide() { width.min(WIDE_CHART) } else { width };
                div().h(px(height)).w(px(chart_w)).flex_shrink_0().child(graph).into_element()
            }
            "divider" => {
                // (Its label in small capitals at its left, as a band's heading is set, on the
                // rule's line, the rule 8 points after it; cut at half the width. To agents, as
                // its view writes it.)
                let label = clean(&prop_text(block, data, "label"), MOST_LABEL);
                if label.trim().is_empty() {
                    return separator().into_element();
                }
                let shown = label.to_uppercase();
                let label_w = f32::from(style::text_width(SharedString::from(shown.clone()), self.set.small, style::ui_font(FontWeight::BOLD))).ceil().min((width / 2.0).floor());
                let said = canvas(move |g, b| g.agent(olo_kit::agent::Node::label(label.clone(), b))).absolute().inset_0();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(DIVIDER_GAP))
                    .w_full()
                    .child(div().relative().w(px(label_w)).flex_shrink_0().child(said).child(self.set.note(shown).bold(true).dim(true).cut(true).height(m::LABEL_ROW).unlabelled()))
                    .child(div().flex_1().min_w_0().child(separator()))
                    .into_element()
            }
            "field" => {
                self.asks.controls.add(block, data);
                let id = block.get("id").and_then(Value::as_str).unwrap_or("field").to_owned();
                let key = self.pin_field(pin, &id, clean(&prop_text(block, data, "placeholder"), MOST_LABEL), prop_text(block, data, "value"), cx);
                let label = clean(&prop_text(block, data, "label"), MOST_LABEL);
                // (Its label as far over it as a figure's is over the figure: in a row
                // with one, the two labels are level.)
                let mut col = div().flex().flex_col().gap(px(LABEL_OVER)).w_full();
                if !label.is_empty() {
                    let (label, said) = label_lines(label, width, self.set.small);
                    if let Some(said) = said {
                        self.decide(format!("{}: {said}", olo_armada_proto::pin_view::named(block, data, at)));
                    }
                    col = col.child(label);
                }
                if let Some(field) = self.fields.get(&key) {
                    if let Some(keys) = self.keys.last_mut()
                        && keys.first.is_none()
                    {
                        keys.first = Some(PinControl::Field(key.clone()));
                    }
                    col = col.child(TextControl::new(cx, field));
                    if self.enter_hint.as_ref() == Some(&key) {
                        col = col.child(note(olo_kit::tr!("Press a button to send").into()));
                    }
                }
                col.into_element()
            }
            "checkbox" => {
                self.asks.controls.add(block, data);
                let id = block.get("id").and_then(Value::as_str).unwrap_or("checkbox").to_owned();
                let of = self.of(pin);
                let on = *self.checks.entry((of.clone(), id.clone())).or_insert_with(|| prop(block, data, "value").as_bool().unwrap_or(false));
                // (Its label wraps beside its box: on one line it ran out of a narrow one.)
                self.control(
                    CheckBox::new(clean(&prop_text(block, data, "label"), MOST_LABEL), on).wrap().on_toggle(cx.msg_with(move |on: &bool| H::pin_msg(PinsMsg::Check(of.clone(), id.clone(), *on)))),
                )
            }
            "select" => {
                self.asks.controls.add(block, data);
                let id = block.get("id").and_then(Value::as_str).unwrap_or("select").to_owned();
                let says: Vec<String> = match prop(block, data, "options") {
                    Value::Array(options) => options.iter().map(said).collect(),
                    _ => Vec::new(),
                };
                if says.is_empty() {
                    return note(olo_kit::words::tr("(A select needs \"options\".)").into());
                }
                let options: Vec<SharedString> = says.iter().map(|o| SharedString::from(clean(o, MOST_LABEL))).collect();
                let of = self.of(pin);
                let key = (of.clone(), id.clone());
                // (What the person chose, wherever it is among them now; while it isn't, what
                // the select starts as.)
                let choice = self.choices.get(&key);
                let kept = choice.and_then(|chosen| says.iter().position(|o| o == chosen));
                let chosen = kept.unwrap_or_else(|| {
                    let starts = prop_text(block, data, "value");
                    says.iter().position(|o| *o == starts).unwrap_or(0)
                });
                // The first select sets the initial choice. A second select
                // with the same ID may have different options.
                let shows_choice = choice.is_none() || kept.is_some();
                if shows_choice {
                    self.show_choice.insert(id.clone());
                }
                if shows_choice || !self.show_choice.contains(&id) {
                    self.seen.insert(key.clone(), says[chosen].clone());
                }
                self.choices.entry(key).or_insert_with(|| says[chosen].clone());
                let label = clean(&prop_text(block, data, "label"), MOST_LABEL);
                let field_id = format!("pin-{}-select-{id}", pin.name);
                // (As wide as its longest option, and as the box at most: its choice cut
                // with "…" there, whole in its menu. Sized to its longest, one ran out.)
                let widest = options.iter().map(|o| f32::from(style::text_width(o.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)))).fold(0.0, f32::max);
                let natural = (m::TEXT_INSET + widest + 12.0 + 18.0).ceil();
                let named = olo_armada_proto::pin_view::named(block, data, at);
                // (The option shown in place of the person's choice can be chosen as well, and is
                // theirs from then on.)
                let mut menu = MenuField::new(field_id, options, chosen)
                    .notify_reselect(kept.is_none())
                    .on_change(cx.msg_with(move |chosen: &usize| H::pin_msg(PinsMsg::Choose(of.clone(), id.clone(), says[*chosen].clone()))));
                if natural > width {
                    self.decide(format!("{named}: as wide as the box, {width:.0} points (its longest option needs {natural:.0}): a long choice is cut, whole in its menu"));
                    menu = menu.width(width);
                }
                // (Its label as far over it as a figure's is over the figure: in a row
                // with one, the two labels are level.)
                let mut col = div().flex().flex_col().gap(px(LABEL_OVER)).w_full();
                if !label.is_empty() {
                    let (label, said) = label_lines(label, width, self.set.small);
                    if let Some(said) = said {
                        self.decide(format!("{named}: {said}"));
                    }
                    col = col.child(label);
                }
                col.child(self.control(menu)).into_element()
            }
            "button" => {
                let (label, action) = button_words(block, data);
                // (In a grid's row: it says the row, and is off while the row's press stands.
                // Each of a pin's buttons has an id of its own: by its label, every row's
                // Approve was one control to the keyboard, and two pins' Saves are today.)
                let (row, held, row_press, id) = match self.row.as_mut() {
                    Some(row) => {
                        row.buttons += 1;
                        (Some((row.grid, row.key.clone())), row.held, row.pressed.clone(), format!("pin {} grid {} row {} button {}", pin.name, row.grid, row.key, row.buttons))
                    }
                    None => (None, false, None, format!("pin {} block {}", pin.name, *count)),
                };
                // (A row's press standing, with `pressed` words: said in place of the button
                // pressed, the row's others with such words giving way; what became of it is
                // said in the row's last cell.)
                if held
                    && block.get("pressed").is_some()
                    && let Some(at) = row_press
                {
                    return match self.pressed_words(pin, block, &label, &at.press).filter(|_| at.press.action == action) {
                        Some(words) => StringView::new(words).wrap(true).into_element(),
                        None => div().into_element(),
                    };
                }
                // (Never the default in a grid's row: Return anywhere in the window would
                // answer one row's question for the person.)
                let default = prop_flag(block, "default") && row.is_none() && !self.defaults_held;
                // (A press of the pin's own controls on its way: all of them off.)
                let sending = self.sending_on(pin).is_some();
                // (Its own press, one of the pin's own controls: with `pressed` words, those in
                // its place while it stands; else on again once it is sent (a second Refresh
                // is the person's to ask), what became of it said under it, where no row
                // block says it under the row.)
                let at = if row.is_none() { self.press_on(pin, &action, None) } else { None };
                let stands = at.as_ref().is_some_and(|at| self.stands(pin, at, false));
                if !self.in_row_block
                    && stands
                    && let Some(at) = at.as_ref()
                    && let Some(words) = self.pressed_words(pin, block, &label, &at.press)
                {
                    return self.pressed_in_place(pin, words, at, true, width);
                }
                let enabled = self.conn.is_some() && !self.unsure && pin.updating.is_none() && !held && !sending;
                let press = PinsMsg::Press { pin: self.of(pin), action, row: row.clone(), button: id.clone() };
                if enabled && row.is_none() {
                    self.buttons.entry(self.of(pin)).or_default().push(press.clone());
                }
                let button = Button::new(label).id(id).default(default).enabled(enabled).max_width(width).on_click(cx.msg(H::pin_msg(press))).into_element();
                let button = if enabled { self.control(button) } else { button };
                if self.in_row_block || row.is_some() {
                    return button;
                }
                match at.and_then(|at| self.press_said(pin, &at, stands, width)) {
                    Some(line) => div().flex().flex_col().gap(px(m::TIGHT)).w_full().child(button).child(line).into_element(),
                    None => button,
                }
            }
            "grid" => self.pin_grid(cx, pin, block, width, count, depth),
            "picture" => {
                let key = prop_text(block, data, "picture");
                self.pin_picture(cx, pin, &key, prop_text(block, data, "caption"), (at, 0), None, width)
            }
            "pictures" => self.pin_pictures(cx, pin, block, width, at),
            "command" => self.pin_command(cx, pin, block, width, *count),
            "file" => self.pin_file_block(cx, pin, block, width, at),
            "section" => self.pin_section(cx, pin, block, width, count, depth),
            "steps" => self.pin_steps(cx, pin, block, width, at),
            "callout" => self.pin_callout(cx, pin, block, width, at),
            "time" => self.pin_time(cx, pin, block, width, at),
            "facts" => self.pin_facts(cx, pin, block, width, at),
            "tick" => self.pin_tick(cx, pin, block, width),
            "attach" => self.pin_attach_block(cx, pin, block, width, at),
            "" => note(olo_kit::words::tr("(A block with no \"type\".)").into()),
            other => note(olo_kit::tr!("(This app doesn’t know the block “{}”.)", other)),
        }
    }

    /// A `grid` block: `columns` ({title, width | share, align}) over `rows` ({key, cells}),
    /// each cell words or blocks, every row as tall as its tallest cell; folded under each
    /// other where its columns don't fit (`WrapTable`).
    fn pin_grid<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, count: &mut usize, depth: usize) -> Element {
        // (Its place among the pin's grids: two with the same row keys are told apart. Every
        // grid counted, an empty one too, as its host counts them (`pin_view::item_acted`),
        // so a grid's place doesn't move as another's rows come and go.)
        let grid = self.grids;
        self.grids += 1;
        let data = self.binding(pin);
        let columns: Vec<WrapColumn> = block
            .get("columns")
            .and_then(Value::as_array)
            .map(|cols| {
                cols.iter()
                    .take(GRID_COLUMNS)
                    .map(|c| match c {
                        Value::Object(map) => {
                            let title = blocks::in_app_words(block, map.get("title")).unwrap_or_else(|| map.get("title").map(said).unwrap_or_default());
                            let column = match map.get("width").and_then(Value::as_f64) {
                                Some(w) => WrapColumn::points(title, (w as f32).clamp(24.0, 640.0)),
                                None => WrapColumn::share(title, map.get("share").and_then(Value::as_f64).map_or(1.0, |s| (s as f32).clamp(0.1, 100.0))),
                            };
                            if map.get("align").and_then(Value::as_str) == Some("right") { column.end() } else { column }
                        }
                        other => WrapColumn::share(said(other), 1.0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        if columns.is_empty() {
            return self.set.note(olo_kit::words::tr("(A grid needs \"columns\".)")).dim(true).wrap(true).into_element();
        }
        let rows = match prop(block, data, "rows") {
            Value::Array(rows) => rows,
            _ => Vec::new(),
        };
        if rows.is_empty() {
            let empty = prop_text(block, data, "empty");
            return self.set.note(if empty.is_empty() { olo_kit::words::tr("Nothing yet.").to_owned() } else { empty }).dim(true).height(m::LABEL_ROW).into_element();
        }
        // (Rows read from the data are its words as they are: a decision that quotes
        // "{{x}}" keeps it.)
        let from_data = data.is_none() || matches!(block.get("rows"), Some(Value::String(_)));
        let cells_data = if from_data { None } else { data };
        let across = columns.len();
        let ends: Vec<bool> = columns.iter().map(|c| c.end).collect();
        let named = prop_text(block, data, "name");
        let mut table = WrapTable::new(if named.is_empty() { pin.title.clone() } else { named }, columns, width);
        let widths: Vec<f32> = (0..across).map(|c| table.cell_width(c)).collect();
        let folds = table.folds();
        if folds {
            self.asks.narrow.insert(self.path.clone());
        } else {
            self.asks.narrow.remove(&self.path);
        }
        // (What Find marks in it: a row's words, in whichever cells they are. Asked while its
        // rows still read from the data: with `literal` set, one that takes them from there
        // had none.)
        let things = self.find_things(pin);
        // (A grid in a cell of another's row puts that row back as it ends.)
        let (outer_row, outer_literal) = (self.row.take(), self.literal);
        self.literal = from_data;
        for (at, row) in rows.iter().take(GRID_ROWS).enumerate() {
            self.row = None;
            let found = if outer_row.is_none() { self.found_in_item(pin, &things, at) } else { olo_kit::found::now() };
            self.path.push(at);
            if outer_row.is_none() {
                self.find_row(pin, &self.path.clone(), found.as_ref());
            }
            let (key, cells) = match row {
                Value::Object(map) => (map.get("key").map(said).filter(|k| !k.is_empty()).unwrap_or_else(|| at.to_string()), map.get("cells").and_then(Value::as_array).cloned().unwrap_or_default()),
                Value::Array(cells) => (at.to_string(), cells.clone()),
                other => (at.to_string(), vec![other.clone()]),
            };
            // (Its buttons off while its press stands: till its answer and a set of the pin
            // after it, or till the button pressed is gone from it, its agent having acted.
            // What became of it is said in its last cell.)
            let pressed = self.row_press(pin, grid, &key);
            let acted = pressed.as_ref().is_some_and(|at| at.local.is_none() && !cells.iter().any(|c| olo_armada_proto::pin_view::has_button(c, cells_data, &at.press.action)));
            let stands = pressed.as_ref().is_some_and(|at| self.stands(pin, at, acted));
            self.row = Some(RowDrawn { grid, key: key.clone(), held: stands, pressed: pressed.clone(), buttons: 0, folded: folds });
            let mut row_said = pressed.and_then(|at| self.press_said(pin, &at, stands, widths[across - 1]));
            // (In a row with buttons, words stand on their labels' line, not 3.5 points above
            // it: cells are set at their tops, and a button is taller than a line. Each cell's
            // words are dropped by whole device pixels, `Button::words_drop`, in their own size
            // and face. Folded, each cell is under its column's title, and stays at its top.)
            let buttons = !folds && cells.iter().any(is_buttons);
            let mut drawn = Vec::with_capacity(across);
            for (c, w) in widths.iter().enumerate() {
                let given = cells.get(c).unwrap_or(&Value::Null);
                // (Folded, a cell with nothing in it is left out, title and all: not the
                // last, where a press is said.)
                if folds && olo_armada_proto::pin_view::blank_cell(cells_data, given) && !(c + 1 == across && row_said.is_some()) {
                    drawn.push(None);
                    continue;
                }
                self.path.push(c);
                let mut cell = olo_kit::found::marking(found.clone(), || self.grid_cell(cx, pin, given, *w, count, depth + 1));
                if buttons && let Some((size, mono)) = first_words(given, self.set) {
                    let font = if mono { style::mono_font(FontWeight::NORMAL) } else { style::ui_font(FontWeight::NORMAL) };
                    let drop = Button::words_drop(cx.text_system(), olo_kit::scale_factor(), size, font);
                    let lowered = div().w_full().flex().flex_col().pt(px(drop));
                    cell = if ends[c] { lowered.items_end() } else { lowered }.child(cell).into_element();
                }
                // (Said where its buttons were pressed: the row's last cell.)
                if c + 1 == across
                    && let Some(line) = row_said.take()
                {
                    cell = div().flex().flex_col().gap(px(4.0)).w_full().child(cell).child(line).into_element();
                }
                // (The row Find is on, brought into view by its cell of words that has them, or by
                // the block of a cell that does.)
                if self.finds_cell() {
                    cell = self.find_held(found.as_ref(), cell);
                }
                self.path.pop();
                drawn.push(Some(cell));
            }
            self.path.pop();
            if outer_row.is_none() {
                self.find_row_done(found.as_ref(), &mut drawn);
            }
            // (To agents a row is its first cell's words, else its key.)
            let named = cells.first().map(|c| match c {
                Value::Object(map) => map.get("text").map(|t| said(&bound_value(cells_data, t))).unwrap_or_default(),
                Value::Array(_) => String::new(),
                other => said(&bound_value(cells_data, other)),
            });
            table = table.row_of(named.filter(|n| !n.is_empty()).unwrap_or(key), drawn);
        }
        self.row = outer_row;
        self.literal = outer_literal;
        let mut col = div().flex().flex_col().gap(px(4.0)).w_full().child(table);
        if rows.len() > GRID_ROWS {
            col = col.child(self.set.note(olo_kit::words::count((rows.len() - GRID_ROWS) as u64, "and 1 more", "and {n} more")).dim(true).height(m::LABEL_ROW));
        }
        col.into_element()
    }

    /// A grid's cell, `width` across: words (a string, a number; or {text, bold, dim, small,
    /// mono, tone}), a block, or blocks (buttons alone go side by side, and on to the next
    /// line where they don't fit).
    fn grid_cell<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, cell: &Value, width: f32, count: &mut usize, depth: usize) -> Element {
        match cell {
            Value::Null => div().into_element(),
            Value::Array(blocks) => {
                let buttons = blocks.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("button"));
                let mut held = if buttons { div().flex().flex_row().flex_wrap().gap(px(m::TIGHT)) } else { div().flex().flex_col().gap(px(m::TIGHT)) }.w_full();
                for (nth, block) in blocks.iter().take(olo_armada_proto::pin_view::CELL_BLOCKS).enumerate() {
                    held = held.child(self.cell_block(cx, pin, nth, block, width, count, depth));
                }
                held.into_element()
            }
            Value::Object(map) if map.contains_key("type") => self.cell_block(cx, pin, 0, cell, width, count, depth),
            Value::Object(map) => {
                let mut words = map.clone();
                words.insert("type".into(), Value::String("text".into()));
                self.cell_block(cx, pin, 0, &Value::Object(words), width, count, depth)
            }
            // (Its words cleaned and cut as a text block's: given as they are, a cell's
            // hidden marks and its length went to the screen unchecked.)
            other => {
                let raw = said(&bound_value(self.binding(pin), other));
                self.cell_words += 1;
                let part = self.cell_words;
                self.words(cx, pin, (usize::MAX, part), &raw, MOST_TEXT, true, words::Look::default(), width)
            }
        }
    }

    /// [`Self::pin_block`] of `block`, the `nth` of the grid's cell being drawn, `depth` deep.
    #[allow(clippy::too_many_arguments)]
    fn cell_block<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, nth: usize, block: &Value, width: f32, count: &mut usize, depth: usize) -> Element {
        self.path.push(nth);
        let drawn = self.pin_block(cx, pin, block, width, count, depth);
        self.path.pop();
        drawn
    }

    /// A `row` block's `children` (each one's place in the view's, then they), `width` across:
    /// they share it (a button, as wide as its words, and to the right where the row says
    /// `"align": "end"`).
    #[allow(clippy::too_many_arguments)]
    fn pin_row<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, (nths, children): (&[usize], &[Value]), width: f32, count: &mut usize, depth: usize, at: usize) -> Element {
        let data = self.binding(pin);
        let gap = m::SPACING;
        let is_button = |c: &Value| c.get("type").and_then(Value::as_str) == Some("button");
        let buttons = children.iter().filter(|c| is_button(c)).count();
        let others = children.len() - buttons;
        // (What its buttons take, as wide as their words.)
        let buttons_w: f32 = children
            .iter()
            .filter(|c| is_button(c))
            .map(|c| (f32::from(style::text_width(SharedString::from(prop_text(&blocks::app_block(c), data, "label")), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))) + 30.0).max(72.0))
            .sum::<f32>()
            + gap * (buttons.max(1) - 1) as f32;
        // (Words beside words are set at their tops: at their feet, a short one
        // beside a long one stood at the long one's last line. Beside a control,
        // at their feet, where its label ends and it begins.)
        let control = |c: &Value| matches!(c.get("type").and_then(Value::as_str), Some("button" | "field" | "checkbox" | "select" | "tick"));
        let controls = children.iter().any(control);
        let aligned = |row: olo_kit::Element| match block.get("align").and_then(Value::as_str) {
            Some("end") => row.justify_end().items_center(),
            Some("center") => row.justify_center().items_center(),
            _ if controls => row.items_end(),
            _ => row.items_start(),
        };
        // (A pin too narrow for its fields beside its buttons has the buttons
        // under them: a check box ran under the button after it in a third of
        // the screen's width. Buttons too many for one line go on to the next.
        // Fields and words too many for ROW_SHARE each fold into lines of as many
        // as have it, each the same share: eight stats at 60 points each ran 250
        // points out of a box of 262.)
        let beside =
            others == 0 || if buttons == 0 { width - gap * (others as f32 - 1.0) >= others as f32 * ROW_SHARE } else { width - buttons_w - gap * others as f32 >= others as f32 * ROW_SHARE };
        if !beside {
            let per_line = (((width + gap) / (ROW_SHARE + gap)).floor() as usize).clamp(1, others);
            let each = (width - gap * (per_line as f32 - 1.0)) / per_line as f32;
            if per_line < others {
                self.decide(format!("row {at}: its {others} blocks in lines of {per_line}, {each:.0} points each (all beside each other, each would have less than {ROW_SHARE:.0})"));
            }
            let mut lines = div().flex().flex_col().gap(px(self.set.between)).w_full();
            let mut line = aligned(div().flex().flex_row().gap(px(gap)).w_full());
            let mut in_line = 0;
            let mut pressed = aligned(div().flex().flex_row().flex_wrap().gap(px(gap)).w_full());
            for (nth, child) in nths.iter().zip(children) {
                if is_button(child) {
                    pressed = pressed.child(div().flex_shrink_0().child(self.pin_child(cx, pin, *nth, child, width, count, depth)));
                    continue;
                }
                if in_line == per_line {
                    lines = lines.child(line);
                    line = aligned(div().flex().flex_row().gap(px(gap)).w_full());
                    in_line = 0;
                }
                line = line.child(div().w(px(each)).flex_shrink_0().min_w_0().child(self.pin_child(cx, pin, *nth, child, each, count, depth)));
                in_line += 1;
            }
            lines = lines.child(line);
            if buttons > 0 {
                lines = lines.child(pressed);
            }
            return lines.into_element();
        }
        let sharing = others.max(1) as f32;
        let each = ((width - gap * (children.len() as f32 - 1.0) - buttons_w) / sharing).max(60.0);
        let mut row = aligned(div().flex().flex_row().gap(px(gap)).w_full());
        if others == 0 {
            row = row.flex_wrap();
        }
        for (nth, child) in nths.iter().zip(children) {
            // (A button has the room its words take, kept for it above: held to
            // the others' share, its words were cut beside room to spare.)
            let drawn = self.pin_child(cx, pin, *nth, child, if is_button(child) { width } else { each }, count, depth);
            row = row.child(if is_button(child) { div().flex_shrink_0().child(drawn) } else { div().flex_1().min_w_0().child(drawn) });
        }
        row.into_element()
    }

    /// Of a row block's buttons (`children`), the one whose press is said under the row:
    /// this app's own, else the latest its host keeps; whether it stands, and its control's
    /// `pressed` words where it has them.
    fn row_block_press<'a>(&self, pin: &PinInfo, children: impl Iterator<Item = &'a Value>) -> Option<(press::At, bool, Option<String>)> {
        let data = self.binding(pin);
        children
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("button"))
            .filter_map(|c| {
                let c = blocks::app_block(c);
                let (label, action) = button_words(&c, data);
                let at = self.press_on(pin, &action, None)?;
                let words = self.pressed_words(pin, &c, &label, &at.press);
                Some((at, words))
            })
            .max_by_key(|(at, _)| (at.local.is_some(), pin.presses.iter().position(|p| p.id == at.press.id)))
            .map(|(at, words)| {
                let stands = self.stands(pin, &at, false);
                (at, stands, words)
            })
    }

    /// The data a view's strings are read against, where what is drawn is the view's; none
    /// where it came out of the data (a grid's rows read from it), whose words are as they
    /// are.
    fn binding<'a>(&self, pin: &'a PinInfo) -> Option<&'a Value> {
        (!self.literal).then_some(&pin.data)
    }

    /// A bar of how far something is (a `progress` block's, a `steps` block's done), in
    /// neutral slate, its label over it and its figure at its right in primary ink (under
    /// it, where the two don't fit side by side: the figure is never cut), a progress bar to
    /// agents with its name and figure.
    #[allow(clippy::too_many_arguments)]
    fn bar_with_figure(&mut self, label: String, figure: String, fraction: f32, width: f32, name: &str, tone: Option<&'static str>, detail: &str) -> Element {
        let set = self.set;
        let figure_w = set.width(&figure) + 2.0;
        let bar = Self::bar_canvas(&label, &figure, Some(fraction), tone).flex_1().min_w(px(BAR_LEAST)).h(px(m::LABEL_ROW)).into_element();
        // (With a tone, its figure in the tone's ink too: the bar's colour never says it
        // alone.)
        let p = theme::palette();
        let ink = match tone {
            Some("warning") => Some(warning_ink_on(p.panel_background, &p)),
            Some("error") => Some(style::c(olo_theme::readable(p.failure, p.panel_background, 4.5))),
            _ => None,
        };
        let figure_el = |figure: String| {
            let words = set.words(figure).height(m::LABEL_ROW);
            match ink {
                Some(ink) => words.color(ink),
                None => words,
            }
        };
        // (Its detail small and secondary, 2 points under the bar (in the middle of its
        // row), two lines at most, whole in its tip.)
        let detail_el = (!detail.trim().is_empty()).then(|| {
            let (lines, cut) = two_lines(detail, width, self.set.small);
            let mut words = div().flex().flex_col().w_full().mt(px(2.0 - (m::LABEL_ROW - 8.0) / 2.0));
            for each in lines {
                words = words.child(self.set.note(each).dim(true).cut_words(true).height(m::LABEL_ROW));
            }
            if cut { olo_kit::tip::on(words.into_element(), format!("pin bar {name}"), detail.to_owned()) } else { words.into_element() }
        });
        let mut col = div().flex().flex_col().w_full();
        if !label.is_empty() {
            let (label, said) = label_lines(label, width, self.set.small);
            if let Some(said) = said {
                self.decide(format!("{name}: {said}"));
            }
            col = col.child(label);
        }
        // (Its figure whole: where it and the least of a bar don't fit beside each
        // other, it goes under the bar.)
        if figure_w + m::TIGHT + BAR_LEAST > width {
            self.decide(format!("{name}: its figure “{figure}” under its bar"));
            col = col.child(div().flex().w_full().child(bar));
            if let Some(detail) = detail_el {
                col = col.child(detail);
            }
            return col.child(figure_el(figure)).into_element();
        }
        col = col.child(div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().child(bar).child(div().w(px(figure_w)).flex_shrink_0().child(figure_el(figure))));
        if let Some(detail) = detail_el {
            col = col.child(detail);
        }
        col.into_element()
    }

    /// What a block decided to fit, said to the agent its pin is drawn for (nothing in the
    /// tab).
    fn decide(&mut self, said: String) {
        if let Some(decided) = self.decided.as_mut()
            && decided.len() < olo_armada_proto::PIN_DRAWN_WORDS_MOST
            && !decided.contains(&said)
        {
            decided.push(said);
        }
    }

    /// The pictures' sizes waiting to be made started on workers, as many at once as
    /// [`pin_pictures::MAKING_AT_ONCE`].
    pub(crate) fn make_pictures<H: PinHost>(&mut self, cx: &mut Cx<H>) {
        while let Some((sha256, device, bytes)) = self.pictures.next_make() {
            cx.work(move || pin_pictures::make(&bytes, device), move |img| H::pin_msg(PinsMsg::Made(sha256, device, img)));
        }
    }

    /// Pin `pin`'s picture `key`, `width` across at most (never more than its pixels: it
    /// isn't enlarged), its caption under it and (`mark`) a word over it; a box of its shape
    /// until it comes, or saying why it can't be shown. Clicked, it opens whole.
    #[allow(clippy::too_many_arguments)]
    fn pin_picture<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, key: &str, caption: String, place: words::WordsAt, mark: Option<&'static str>, width: f32) -> Element {
        let Some(pic) = pin.pictures.iter().find(|p| p.key == key).cloned() else {
            self.spend_words(pin, &caption, MOST_ITEM, false);
            return self.set.note(olo_kit::tr!("(This pin has no picture “{}”.)", key)).dim(true).wrap(true).into_element();
        };
        // (Its caption's words, links found in them, as its pin's other words are.)
        let linked = self.linked(pin, &caption, MOST_ITEM, false);
        let caption = linked.text.clone();
        let caption_el = self.linked_words(cx, pin, place, linked, words::Look::small_dim(), width);
        let ((w, h), device) = pin_pictures::fitted((pic.width, pic.height), width, self.pictures.scale());
        let shown = match (self.conn.clone(), self.tree.clone()) {
            (Some(conn), Some(tree_id)) => {
                let (shown, start) = self.pictures.shown(&pic.sha256, &pic.item_id, device);
                match start {
                    Start::Nothing => {}
                    // (Fetched on a thread of its own: a slow host never holds a worker.)
                    Start::Fetch => {
                        let (to, sha256, item_id) = (cx.messenger(), pic.sha256.clone(), pic.item_id.clone());
                        let stop = self.pictures.preview_stop();
                        let fetching = std::thread::Builder::new().name("armada-pin-picture".into()).spawn(move || {
                            let got = pin_pictures::fetch(&conn, &tree_id, &item_id, &sha256, stop.as_deref()).map(Arc::new);
                            to.send(H::pin_msg(PinsMsg::Fetched(sha256, got)));
                        });
                        if let Err(e) = fetching {
                            self.pictures.fetched(&pic.sha256, Err(Failure { why: e.to_string(), link: true }));
                        }
                    }
                    // (Its size new: made once it has rested, if still drawn.)
                    Start::Rest => cx.after(self.pictures.rest, H::pin_msg(PinsMsg::Rested(pic.sha256.clone(), device))),
                }
                shown
            }
            _ => Shown::Waiting,
        };
        let name: SharedString = if caption.is_empty() { pic.name.clone().into() } else { caption.clone().into() };
        let value = pin_pictures::said_of(&pic.name, pic.width, pic.height, pic.size, &pic.sha256);
        let (img, failed) = match shown {
            Shown::Ready(img, made) => (Some((img, made)), None),
            Shown::Failed(why) => (None, Some(why)),
            Shown::Waiting => (None, None),
        };
        let ready = img.is_some();
        let box_h = if failed.is_some() { h.max(56.0) } else { h };
        let paint_key = style::key((&pic.sha256, device, img.as_ref().map(|(_, made)| *made), failed.is_some()));
        let (agent_name, waiting) = (name.clone(), !ready && failed.is_none());
        let mut face = olo_kit::control_canvas(move |g, b, state| {
            let p = theme::palette();
            let r = style::snap_centred(g, b.center(), f32::from(b.size.width), f32::from(b.size.height));
            match &img {
                Some((img, made)) if *made == device => {
                    let _ = g.paint_image(r, Default::default(), img.clone(), 0, false);
                }
                // (Made at another size, while the new one rests: at its own pixels, from the
                // box's corner, cut to the box. Never stretched, never gone back to the box.)
                Some((img, made)) => {
                    let s = g.scale_factor();
                    let own = olo_kit::Bounds::from_corners(r.origin, olo_kit::point(r.origin.x + px(made.0 as f32 / s), r.origin.y + px(made.1 as f32 / s)));
                    style::fill_rect(g, r, style::shade(&p, p.panel_background, 1.06));
                    g.with_content_mask(Some(olo_kit::ContentMask { bounds: r }), |g| {
                        let _ = g.paint_image(own, Default::default(), img.clone(), 0, false);
                    });
                }
                None => {
                    style::fill_rect(g, r, style::shade(&p, p.panel_background, 1.06));
                    if waiting {
                        g.paint_unfinished();
                    }
                }
            }
            // (A hairline round it: a picture with a light edge would melt into the panel.)
            let line = style::shade(&p, p.panel_background, 1.3);
            style::hline(g, r.left(), r.right(), r.top(), line);
            style::hline_above(g, r.left(), r.right(), r.bottom(), line);
            style::vline(g, r.left(), r.top(), r.bottom(), line);
            style::vline_left_of(g, r.right(), r.top(), r.bottom(), line);
            if state.focused {
                style::frame_rect(g, r, style::c(p.keyboard_navigation));
            }
            g.agent(olo_kit::agent::Node {
                role: "Image",
                name: Some(agent_name.clone()),
                value: Some(value.clone()),
                bounds: r,
                enabled: true,
                clickable: ready,
                focused: state.focused,
                ..Default::default()
            });
        })
        .paint_key(paint_key)
        .absolute()
        .inset_0();
        if ready {
            let open = PinsMsg::OpenPicture(Arc::new(pic.clone()), pin.tree_id.clone(), name.to_string());
            if let Some(keys) = self.keys.last_mut() {
                let h = olo_kit::FocusHandle::new();
                face = face.with_focus_handle(&h);
                keys.pictures.push((h, open.clone()));
            }
            let click = open.clone();
            face = face.tab_stop().keeps_focus().cursor(olo_kit::CursorStyle::PointingHand).on_mouse_down(MouseButton::Left, cx.msg(H::pin_msg(click))).on_key_down(cx.listener(
                move |this: &mut H, e: &olo_kit::KeyDownEvent, cx| {
                    if !e.keystroke.modifiers.modified() && matches!(e.keystroke.key.as_str(), "space" | "enter") {
                        cx.stop_propagation();
                        this.message(H::pin_msg(open.clone()), cx);
                    }
                },
            ));
        }
        let mut picture = div().relative().w(px(w)).h(px(box_h)).flex_shrink_0().child(face);
        if let Some(why) = failed {
            let said = olo_kit::tr!("This picture can’t be shown: {}.", why);
            picture = picture.flex().items_center().justify_center().p(px(m::TIGHT)).child(self.set.note(said).dim(true).wrap(true));
        }
        let mut col = div().flex().flex_col().gap(px(m::TIGHT)).w_full();
        if let Some(mark) = mark {
            col = col.child(self.set.note(mark).bold(true).height(m::LABEL_ROW));
        }
        col = col.child(picture);
        if !caption.trim().is_empty() {
            col = col.child(caption_el);
        }
        col.into_element()
    }

    /// A `pictures` block: its `items` ({picture, caption, mark}), twelve at most; in cells
    /// of [`PICTURE_CELL`] points across a wide pin, else one under another; a "before"
    /// followed by an "after" side by side from [`PAIR_BESIDE`] points.
    fn pin_pictures<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, place: usize) -> Element {
        let data = self.binding(pin);
        let items: Vec<Value> = match prop(block, data, "items") {
            Value::Array(items) => items.into_iter().take(olo_armada_proto::PIN_PICTURES_MOST).collect(),
            _ => Vec::new(),
        };
        // (Items read from the data are its words as they are.)
        let items_data = if matches!(block.get("items"), Some(Value::String(_))) { None } else { data };
        if items.is_empty() {
            return self.set.note(olo_kit::words::tr("(Pictures need \"items\": [{\"picture\": KEY}].)")).dim(true).wrap(true).into_element();
        }
        let gap = m::SPACING;
        // (Cells of their own width across a wide pin, not stretched to fill it: a resize
        // changes none of them but where they wrap. One under another in a column.)
        let cell = if pin.is_wide() { PICTURE_CELL.min(width) } else { width };
        let half = ((width - gap) / 2.0).floor();
        let mark_of = |item: &Value| item.get("mark").and_then(Value::as_str).map(str::to_owned);
        let text = |item: &Value, key: &str| item.get(key).map(|v| said(&bound_value(items_data, v))).unwrap_or_default();
        let mut col = div().flex().flex_col().gap(px(gap)).w_full();
        let mut flow: Vec<Element> = Vec::new();
        let mut at = 0;
        while at < items.len() {
            let item = &items[at];
            let pair = mark_of(item).as_deref() == Some("before") && items.get(at + 1).and_then(mark_of).as_deref() == Some("after");
            if !pair {
                flow.push(div().w(px(cell)).flex_shrink_0().child(self.pin_picture(cx, pin, &text(item, "picture"), text(item, "caption"), (place, at as u32), None, cell)).into_element());
                at += 1;
                continue;
            }
            // (A pair on a line of its own, after what came before it.)
            if !flow.is_empty() {
                col = col.child(div().flex().flex_row().flex_wrap().items_start().gap(px(gap)).w_full().children(std::mem::take(&mut flow)));
            }
            let next = &items[at + 1];
            let beside = width >= PAIR_BESIDE;
            let each = match (beside, pin.is_wide()) {
                (true, true) => (2.0 * PICTURE_CELL).min(half),
                (true, false) => half,
                (false, _) => width,
            };
            let before = self.pin_picture(cx, pin, &text(item, "picture"), text(item, "caption"), (place, at as u32), Some("Before"), each);
            let after = self.pin_picture(cx, pin, &text(next, "picture"), text(next, "caption"), (place, at as u32 + 1), Some("After"), each);
            let both = if beside { div().flex().flex_row().items_start().gap(px(gap)).w_full() } else { div().flex().flex_col().gap(px(gap)).w_full() };
            col = col.child(both.child(div().w(px(each)).flex_shrink_0().child(before)).child(div().w(px(each)).flex_shrink_0().child(after)));
            at += 2;
        }
        if !flow.is_empty() {
            col = col.child(div().flex().flex_row().flex_wrap().items_start().gap(px(gap)).w_full().children(flow));
        }
        col.into_element()
    }

    /// A `command` block: its `command` in a monospaced well, every line whole and as it is
    /// (a tab as one, to the next eighth column), a dozen lines high at most and scrolled
    /// both ways where it is more, under its `label` and a Copy button, which puts exactly
    /// those lines on the clipboard, one "\n" between each and none after the last (blank
    /// lines at its end are neither shown nor copied). Nothing runs it. What doesn't show as
    /// itself ([`unseen`]: a control, a carriage return, a mark that turns text's direction,
    /// a space of no width, a line separator, a tag) is drawn as itself ("<U+202E>") and said
    /// under it, and the command isn't offered to copy; nor is one that holds a script
    /// written right to left, drawn here in another order than it is copied
    /// ([`right_to_left`]), nor one of more than `pin_view::COMMAND_LINES` lines, the rest of which
    /// isn't shown. (A person pastes it into a shell, as root at times: what is copied is
    /// what they read.)
    fn pin_command<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, at: usize) -> Element {
        let data = self.binding(pin);
        let words = prop_text(block, data, "command");
        let (lines, unshown) = command_lines(&words);
        let mut hidden: Vec<char> = words.chars().filter(|c| *c != '\n' && *c != '\t' && unseen(*c)).collect();
        hidden.sort_unstable();
        hidden.dedup();
        let turned = words.chars().any(right_to_left);
        let copied_words = lines.join("\n");
        let shown: Vec<String> = lines.iter().map(|line| command_line(line)).collect();
        // (What Find marks in it: its label, and its lines; the one it is on brought into view
        // in its well.)
        let things = self.find_things(pin);
        let found_label = self.found_in(pin, things.iter().filter(|t| t.item.is_none()));
        let found: Vec<Option<olo_kit::found::Found>> = if things.is_empty() { Vec::new() } else { (0..shown.len()).map(|i| self.found_in_item(pin, &things, i)).collect() };
        let on = found.iter().position(|f| f.as_ref().is_some_and(|f| f.current));
        // (Its longest line measured once for its words.)
        let kept = self.commands.entry((pin.name.clone(), at)).or_default();
        let said_key = style::key(&shown);
        let longest = match kept.measured {
            Some((key, longest)) if key == said_key => longest,
            _ => {
                let mono = style::mono_font(FontWeight::NORMAL);
                let longest = shown.iter().map(|l| f32::from(style::text_width(SharedString::from(l.clone()), style::PLAIN_SIZE, mono.clone()))).fold(0.0, f32::max).ceil();
                kept.measured = Some((said_key, longest));
                longest
            }
        };
        let scroll = kept.scroll.clone();
        let tall = shown.len() > COMMAND_ROWS;
        // (Inside the well's frame, with room each side, beside its bar where it has one.)
        let room = width - 4.0 - if tall { olo_kit::widgets::SCROLL_BAR } else { 0.0 };
        let inner = longest + 2.0 * m::TIGHT;
        let sideways = inner > room;
        if let Some(line) = on.or_else(|| self.first_in_row(&things)).filter(|_| self.find_seeks()) {
            let top = m::TIGHT + line as f32 * m::LABEL_ROW;
            scroll.reveal_in_middle(cx, px(top), px(top + m::LABEL_ROW));
            // (And across, its first word looked for: a line may be far longer than its well.)
            if let Some(word) = self.first_found(&shown[line]) {
                let to = |end: usize| px(m::TIGHT + f32::from(style::text_width(SharedString::from(shown[line][..end].to_owned()), style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL))));
                scroll.reveal_across(cx, to(word.start), to(word.end));
            }
        }
        let mut content = div().w(px(inner.max(room))).p(px(m::TIGHT)).flex().flex_col();
        for (i, line) in shown.into_iter().enumerate() {
            content = content.child(self.marked(found.get(i).cloned().flatten(), |_| StringView::new(line).mono(true).height(m::LABEL_ROW).into_element()));
        }
        let rows = lines.len().clamp(1, COMMAND_ROWS) as f32;
        let well_h = rows * m::LABEL_ROW + 2.0 * m::TIGHT + 4.0 + if sideways { olo_kit::widgets::SCROLL_BAR } else { 0.0 };
        let well = div().h(px(well_h)).w_full().flex_shrink_0().child(ScrollView::new(&scroll).vertical(tall).horizontal(sideways).child(content));
        let offered = hidden.is_empty() && !turned && unshown == 0 && !copied_words.is_empty();
        let id = (self.of(pin), at, said_key);
        let copied = self.copied.as_deref() == Some(&id);
        let copy_msg = PinsMsg::Copy(id, copied_words);
        let copy =
            Button::new(if copied { "Copied" } else { "Copy" }).id(format!("pin {} copy {at}", pin.name)).small().min_width(64.0).enabled(offered).on_click(cx.msg(H::pin_msg(copy_msg.clone())));
        let copy = if offered { self.control(copy) } else { copy.into_element() };
        let label = clean(&prop_text(block, data, "label"), MOST_LABEL);
        let label = self.marked(found_label.clone(), |pane| pane.set.note(label).dim(true).cut(true).height(m::LABEL_ROW).into_element());
        let head = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().child(div().flex_1().min_w_0().child(label)).child(div().flex_shrink_0().child(copy));
        let current = on.map_or(found_label, |line| found[line].clone());
        let shown = self.find_held(current.as_ref(), div().flex().flex_col().gap(px(4.0)).w_full().child(head).child(well).into_element());
        let mut col = div().flex().flex_col().gap(px(4.0)).w_full().child(shown);
        if offered && let Some(keys) = self.keys.last_mut() {
            let h = olo_kit::FocusHandle::new();
            col = col.with_focus_handle(&h);
            keys.copies.push((h, copy_msg));
        }
        if !hidden.is_empty() {
            let names = hidden.iter().map(|c| format!("U+{:04X}", u32::from(*c))).collect::<Vec<_>>().join(", ");
            let said = if hidden.len() == 1 {
                olo_kit::tr!("This holds {}, which doesn’t show: it isn’t offered to copy.", names)
            } else {
                olo_kit::tr!("This holds {}, which don’t show: it isn’t offered to copy.", names)
            };
            col = col.child(self.set.note(said).wrap(true));
        }
        if turned {
            col = col.child(
                self.set.note(olo_kit::tr!("This holds words written right to left, which aren’t drawn here in the order they’d be copied: it isn’t offered to copy.")).wrap(true),
            );
        }
        if unshown > 0 {
            let said = olo_kit::words::count(unshown as u64, "1 more line isn’t shown: it isn’t offered to copy.", "{n} more lines aren’t shown: it isn’t offered to copy.");
            col = col.child(self.set.note(said).wrap(true));
        }
        col.into_element()
    }
}

/// A pin table's cell as a number, where it is one: "1.5", "-2", "+3", "42%".
fn table_number(text: &str) -> Option<f64> {
    let text = text.trim();
    let text = text.strip_suffix('%').unwrap_or(text).trim_end();
    text.strip_prefix('+').unwrap_or(text).parse::<f64>().ok().filter(|n| n.is_finite())
}

#[cfg(test)]
#[path = "../../../tools/dev/test_socket.rs"]
mod test_socket;

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::mpsc;
    use std::time::Duration;

    use olo_armada_proto::files::{FILES_HEADER, FileAsk, FileHeader};
    use olo_armada_proto::pin_board::COMMENT_CHANGED;
    use olo_kit::WindowHandle;
    use olo_kit_base::commands::UiNode;
    use sha2::Digest as _;

    pub(super) const WAIT: Duration = Duration::from_secs(60);

    pub(super) fn ask<R: Send + 'static>(window: &WindowHandle<ArmadaApp>, f: impl FnOnce(&mut ArmadaApp, &mut Cx<ArmadaApp>) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        window.update(move |app, cx| {
            let answer = f(app, cx);
            cx.after_flush(move |_| {
                let _ = tx.send(answer);
            });
        });
        rx.recv_timeout(WAIT).expect("the window's looper answers")
    }

    /// Pin `name`, titled `title`, of b-x's: `view` over `data`, set at `stamp`.
    pub(super) fn pin(name: &str, title: &str, wide: bool, view: Value, data: Value, stamp: i64) -> PinInfo {
        serde_json::from_value(serde_json::json!({ "tree_id": "t", "name": name, "title": title, "owner": "b-x", "view": view, "data": data, "created_at": 1, "updated_at": stamp, "data_updated_at": stamp, "wide": wide })).unwrap()
    }

    /// Decisions as an agent pins them: a grid of what to decide, why, and the buttons.
    fn decisions(stamp: i64) -> PinInfo {
        let view = serde_json::json!({ "type": "grid", "columns": [{ "title": "Decision", "share": 2 }, { "title": "Why it waits on you", "share": 3 }, { "title": "", "width": 200 }], "rows": "{{decisions}}" });
        let buttons = serde_json::json!([{ "type": "button", "label": "Approve", "action": "approve", "default": true }, { "type": "button", "label": "Decline", "action": "decline" }]);
        let data = serde_json::json!({ "decisions": [
            { "key": "h1", "cells": ["Run the release’s suite in a machine of its own", { "text": "An agent’s session can’t run 38 of its tests, and the release waits on them.", "dim": true }, buttons] },
            { "key": "h2", "cells": ["Keep the old pins’ table for one more release", { "text": "An older app reads it as {{v1}}.", "dim": true }, buttons] },
        ] });
        pin("decisions", "Decisions", true, view, data, stamp)
    }

    /// The reasons of six decisions: one line, two or three, so the rows' tops fall at
    /// different places on the pixels; plain, but small in one and monospaced in another
    /// (each's words, whether small, whether monospaced).
    const WHY: [(&str, bool, bool); 6] = [
        ("Short.", false, false),
        ("An agent’s session can’t run 38 of its tests, and the release waits on them until a machine of its own is free.", false, false),
        ("Its reason is long enough to wrap in its column at this width, so its row is two lines tall.", true, false),
        ("cargo test -p olo-armada", false, true),
        (
            "Its client is half written and the other’s isn’t begun: the choice sets which is finished first, which of the two teams waits on the other for a week, and which of the partners’ migrations goes ahead before the end of the quarter, when their old endpoints are switched off.",
            false,
            false,
        ),
        ("Last.", false, false),
    ];

    /// A Decisions pin of [`WHY`]'s six rows, each with its Approve and Decline.
    fn decisions_rows() -> PinInfo {
        let view = serde_json::json!({ "type": "grid", "columns": [{ "title": "Code", "width": 52 }, { "title": "Decision", "share": 2 }, { "title": "Why it waits on you", "share": 3 }, { "title": "", "width": 200 }], "rows": "{{decisions}}" });
        let buttons = serde_json::json!([{ "type": "button", "label": "Approve", "action": "approve" }, { "type": "button", "label": "Decline", "action": "decline" }]);
        let rows: Vec<Value> = WHY.iter().enumerate().map(|(at, (why, small, mono))| serde_json::json!({ "key": format!("E{}", at + 1), "cells": [format!("E{}", at + 1), format!("Decision {}", at + 1), { "text": why, "dim": true, "small": small, "mono": mono }, buttons] })).collect();
        pin("decisions", "Decisions", true, view, serde_json::json!({ "decisions": rows }), 1)
    }

    /// The app on the Pins tab of tree t, showing `pins`, over `conn` where there is one.
    pub(super) fn on_pins(pins: Vec<PinInfo>, conn: Option<Arc<crate::transport::ArmadaConn>>, cx: &mut Cx<ArmadaApp>) -> ArmadaApp {
        on_pins_as_left(None, pins, conn, cx)
    }

    /// [`on_pins`], the window as it was `left`.
    fn on_pins_as_left(left: Option<crate::SavedWindowState>, pins: Vec<PinInfo>, conn: Option<Arc<crate::transport::ArmadaConn>>, cx: &mut Cx<ArmadaApp>) -> ArmadaApp {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(left, config, cx);
        // (With no host, marked as connecting: its tabs are shown, not the alert that
        // nothing is.)
        app.connecting = conn.is_none();
        app.conn = conn;
        app.active_tree = Some("t".into());
        app.tab = MainTab::Pins;
        app.pins_came(pins, cx);
        app
    }

    /// What [`pins_host`] says to the first press of a pin it refuses.
    pub(super) const REFUSED: &str = "b-x isn’t running: start it again, then press";

    // Either receiver can outlive the other. The last one wakes the
    // listener and joins it, even if the test has removed its socket.
    pub(super) struct HostFeed<T> {
        receiver: mpsc::Receiver<T>,
        _host: Arc<MockHost>,
    }

    impl<T> std::ops::Deref for HostFeed<T> {
        type Target = mpsc::Receiver<T>;

        fn deref(&self) -> &Self::Target {
            &self.receiver
        }
    }

    struct MockHost {
        stop: std::os::unix::net::UnixStream,
        listener: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for MockHost {
        fn drop(&mut self) {
            let _ = self.stop.shutdown(std::net::Shutdown::Both);
            if let Some(listener) = self.listener.take() {
                let _ = listener.join();
            }
        }
    }

    /// A host at `sock` that answers every request well but the first `refuse` presses on a
    /// pin ([`REFUSED`]), tells each to `asked`, and serves `items` (by item id) to a
    /// `FileAsk::Get`, telling each item asked for to `fetched` (`TREE/ITEM` where it is
    /// asked of a project other than t); a file put (`FileAsk::Put`) it takes whole, its
    /// path said as the daemon's is, telling `put HANDLE/NAME` there, but for one named
    /// "refused…".
    pub(super) fn pins_host(sock: &std::path::Path, items: Vec<(String, Vec<u8>)>, refuse: usize) -> (HostFeed<Request>, HostFeed<String>) {
        pins_host_saying(sock, items, refuse, |_| None)
    }

    /// What a test's host says to a request: its answer, or a daemon error in those words
    /// (or one of [`CODES`]), or nothing, the connection closed ([`HUNG_UP`]). None leaves the
    /// request to [`pins_host`]'s own answer.
    pub(super) type HostSays = fn(&Request) -> Option<Result<ResponseData, &'static str>>;

    /// See [`HostSays`].
    pub(super) const HUNG_UP: &str = "";
    const CODES: [&str; 5] = [COMMENT_CHANGED, "db_error", "busy", "daemon_unreachable", olo_armada_proto::PIN_PRESS_NOT_SENT];

    /// [`pins_host`] with the test's own answers (`says`) to the requests it has one for.
    pub(super) fn pins_host_saying(
        sock: &std::path::Path,
        items: Vec<(String, Vec<u8>)>,
        refuse: usize,
        says: impl Fn(&Request) -> Option<Result<ResponseData, &'static str>> + Clone + Send + 'static,
    ) -> (HostFeed<Request>, HostFeed<String>) {
        use std::io::{BufRead, Read as _, Write};
        use std::os::fd::AsRawFd;
        let listener = std::os::unix::net::UnixListener::bind(sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (stop, stopped) = std::os::unix::net::UnixStream::pair().unwrap();
        let (tx, asked) = mpsc::channel();
        let (got, fetched) = mpsc::channel();
        let items = Arc::new(items);
        let refuse = Arc::new(std::sync::atomic::AtomicUsize::new(refuse));
        let worker = std::thread::spawn(move || {
            let mut fds = [stopped.as_raw_fd(), listener.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
            loop {
                // SAFETY: both sockets stay open and the array holds both poll descriptors.
                if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return;
                }
                if fds[0].revents != 0 {
                    return;
                }
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) => continue,
                    Err(_) => return,
                };
                stream.set_nonblocking(false).unwrap();
                let (tx, got, items, refuse, says) = (tx.clone(), got.clone(), items.clone(), refuse.clone(), says.clone());
                std::thread::spawn(move || {
                    let mut out = stream.try_clone().unwrap();
                    let mut reader = std::io::BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).map_or(true, |n| n == 0) {
                            return;
                        }
                        let line = line.trim_end_matches(['\r', '\n']).to_owned();
                        if let Some(header) = line.strip_prefix(&format!("{FILES_HEADER} ")) {
                            if let Ok(FileHeader { ask: FileAsk::Put { handle, name, size, .. }, .. }) = serde_json::from_str::<FileHeader>(header) {
                                let refused = name.starts_with("refused");
                                let first = if refused { serde_json::json!({ "ok": false, "code": "io", "error": "the disk is full" }) } else { serde_json::json!({ "ok": true }) };
                                let _ = out.write_all(format!("{first}\n").as_bytes());
                                let mut bytes = vec![0u8; usize::try_from(size).unwrap_or(0)];
                                if reader.read_exact(&mut bytes).is_err() || refused {
                                    return;
                                }
                                let _ = got.send(format!("put {handle}/{name}"));
                                let _ = out.write_all(format!("{}\n", serde_json::json!({ "ok": true, "path": format!("/state/agents/{handle}/files/{name}") })).as_bytes());
                                return;
                            }
                            let Ok(FileHeader { ask: FileAsk::Get { tree_id, item_id }, .. }) = serde_json::from_str::<FileHeader>(header) else { return };
                            let _ = got.send(if tree_id == "t" { item_id.clone() } else { format!("{tree_id}/{item_id}") });
                            let answer = match items.iter().find(|(id, _)| *id == item_id) {
                                Some((_, bytes)) => {
                                    let sha: String = sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
                                    let mut said = format!("{}\n", serde_json::json!({ "ok": true, "size": bytes.len(), "sha256": sha })).into_bytes();
                                    said.extend_from_slice(bytes);
                                    said
                                }
                                None => format!("{}\n", serde_json::json!({ "ok": false, "code": "no_item", "error": "no such item" })).into_bytes(),
                            };
                            let _ = out.write_all(&answer);
                            return;
                        }
                        let Ok(env) = serde_json::from_str::<olo_armada_proto::RpcEnvelope>(&line) else { return };
                        let refused = matches!(env.request, Request::PinAction { .. })
                            && refuse.try_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |n| n.checked_sub(1)).is_ok();
                        let reply = match (&env.request, says(&env.request)) {
                            _ if refused => olo_armada_proto::RpcReply::err(env.id, "agent_not_running", REFUSED),
                            (_, Some(Ok(data))) => olo_armada_proto::RpcReply::ok(env.id, data),
                            (_, Some(Err(HUNG_UP))) => return,
                            (_, Some(Err(why))) => olo_armada_proto::RpcReply::err(env.id, if CODES.contains(&why) { why } else { "daemon_error" }, why),
                            (Request::InboxList { .. }, None) => olo_armada_proto::RpcReply::ok(env.id, ResponseData::Inbox(Vec::new())),
                            // (Asked for its Activity, by a window that has not read its status yet.)
                            (Request::DeliveryList { .. }, None) => olo_armada_proto::RpcReply::ok(env.id, ResponseData::Deliveries(Vec::new())),
                            _ => olo_armada_proto::RpcReply::ok(env.id, ResponseData::Ok),
                        };
                        let _ = tx.send(env.request);
                        if out.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let host = Arc::new(MockHost { stop, listener: Some(worker) });
        (HostFeed { receiver: asked, _host: host.clone() }, HostFeed { receiver: fetched, _host: host })
    }

    /// A folder of its own for a host's socket, removed as the test ends (a failing one's
    /// too), and a connection to it.
    pub(super) fn host_dir(what: &str) -> crate::test_dir::TestDir {
        crate::test_dir::TestDir::new(what)
    }

    pub(super) fn conn_to(sock: &std::path::Path) -> Arc<crate::transport::ArmadaConn> {
        conn_within(sock, crate::transport::ANSWER_WAIT)
    }

    /// [`conn_to`], an answer waited for `wait`: shorter than the app's, for an answer the
    /// daemon may hold past it.
    fn conn_within(sock: &std::path::Path, wait: Duration) -> Arc<crate::transport::ArmadaConn> {
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        Arc::new(crate::transport::ArmadaConn::LocalUnix { sock_path: sock.to_owned(), user, next_id: Default::default(), wait })
    }

    /// The window's nodes once `found` holds of them, in time.
    pub(super) fn until_nodes(window: &WindowHandle<ArmadaApp>, what: &str, found: impl Fn(&[UiNode]) -> bool) -> Vec<UiNode> {
        let until = std::time::Instant::now() + WAIT;
        loop {
            ask(window, |_, _| ());
            let nodes = olo_kit::lint::nodes(window);
            if found(&nodes) {
                return nodes;
            }
            assert!(std::time::Instant::now() < until, "{what}: {:?}", nodes.iter().filter_map(|n| n.name.clone()).collect::<Vec<_>>());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn inside(n: &UiNode, of: &UiNode) -> bool {
        n.x >= of.x - 0.5 && n.y >= of.y - 0.5 && n.x + n.width <= of.x + of.width + 0.5 && n.y + n.height <= of.y + of.height + 0.5
    }

    pub(super) fn named<'a>(nodes: &'a [UiNode], role: &str, name: &str) -> Vec<&'a UiNode> {
        nodes.iter().filter(|n| n.role == role && n.name.as_deref() == Some(name)).collect()
    }

    #[test]
    fn updating_one_pin_keeps_the_draft_and_the_other_pins_buttons() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-report");
        let sock = dir.join("d.sock");
        let _host = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let view = serde_json::json!({"type":"column","children":[{"type":"field","id":"note","label":"Note"},{"type":"button","label":"Approve","action":"approve"}]});
        let board = |updating| {
            let mut first = pin("plan", "Plan", false, view.clone(), Value::Null, 1);
            first.updating = updating;
            vec![first, pin("tests", "Tests", false, serde_json::json!({"type":"button","label":"Run tests","action":"test"}), Value::Null, 1)]
        };
        let initial = board(None);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| {
            let mut app = on_pins(initial.clone(), Some(conn), cx);
            app.status = Some(olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_FEEDBACK, ..crate::projects::test_host::status(true) });
            app
        });
        // (The head line says how many pins, nothing of updates where the host keeps none.)
        let head = |nodes: &[UiNode]| nodes.iter().find(|n| n.role == "Status" && n.name.as_deref() == Some("Agent Pins")).and_then(|n| n.value.clone());
        until_nodes(&window, "older host", |nodes| head(nodes).as_deref() == Some("2 pins") && !named(nodes, "TextInput", "note").is_empty());
        let next = board(Some(olo_armada_proto::PinUpdate { by: "b-x".into(), percent: Some(47), note: Some("Checking estimates".into()) }));
        ask(&window, move |app, cx| {
            app.status.as_mut().unwrap().pins = olo_armada_proto::PINS_UPDATING;
            let field = app.pins_pane.fields.get(&(app.pins_pane.of(&app.pins[0]), "note".to_owned())).unwrap();
            field.update(cx, |f, cx| f.set_text("Keep Friday", cx));
            app.pins_came(next, cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "the estimate", |nodes| says(nodes, "Checking estimates") && nodes.iter().any(|n| n.role == "ProgressBar" && n.value.as_deref() == Some("47%")));
        assert_eq!(head(&nodes).as_deref(), Some("2 pins · 1 updating"));
        assert!(!named(&nodes, "Button", "Approve")[0].enabled);
        assert!(named(&nodes, "Button", "Run tests")[0].enabled);
        let done = board(None);
        ask(&window, move |app, cx| {
            app.pins_came(done, cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "ready", |nodes| head(nodes).as_deref() == Some("2 pins") && !says(nodes, "Checking estimates"));
        assert!(named(&nodes, "Button", "Approve")[0].enabled);
        assert!(nodes.iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("Keep Friday")));
        window.close();
    }

    /// The pins tab with each new block draws clean in every look and scale, in one, two
    /// and three columns: a wide pin across them all and above them, its grid's buttons in
    /// their rows, folded where the columns don't fit, a command's long line scrolled
    /// rather than run out of its pin, pictures in their boxes before they come.
    #[test]
    fn ui_lint_the_pins_new_blocks_fit_in_one_two_and_three_columns() {
        let mut lint = olo_kit::lint::Lint::new();
        let review = {
            let view = serde_json::json!({ "type": "column", "children": [
                { "type": "grid", "columns": [{ "title": "Change", "share": 2 }, { "title": "Why", "share": 3 }, { "title": "", "width": 200 }], "rows": [{ "key": "r1", "cells": ["Mend the hook’s overdue rule", "It answered a box past its countdown.", [{ "type": "button", "label": "Read It Again Before Its Commit", "action": "again" }]] }] },
                { "type": "command", "label": "To see it again", "command": "OLO_ARMADA_STATE_DIR=/var/tmp/olo-builder-2/state OLO_ARMADA_SOCK=/var/tmp/olo-builder-2/d.sock target/debug/oa pin list t --json" },
                { "type": "row", "children": [{ "type": "text", "text": "A short word" }, { "type": "text", "text": "Words beside it that go on over three lines or more in a narrow pin, set at their tops." }] },
            ] });
            pin("review", "Review", false, view, Value::Null, 2)
        };
        let mut shots = pin(
            "shots",
            "Screenshots",
            false,
            serde_json::json!({ "type": "pictures", "items": [{ "picture": "b", "mark": "before", "caption": "Before the mend" }, { "picture": "a", "mark": "after", "caption": "After it" }, { "picture": "w" }] }),
            Value::Null,
            3,
        );
        shots.pictures = [("b", 1600, 1000), ("a", 1600, 1000), ("w", 640, 2400)]
            .iter()
            .map(|(key, w, h)| olo_armada_proto::PinPicture {
                key: (*key).into(),
                item_id: format!("i-{key}"),
                name: format!("{key}.png"),
                size: 120_000,
                sha256: format!("{key:0>64}"),
                width: *w,
                height: *h,
            })
            .collect();
        let standup = pin(
            "standup",
            "Standup",
            false,
            serde_json::json!({ "type": "row", "children": [{ "type": "stat", "label": "Done", "value": "14" }, { "type": "stat", "label": "Blocked", "value": "1" }] }),
            Value::Null,
            4,
        );
        let pins = vec![review, decisions(1), shots, standup];
        let mut across = Vec::new();
        for width in [760.0, 1060.0, 1500.0] {
            let options = WindowOptions::new("Olo Agent Armada", width, 760.0);
            let (shown, also) = (pins.clone(), pins.clone());
            // (The fit rule's room and empty space at the bottom are a window's whose content
            // sets its height: Armada's is the person's size, its status line flush at its
            // foot in every tab. What runs out of its box or pane still counts.)
            let found: Vec<_> = lint
                .window(&options, move |cx| on_pins(shown.clone(), None, cx))
                .into_iter()
                .filter(|f| f.kind != "fit" || !(f.text.contains("above its bottom") || f.text.contains("empty at the bottom")))
                .collect();
            olo_kit::lint::assert_clean(&format!("the pins tab {width} wide"), &found);
            let trees = lint.trees(&options, move |cx| on_pins(also.clone(), None, cx));
            let nodes = trees.iter().map(|(_, nodes)| nodes).find(|nodes| !named(nodes, "Group", "Decisions").is_empty()).expect("the pins are drawn");
            let wide = named(nodes, "Group", "Decisions")[0];
            let others: Vec<&UiNode> = ["Review", "Screenshots", "Standup"].iter().map(|t| *named(nodes, "Group", t).first().unwrap_or_else(|| panic!("{t} is drawn"))).collect();
            for other in &others {
                assert!(wide.y + wide.height <= other.y, "{width}: Decisions sits above {:?}", other.name);
                assert!(wide.x <= other.x + 0.5 && wide.x + wide.width >= other.x + other.width - 0.5, "{width}: Decisions spans {:?}", other.name);
            }
            let mut xs: Vec<i32> = others.iter().map(|o| o.x.round() as i32).collect();
            xs.sort_unstable();
            xs.dedup();
            across.push(xs.len());
            // (Each button in the row it answers, whether the grid folds or not.)
            let table = named(nodes, "Table", "Decisions")[0];
            let rows: Vec<&UiNode> = nodes.iter().filter(|n| n.role == "Row" && inside(n, table)).collect();
            assert_eq!(rows.len(), 2, "{width}: two decisions");
            for label in ["Approve", "Decline"] {
                let buttons = named(nodes, "Button", label);
                assert_eq!(buttons.iter().filter(|b| inside(b, table)).count(), 2, "{width}: {label} in each row");
                for row in &rows {
                    assert_eq!(buttons.iter().filter(|b| inside(b, row)).count(), 1, "{width}: {label} in {:?}", row.name);
                }
            }
            let headers = nodes.iter().filter(|n| n.role == "ColumnHeader" && inside(n, table)).count();
            assert!(headers == 3 || headers == 0, "{width}: the grid's titles over its columns, or none folded ({headers})");
            if width >= 1060.0 {
                assert_eq!(headers, 3, "{width}: the wide grid in its columns");
            }
            assert!(!named(nodes, "Button", "Copy").is_empty(), "{width}: the command's Copy");
        }
        assert_eq!(across, [1, 2, 3], "the pins in one, two and three columns");
    }

    /// Pins that broke the tab before (made-up words, the shapes and lengths of the lead's
    /// first): eight figures in a row, a list whose details are 40 to 110 characters, a long
    /// label over a bar, a field and a check box, a select with a long option, a table wider
    /// than a column; and a pin of unbroken words (a path, a hash, a web address) in its text,
    /// its list and its figure. Clean in every look and scale in one, two and three columns:
    /// the row folds into lines, details go under their words, columns that don't fit are
    /// dropped and said, labels take two lines. (Faults: blocks run out of their box, words
    /// crushed to nothing or drawn over each other.)
    #[test]
    fn ui_lint_pins_with_too_much_in_them_fit_in_one_two_and_three_columns() {
        let mut lint = olo_kit::lint::Lint::new();
        // (And what B1 adds to a pin at its longest: an ask of 300 characters, an answer of
        // as many, a press not sent for a reason that never breaks, and the marks.)
        let most = |words: &str| olo_armada_proto::pin_words(&words.repeat(12));
        let press = |failed: Option<String>, answer: Option<String>| olo_armada_proto::PinPress {
            id: "p1".into(),
            action: "tell".into(),
            row: None,
            by: "sam".into(),
            at: 2_000_000,
            receipt: None,
            failed,
            answer: answer.map(|text| olo_armada_proto::PinAnswered { text, by: "b-api".into(), at: 2_060_000 }),
            ..Default::default()
        };
        let stats: Vec<Value> = ["Done", "Doing", "Blocked", "Waiting on review", "Landed today", "Failed", "Left", "Velocity"]
            .iter()
            .enumerate()
            .map(|(i, label)| serde_json::json!({ "type": "stat", "label": label, "value": format!("{}", (i + 3) * 7), "unit": if i == 7 { "points a week" } else { "" } }))
            .collect();
        let details = [
            "the hook answered a box past its countdown (40)",
            "waits on the release’s suite, which needs a machine of its own to run 38 of its tests",
            "reviewed twice, mended once; the second reading found the fold lost at a restart of the daemon, now kept",
        ];
        let marks = ["done", "doing", "blocked", "failed", "done"];
        let items: Vec<Value> = (0..5).map(|i| serde_json::json!({ "text": format!("Item {i} of the sprint’s work"), "mark": marks[i], "detail": details[i % 3] })).collect();
        let first = pin(
            "first",
            "The Lead’s First Pin",
            false,
            serde_json::json!({ "type": "column", "children": [
                { "type": "heading", "text": "Sprint 12, its second week" },
                { "type": "row", "children": stats },
                { "type": "list", "items": "{{items}}" },
                { "type": "progress", "label": "Through the review of every landing since the release before last", "value": 37, "max": 120 },
                { "type": "row", "children": [
                    { "type": "field", "id": "why", "label": "What the agent should look at again before its next commit", "placeholder": "Words for b-api" },
                    { "type": "checkbox", "id": "now", "label": "Before anything else in its list, even the release" },
                    { "type": "button", "label": "Tell It", "action": "tell" },
                ] },
                { "type": "select", "id": "who", "label": "Who", "options": ["b-api", "the builder that wrote the hook’s countdown and its tests"] },
                { "type": "table", "columns": [
                    { "title": "Item", "width": 160 }, { "title": "Owner", "width": 100 }, { "title": "Since", "width": 90 },
                    { "title": "State", "width": 90 }, { "title": "Branch", "width": 120 }, { "title": "Reviewed by", "width": 140 },
                ], "rows": [["Hook", "b-api", "Mon", "doing", "host-7", "lead"]] },
            ] }),
            serde_json::json!({ "items": items }),
            2,
        );
        let first = PinInfo {
            attention: Some(olo_armada_proto::PinAttention { why: most("Release v2 waits for your Go, after its suite: "), by: "b-api".into(), since: 1, ask_id: "a1".into() }),
            presses: vec![press(None, Some(most("On it: the hook first, then its countdown's tests. ")))],
            ..first
        };
        let unbroken = pin(
            "unbroken",
            "Unbroken",
            false,
            serde_json::json!({ "type": "column", "children": [
                { "type": "text", "text": "/srv/website/checkouts/main/target/debug/build/olo-armada-core-3f9a1c0b7d2e4f6a/out/pins.json", "mono": true },
                { "type": "text", "text": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a089f86d081884c7d659a2feaa0" },
                { "type": "list", "items": ["https://example.com/a/very/long/address/that/never/breaks/where/a/word/ends/index.html?query=and-more"] },
                { "type": "row", "children": [{ "type": "stat", "label": "SHA-256", "value": "9f86d081884c7d659a2feaa0c55ad015" }, { "type": "stat", "label": "Path", "value": "/srv/website/checkouts/main" }] },
            ] }),
            Value::Null,
            3,
        );
        let unbroken = PinInfo { presses: vec![press(Some("/srv/website/checkouts/main/target/debug/build/olo-armada-core-3f9a1c0b7d2e4f6a/out/inbox.sqlite-is-locked".into()), None)], ..unbroken };
        let pins = vec![first, unbroken, decisions(1)];
        let marked = |mut app: ArmadaApp| {
            app.pins_pane.marks.extend([unseen("first", true, 1), unseen("unbroken", false, 2)]);
            app
        };
        let mut across = Vec::new();
        for width in [760.0, 1060.0, 1500.0] {
            let options = WindowOptions::new("Olo Agent Armada", width, 760.0);
            let (shown, also) = (pins.clone(), pins.clone());
            let found: Vec<_> = lint
                .window(&options, move |cx| marked(on_pins(shown.clone(), None, cx)))
                .into_iter()
                .filter(|f| f.kind != "fit" || !(f.text.contains("above its bottom") || f.text.contains("empty at the bottom")))
                .collect();
            olo_kit::lint::assert_clean(&format!("pins with too much in them, {width} wide"), &found);
            let trees = lint.trees(&options, move |cx| marked(on_pins(also.clone(), None, cx)));
            let nodes = trees.iter().map(|(_, nodes)| nodes).find(|nodes| !named(nodes, "Group", "Unbroken").is_empty()).expect("the pins are drawn");
            // (B1's states there, each in its pin's box: linted, not left out.)
            for (said, of) in [("b-api asks you to look", "The Lead’s First Pin"), ("New since you last looked", "The Lead’s First Pin"), ("Changed since you last looked", "Unbroken")] {
                let node = nodes.iter().find(|n| n.name.as_deref() == Some(said)).unwrap_or_else(|| panic!("{width}: {said} isn't drawn"));
                assert!(inside(node, &named(nodes, "Group", of)[0].clone()), "{width}: {said} outside {of}");
            }
            assert!(nodes.iter().any(|n| n.role == "Error" && n.name.as_deref().is_some_and(|w| w.starts_with("Not sent to"))), "{width}: the press not sent isn't drawn");
            let mut xs: Vec<i32> = ["The Lead’s First Pin", "Unbroken"].iter().map(|t| named(nodes, "Group", t)[0].x.round() as i32).collect();
            xs.dedup();
            across.push(xs.len());
            // (The table's columns that don't fit in a column of two or three are said
            // under it.)
            if width >= 1060.0 {
                assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|w| w.contains("don’t fit:") || w.contains("doesn’t fit:"))), "{width}: the columns dropped aren't said");
            }
        }
        assert_eq!(across, [1, 2, 2], "the two pins side by side from two columns on");
    }

    /// A pin folded is its title and foot alone, and moves no other pin between columns:
    /// placed by the blocks its view has, folded or open, only the room under it closes.
    /// (Fault: folding one pin reshuffled the others, so the person lost their place.)
    #[test]
    fn a_pin_folded_moves_no_other_between_columns() {
        let mut lint = olo_kit::lint::Lint::new();
        let tall = |name: &str, title: &str, n: usize, stamp| {
            let children: Vec<Value> = (0..n).map(|i| serde_json::json!({ "type": "text", "text": format!("Line {i} of {title}") })).collect();
            pin(name, title, false, serde_json::json!({ "type": "column", "children": children }), Value::Null, stamp)
        };
        let open = vec![tall("a", "Alpha", 12, 1), tall("b", "Beta", 2, 2), tall("c", "Gamma", 3, 3), tall("d", "Delta", 2, 4)];
        let mut folded = open.clone();
        folded[0].folds.insert(String::new(), true);
        let options = WindowOptions::new("Olo Agent Armada", 1060.0, 760.0);
        let places = |lint: &mut olo_kit::lint::Lint, pins: Vec<PinInfo>| {
            let trees = lint.trees(&options, move |cx| on_pins(pins.clone(), None, cx));
            let nodes = trees.iter().map(|(_, nodes)| nodes).find(|nodes| !named(nodes, "Group", "Alpha").is_empty()).expect("the pins are drawn").clone();
            let xs: Vec<i32> = ["Alpha", "Beta", "Gamma", "Delta"].iter().map(|t| named(&nodes, "Group", t)[0].x.round() as i32).collect();
            (xs, nodes.iter().any(|n| n.name.as_deref() == Some("Line 11 of Alpha")))
        };
        let (open_xs, shown) = places(&mut lint, open);
        let (folded_xs, still) = places(&mut lint, folded);
        assert!(shown && !still, "folded, its blocks are drawn: {still}");
        assert_eq!(open_xs, folded_xs, "folding Alpha moved a pin between columns");
    }

    /// What its agent is shown of a pin is the pin as set: a field the person typed in is
    /// drawn as the view starts it, and the person's words stay theirs in the tab.
    /// (Fault: what a person typed and hasn't sent reaching an agent in its picture.)
    #[test]
    fn a_pin_drawn_for_its_agent_shows_its_fields_as_the_view_starts_them() {
        let mut lint = olo_kit::lint::Lint::new();
        let view = serde_json::json!({ "type": "column", "children": [{ "type": "field", "id": "note", "label": "Note", "value": "as the view starts it" }] });
        let pinned = pin("note", "Note", false, view, Value::Null, 1);
        let shown = vec![pinned.clone()];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(shown.clone(), None, cx));
        let typed = until_nodes(&window, "the field", |nodes| !named(nodes, "TextInput", "note").is_empty());
        assert!(typed.iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("as the view starts it")));
        ask(&window, |app, cx| {
            let field = app.pins_pane.fields.get(&(app.pins_pane.of(&app.pins[0]), "note".to_owned())).expect("the field");
            field.update(cx, |f, cx| f.set_text("the person’s own words, not sent", cx));
        });
        until_nodes(&window, "the person's words", |nodes| nodes.iter().any(|n| n.value.as_deref() == Some("the person’s own words, not sent")));
        let trees = lint.trees(&WindowOptions::new("Drawn", 320.0, 200.0), move |_| crate::pin_draw::PinDrawing::fresh(pinned.clone(), 290.0, Vec::new(), None, Default::default()));
        let fields: Vec<Option<String>> = trees[0].1.iter().filter(|n| n.role == "TextInput").map(|n| n.value.clone()).collect();
        assert_eq!(fields, [Some("as the view starts it".to_owned())]);
        window.close();
    }

    /// The layout lint's own Standup pin (tools/dev/armada-lint's seed, word for word: a
    /// field, then a check box and two buttons in one row, the second the default) is clean
    /// at its narrowest in every look and at every scale: as its agent is shown it, in the
    /// narrowest column (two at their least, which the tab draws the same), and in the tab
    /// of a window at its least width, where the row's last button, the default, lines up
    /// by its ring with the field over it, the ring's edge on the field's (`DEFAULT_RING`'s
    /// rule, everywhere), at 1×, 1.5× and 2×. (Fault: the default button keeps its ring's
    /// room as its margins, which the button's holder, sized by what it holds, didn't count,
    /// so Send Note's face stood 3 points past the field and the pin's box, its ring 6:
    /// found in the agent's picture by the tiled lint, and as much in the tab: the lead's
    /// A3, 2026-12-09.)
    #[test]
    fn ui_lint_the_seeds_standup_is_clean_at_its_narrowest() {
        let mut lint = olo_kit::lint::Lint::new();
        let view: Value = serde_json::from_str(r#"{"type":"column","children":[{"type":"row","children":[{"type":"stat","label":"Done","value":"{{done}}"},{"type":"stat","label":"In progress","value":"{{doing}}"},{"type":"stat","label":"Blocked","value":"{{blocked}}"}]},{"type":"progress","label":"Billing endpoints","value":"{{done}}","max":"{{total}}"},{"type":"heading","text":"Today"},{"type":"list","items":"{{today}}"},{"type":"divider"},{"type":"field","id":"note","label":"Note for b-api","placeholder":"Anything it should know…"},{"type":"row","align":"end","children":[{"type":"checkbox","id":"urgent","label":"Urgent"},{"type":"button","label":"Ask for an Update","action":"update"},{"type":"button","label":"Send Note","action":"note","default":true}]}]}"#).unwrap();
        let data: Value = serde_json::from_str(r#"{"done":14,"doing":3,"blocked":1,"total":22,"today":[{"text":"Subscriptions: upgrade and downgrade","mark":"doing"},{"text":"EU cards: waiting on the Stripe or Adyen decision","mark":"blocked"},{"text":"Tax lines on invoices","mark":"todo"}]}"#).unwrap();
        let standup = pin("standup", "Standup: b-api", false, view, data, 1);
        let drawn = standup.clone();
        let column = crate::pin_draw::NARROWEST_COLUMN;
        let options = WindowOptions::new("Drawn", column + 2.0 * m::WINDOW_INSET, 400.0).fits_content();
        olo_kit::lint::assert_clean(
            "the Standup pin drawn for its agent at its narrowest",
            &lint.window(&options, move |_| crate::pin_draw::PinDrawing::fresh(drawn.clone(), column, Vec::new(), None, Default::default())),
        );
        let (shown, also) = (vec![standup.clone()], vec![standup]);
        let options = WindowOptions::new("Olo Agent Armada", crate::MIN_WIDTH, 760.0);
        let found: Vec<_> = lint
            .window(&options, move |cx| on_pins(shown.clone(), None, cx))
            .into_iter()
            .filter(|f| f.kind != "fit" || !(f.text.contains("above its bottom") || f.text.contains("empty at the bottom")))
            .collect();
        olo_kit::lint::assert_clean("the Standup pin in the tab of a window at its least width", &found);
        let window = olo_kit::open_window(options, move |cx| on_pins(also.clone(), None, cx));
        for scale in [1.0f32, 1.5, 2.0] {
            let until = std::time::Instant::now() + WAIT;
            while !ask(&window, move |_, cx| {
                cx.set_headless_scale(scale);
                cx.scale_factor() == scale
            }) {
                assert!(std::time::Instant::now() < until, "{scale}×: the window never took the scale");
                std::thread::sleep(Duration::from_millis(20));
            }
            let nodes = until_nodes(&window, "the Standup pin's row", |nodes| !named(nodes, "Button", "Send Note").is_empty());
            let send = named(&nodes, "Button", "Send Note")[0];
            let field = named(&nodes, "TextInput", "note")[0];
            let pinned = named(&nodes, "Group", "Standup: b-api")[0];
            // (The field a person sees is its well, `TEXT_INSET` past its words' node each side.)
            let well = field.x + field.width + m::TEXT_INSET;
            let ring = send.x + send.width + olo_kit::widgets::DEFAULT_RING;
            assert!((ring - well).abs() <= 0.5, "{scale}×: Send Note's ring ends at {ring}, the field over it at {well}");
            assert!(inside(send, pinned), "{scale}×: Send Note out of its pin: {send:?} in {pinned:?}");
        }
        window.close();
    }

    /// A pin across the whole tab is as wide as the columns under it, together, edge to
    /// edge: in one column (the tabs folded into their pop-up, and not), in two and in three.
    /// (Fault: with the tabs folded, the columns were laid out for a panel's insets the page
    /// doesn't have, 16 points narrower than the well, and a wide pin stood 15 points past
    /// them; the agent's picture at the person's width was drawn that much narrower: the
    /// lead's review of A, 2026-12-09.)
    #[test]
    fn a_wide_pin_is_as_wide_as_the_columns_under_it() {
        let _lint = olo_kit::lint::Lint::new();
        let text = |t: &str| serde_json::json!({ "type": "text", "text": t });
        let titles = ["Alpha", "Beta", "Gamma"];
        let mut pins = vec![decisions(1)];
        pins.extend(titles.iter().map(|t| pin(&t.to_lowercase(), t, false, text(t), Value::Null, 1)));
        let mut seen = std::collections::BTreeSet::new();
        for width in [560.0f32, 640.0, 780.0, 1100.0, 1600.0] {
            let shown = pins.clone();
            let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", width, 800.0), move |cx| on_pins(shown.clone(), None, cx));
            let nodes = until_nodes(&window, "the pins", |nodes| ["Decisions"].iter().chain(&titles).all(|t| named(nodes, "Group", t).len() == 1));
            let edges = |title: &str| named(&nodes, "Group", title).first().map(|n| (n.x, n.x + n.width)).unwrap();
            let wide = edges("Decisions");
            let columns: Vec<(f32, f32)> = titles.iter().map(|t| edges(t)).collect();
            let (left, right) = (columns.iter().map(|c| c.0).fold(f32::MAX, f32::min), columns.iter().map(|c| c.1).fold(f32::MIN, f32::max));
            let folded = ask(&window, |app, _| app.tabs_folded);
            assert!((wide.0 - left).abs() <= 1.0 && (wide.1 - right).abs() <= 1.0, "{width} wide (tabs folded: {folded}): the wide pin {wide:?}, the columns {left}…{right}");
            let mut lefts: Vec<i32> = columns.iter().map(|c| c.0.round() as i32).collect();
            lefts.sort_unstable();
            lefts.dedup();
            seen.insert((lefts.len(), folded));
            window.close();
        }
        let across: std::collections::BTreeSet<usize> = seen.iter().map(|(n, _)| *n).collect();
        assert!(across.len() == 3 && seen.contains(&(1, true)) && seen.contains(&(1, false)), "not every layout was tried: {seen:?}");
    }

    /// A pin of a project the app isn't showing is drawn for its agent from its own project:
    /// its picture is fetched there. (Fault: an app showing t, asked for a pin of b, fetched
    /// its picture from t, was told there is no such item, and its agent was told the
    /// picture couldn't be shown where the person sees it: the lead's review of A,
    /// 2026-12-09.)
    #[test]
    fn a_pin_of_another_project_is_drawn_with_its_own_pictures() {
        let _lint = olo_kit::lint::Lint::new();
        let mut png = Vec::new();
        image::RgbaImage::new(8, 6).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let sha: String = sha2::Sha256::digest(&png).iter().map(|b| format!("{b:02x}")).collect();
        let dir = host_dir("pin-draw-other");
        let sock = dir.join("d.sock");
        let (_, fetched) = pins_host(&sock, vec![("i-shot".into(), png)], 0);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(Vec::new(), Some(conn), cx));
        let mut theirs = pin("shot", "Shot", false, serde_json::json!({ "type": "picture", "picture": "shot" }), Value::Null, 1);
        theirs.tree_id = "b".into();
        theirs.pictures = vec![olo_armada_proto::PinPicture { key: "shot".into(), item_id: "i-shot".into(), name: "shot.png".into(), size: 1, sha256: sha, width: 8, height: 6 }];
        ask(&window, move |app, cx| app.pin_draw_asked(1, Box::new(theirs), cx));
        assert_eq!(fetched.recv_timeout(WAIT).ok().as_deref(), Some("b/i-shot"), "its picture fetched from another project");
        window.close();
    }

    #[test]
    fn closing_the_window_stops_a_stalled_pin_preview_read() {
        use std::io::{BufRead as _, BufReader, Read as _};
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-stalled");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Armada", 900.0, 600.0), |cx| on_pins(Vec::new(), None, cx));
        let mut shot = pin("shot", "Shot", false, serde_json::json!({"type": "picture", "picture": "shot"}), Value::Null, 1);
        shot.pictures.push(olo_armada_proto::PinPicture { key: "shot".into(), item_id: "i-shot".into(), name: "shot.png".into(), size: 80, sha256: "a".repeat(64), width: 8, height: 6 });
        ask(&window, move |app, cx| app.pin_draw_on(conn, 9, Box::new(shot), None, cx));
        let mut stream = BufReader::new(test_socket::accept(&listener, "the preview’s picture request"));
        let mut line = String::new();
        stream.read_line(&mut line).unwrap();
        let header: FileHeader = serde_json::from_str(line.strip_prefix(FILES_HEADER).unwrap()).unwrap();
        assert!(matches!(header.ask, FileAsk::Get { item_id, .. } if item_id == "i-shot"));
        // Leave the host silent. The preview must close the stream itself.
        window.close();
        assert_eq!(stream.read(&mut [0]).expect("the preview left its download open"), 0);
    }

    #[test]
    fn a_folded_pins_preview_fetches_its_twelve_pictures_once_for_both_widths() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-draw-folded");
        let sock = dir.join("d.sock");
        let mut shots = pin("palette", "Palette", true, Value::Null, Value::Null, 1);
        shots.folds.insert(String::new(), true);
        let mut items = Vec::new();
        let mut blocks = Vec::new();
        for i in 1..=12u8 {
            let key = format!("colour-{i}");
            let mut png = Vec::new();
            image::RgbaImage::from_pixel(24, 16, image::Rgba([i * 16, 45, 209, 255])).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
            let sha256 = sha2::Sha256::digest(&png).iter().map(|b| format!("{b:02x}")).collect();
            blocks.push(serde_json::json!({ "type": "picture", "picture": key }));
            shots.pictures.push(olo_armada_proto::PinPicture { key: key.clone(), item_id: key.clone(), name: format!("{key}.png"), size: png.len() as u64, sha256, width: 24, height: 16 });
            items.push((key, png));
        }
        shots.view = serde_json::json!({ "type":"column", "children":blocks });
        let mut wanted = items.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>();
        let (asked, fetched) = pins_host(&sock, items, 0);
        let conn = conn_to(&sock);
        let folded = shots.clone();
        let window = olo_kit::open_window(WindowOptions::new("Armada", 1060.0, 760.0), move |cx| board_host(cx, vec![folded], Vec::new(), conn));
        until_nodes(&window, "the folded palette", |nodes| !named(nodes, "Group", "Palette").is_empty());
        ask(&window, move |app, cx| app.pin_draw_asked(12, Box::new(shots), cx));
        let end = std::time::Instant::now() + WAIT;
        let (drawn, error) = loop {
            if let Request::PinDrawn { ask: 12, drawn, error } = asked.recv_timeout(end.saturating_duration_since(std::time::Instant::now())).expect("the completed preview") {
                break (drawn, error);
            }
        };
        window.close();
        let mut got = fetched.try_iter().collect::<Vec<_>>();
        wanted.sort();
        got.sort();
        assert_eq!(got, wanted, "the two widths should use the same picture bytes");
        // The lint display lays each width out without a GPU. Where the display
        // draws PNGs, both show all twelve swatches even with the tab folded.
        if let Some(why) = error {
            assert_eq!(why.matches("there is no display here to draw on").count(), 2, "{why}");
        } else {
            use base64::Engine as _;
            assert_eq!(drawn.len(), 2);
            for shot in drawn {
                let png = base64::engine::general_purpose::STANDARD.decode(shot.png).unwrap();
                let rgba = image::load_from_memory(&png).unwrap().into_rgba8();
                for i in 1..=12u8 {
                    assert!(rgba.pixels().any(|p| p[0].abs_diff(i * 16) <= 2 && p[1].abs_diff(45) <= 2 && p[2].abs_diff(209) <= 2), "missing swatch {i} at {} points", shot.width);
                }
            }
        }
    }

    /// A grid's row's words and its buttons' labels stand on one line, to the device pixel,
    /// at every scale and wherever the row's top falls on the pixels, in words of each size
    /// and face: each cell's words dropped by whole device pixels (`Button::words_drop`).
    /// Dropped by points (3.456 at the plain size), the words' top was rounded to a device
    /// pixel on its own, and where that took it down they stood a pixel above the labels: at
    /// 1×, a row whose top was whole (2026-12-08).
    #[test]
    fn a_rows_words_and_its_buttons_labels_stand_on_one_line_at_every_scale() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| on_pins(vec![decisions_rows()], None, cx));
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let until = std::time::Instant::now() + WAIT;
            while !ask(&window, move |_, cx| {
                cx.set_headless_scale(scale);
                cx.scale_factor() == scale
            }) {
                assert!(std::time::Instant::now() < until, "{scale}×: the window never took the scale");
                std::thread::sleep(Duration::from_millis(20));
            }
            let nodes = until_nodes(&window, "the six decisions", |nodes| nodes.iter().filter(|n| n.role == "Row").count() == 6);
            // (On the window's looper, not in the app's update, which holds the app's view: a
            // drawing asked for there doesn't draw it.)
            let drawn = {
                let (tx, rx) = mpsc::channel();
                window.with(move |cx| {
                    let _ = tx.send(olo_kit::review::drawn_lines(cx));
                });
                rx.recv_timeout(WAIT).expect("the window's looper answers")
            };
            let device = |points: f32| (points * scale).round() as i32;
            // (Where in a point each row's top falls: rows on more than one place at each
            // scale but 1×, a whole point and a half at 2×, or the test proves less.)
            let mut parts = Vec::new();
            for (at, (why, small, mono)) in WHY.iter().enumerate() {
                let code = format!("E{}", at + 1);
                let row = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref() == Some(code.as_str())).unwrap_or_else(|| panic!("{scale}×: the row {code}"));
                // (Each cell's words where the text system sets their first line, from where
                // the layout put them: their own nodes, not the row's, named by its first.)
                let mut lines = Vec::new();
                for (words, size, mono) in [
                    (code.clone(), style::PLAIN_SIZE, false),
                    (format!("Decision {}", at + 1), style::PLAIN_SIZE, false),
                    ((*why).to_owned(), if *small { style::SMALL_SIZE } else { style::PLAIN_SIZE }, *mono),
                ] {
                    let n = nodes.iter().find(|n| n.role != "Row" && n.name.as_deref() == Some(words.as_str())).unwrap_or_else(|| panic!("{scale}×: “{words}”"));
                    let top = n.y;
                    let line = ask(&window, move |_, cx| {
                        let font = if mono { style::mono_font(FontWeight::NORMAL) } else { style::ui_font(FontWeight::NORMAL) };
                        f32::from(style::paragraph_baseline_with(cx.text_system(), scale, px(top), size * style::LINE_HEIGHT, size, font))
                    });
                    lines.push((words, device(line)));
                }
                for label in ["Approve", "Decline"] {
                    let button = named(&nodes, "Button", label).into_iter().find(|b| inside(b, row)).unwrap_or_else(|| panic!("{scale}×: {label} in {code}"));
                    let on: Vec<i32> =
                        drawn.iter().filter(|(words, baseline, _)| words == label && *baseline > button.y && *baseline < button.y + button.height).map(|(_, baseline, _)| device(*baseline)).collect();
                    assert_eq!(on.len(), 1, "{scale}×, {code}: {label}'s label drawn once in its button: {drawn:?}");
                    for (words, line) in &lines {
                        assert_eq!(*line, on[0], "{scale}×, {code}: “{words}” on another device pixel than {label}'s label (the row at {}, the button at {})", row.y, button.y);
                    }
                }
                parts.push(((row.y.fract() * 1000.0).round() as i32, code));
            }
            let mut places: Vec<i32> = parts.iter().map(|(part, _)| *part).collect();
            places.sort_unstable();
            places.dedup();
            assert!(scale == 1.0 || places.len() > 1, "{scale}×: every row's top at one place in a point: {parts:?}");
            if scale == 2.0 {
                assert!(places.contains(&0) && places.contains(&500), "2×: no row on a whole point and one on a half: {parts:?}");
            }
        }
    }

    /// A stat's figure and a select's choice beside it in a row stand on one line, to the
    /// device pixel, and so do their labels, at every scale and wherever the row's top falls
    /// (a Burn Down pin's "23 points" and "Sprint 12"). The figure centred in a box of 26
    /// points stood a pixel off the choice beside it (B4).
    #[test]
    fn a_figure_and_a_choice_beside_it_stand_on_one_line_at_every_scale() {
        let _lint = olo_kit::lint::Lint::new();
        let row = serde_json::json!({ "type": "row", "children": [
            { "type": "stat", "label": "Remaining", "value": "{{left}}", "unit": "points" },
            { "type": "select", "id": "sprint", "label": "Sprint", "options": "{{sprints}}", "value": "{{sprint}}" }
        ] });
        let data = serde_json::json!({ "left": 23, "sprint": "Sprint 12", "sprints": ["Sprint 11", "Sprint 12"] });
        // (Three of it, a line of words more above each row than the last: rows on more
        // than one place in a point.)
        let pins: Vec<PinInfo> = (0..3)
            .map(|above| {
                let mut children: Vec<Value> = (0..above).map(|n| serde_json::json!({ "type": "text", "text": format!("Note {n}") })).collect();
                children.push(row.clone());
                pin(&format!("burndown{above}"), "Burn Down", false, serde_json::json!({ "type": "column", "children": children }), data.clone(), 1)
            })
            .collect();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| on_pins(pins, None, cx));
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let until = std::time::Instant::now() + WAIT;
            while !ask(&window, move |_, cx| {
                cx.set_headless_scale(scale);
                cx.scale_factor() == scale
            }) {
                assert!(std::time::Instant::now() < until, "{scale}×: the window never took the scale");
                std::thread::sleep(Duration::from_millis(20));
            }
            until_nodes(&window, "the three pins", |nodes| nodes.iter().filter(|n| n.name.as_deref() == Some("Remaining")).count() == 3);
            let drawn = {
                let (tx, rx) = mpsc::channel();
                window.with(move |cx| {
                    let _ = tx.send(olo_kit::review::drawn_lines(cx));
                });
                rx.recv_timeout(WAIT).expect("the window's looper answers")
            };
            let lines = |words: &str| {
                let mut on: Vec<f32> = drawn.iter().filter(|(w, _, _)| w == words).map(|(_, baseline, _)| *baseline).collect();
                on.sort_by(f32::total_cmp);
                assert_eq!(on.len(), 3, "{scale}×: “{words}” drawn once in each pin: {drawn:?}");
                on
            };
            let device = |points: f32| (points * scale).round() as i32;
            for (left, right) in [("23 points", "Sprint 12"), ("Remaining", "Sprint")] {
                for (a, b) in lines(left).into_iter().zip(lines(right)) {
                    assert_eq!(device(a), device(b), "{scale}×: “{left}” at {a}, “{right}” at {b}: on two device pixels");
                }
            }
        }
    }

    /// A button in a grid's row says the row (and its grid's place) to the pin's agent; from
    /// the press its row's buttons are off (another row's on) and its last cell says what
    /// became of it, here from a host that keeps no presses (one older than `PINS_ASK`):
    /// sent, till the agent sets the pin again. One the daemon refuses leaves the row as it
    /// was, to be pressed again, the refusal said in its last cell. A row's words that came
    /// out of the data are as they are ("{{v1}}" in a decision isn't read against the
    /// data). Two grids of one pin with the same rows are told apart, and a row pressed
    /// twice before it is drawn off asks once. A grid's place is as its host counts it, a
    /// grid in a folded section and one with no rows counted too. (Fault: the host, reading
    /// whether a row was acted on, looked at another grid than the one pressed.)
    #[test]
    fn a_press_in_a_grids_row_says_the_row_and_holds_it_until_the_pin_is_set_again() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-press");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 1);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| on_pins(vec![decisions(1)], Some(conn), cx));
        let row_of =
            |nodes: &[UiNode], name: &str| nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with(name))).cloned().unwrap_or_else(|| panic!("the row “{name}”"));
        let button_in =
            |nodes: &[UiNode], row: &UiNode, label: &str| named(nodes, "Button", label).into_iter().find(|b| inside(b, row)).cloned().unwrap_or_else(|| panic!("{label} in {:?}", row.name));
        let nodes = until_nodes(&window, "the decisions drawn", |nodes| nodes.iter().any(|n| n.role == "Row"));
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("An older app reads it as {{v1}}.")), "a decision's words were read against the data");
        let first = row_of(&nodes, "Run the release");
        let approve = button_in(&nodes, &first, "Approve");
        assert!(approve.enabled);
        let at = point(px(approve.x + approve.width / 2.0), px(approve.y + approve.height / 2.0));
        let next_action = || loop {
            match asked.recv_timeout(WAIT).expect("the host is told of the press") {
                Request::PinAction { name, action, values, grid, .. } => {
                    assert!(grid.is_some(), "a row's press without its grid's place");
                    break (name, action, values);
                }
                _ => continue,
            }
        };
        let told = |n: &UiNode| n.name.as_deref().is_some_and(|n| n.starts_with("Sent to b-x at "));
        // (Refused: the row as it was, and the refusal said.)
        ask(&window, move |_, cx| cx.headless_click(at));
        assert_eq!(next_action().2, serde_json::json!({ "row": "h1" }));
        let nodes = until_nodes(&window, "the refusal said", |nodes| nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains(REFUSED))));
        let first = row_of(&nodes, "Run the release");
        assert!(button_in(&nodes, &first, "Approve").enabled && !nodes.iter().any(told), "a refused press marked its row");
        assert!(nodes.iter().filter(|n| n.name.as_deref().is_some_and(|name| name.contains(REFUSED))).all(|n| n.role == "Error" && inside(n, &first)), "the refusal said elsewhere than its row");
        // (Told: marked.)
        ask(&window, move |_, cx| cx.headless_click(at));
        assert_eq!(next_action(), ("decisions".to_owned(), "approve".to_owned(), serde_json::json!({ "row": "h1" })));
        let nodes = until_nodes(&window, "the row says it was pressed", |nodes| nodes.iter().any(told));
        let (first, second) = (row_of(&nodes, "Run the release"), row_of(&nodes, "Keep the old"));
        assert!(!button_in(&nodes, &first, "Approve").enabled && !button_in(&nodes, &first, "Decline").enabled, "the pressed row's buttons are off");
        assert!(button_in(&nodes, &second, "Approve").enabled, "another row's are on");
        assert!(nodes.iter().filter(|n| told(n)).all(|n| inside(n, &first)), "said in its row");
        // (The agent answers by setting the pin again: as it is then, the row stands again.)
        ask(&window, |app, cx| {
            app.pins_came(vec![decisions(2)], cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "the row stands again", |nodes| !nodes.iter().any(told));
        assert!(button_in(&nodes, &row_of(&nodes, "Run the release"), "Approve").enabled);

        // (Two grids with the same rows: the second's h1 pressed twice in one turn, before
        // it is drawn off. Asked once; marked in that grid alone.)
        let mut twice = decisions(3);
        let grid = twice.view.clone();
        twice.view = serde_json::json!({ "type": "column", "children": [grid.clone(), grid] });
        ask(&window, move |app, cx| {
            app.pins_came(vec![twice], cx);
            cx.invalidate();
        });
        until_nodes(&window, "the two grids drawn", |nodes| nodes.iter().filter(|n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with("Run the release"))).count() == 2);
        ask(&window, move |app, cx| {
            let pin = app.pins_pane.of(&app.pins[0]);
            let press = Msg::Pins(PinsMsg::Press { pin, action: "approve".into(), row: Some((1, "h1".into())), button: String::new() });
            app.message(press.clone(), cx);
            app.message(press, cx);
        });
        assert_eq!(next_action().2, serde_json::json!({ "row": "h1" }));
        let nodes = until_nodes(&window, "the second grid's row says it was pressed", |nodes| nodes.iter().any(told));
        let mut rows: Vec<UiNode> = nodes.iter().filter(|n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with("Run the release"))).cloned().collect();
        rows.sort_by(|a, b| a.y.total_cmp(&b.y));
        assert!(button_in(&nodes, &rows[0], "Approve").enabled && !button_in(&nodes, &rows[1], "Approve").enabled, "the other grid's row was held");
        assert!(nodes.iter().filter(|n| told(n)).all(|n| inside(n, &rows[1])), "said in the other grid's row");
        let late = std::time::Instant::now() + Duration::from_millis(500);
        while let Some(left) = late.checked_duration_since(std::time::Instant::now()) {
            if let Ok(Request::PinAction { .. }) = asked.recv_timeout(left) {
                panic!("a row pressed twice asked twice");
            }
        }

        // (After a folded section's grid and a grid with no rows: its place is 2.)
        let mut third = decisions(4);
        let grid = third.view.clone();
        let older = serde_json::json!({ "type": "section", "id": "older", "title": "Older", "collapsed": true, "children": [grid.clone()] });
        let empty = serde_json::json!({ "type": "grid", "columns": [{ "title": "Item" }], "rows": [] });
        third.view = serde_json::json!({ "type": "column", "children": [older, empty, grid] });
        ask(&window, move |app, cx| {
            app.pins_came(vec![third], cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "the third grid drawn alone", |nodes| {
            nodes.iter().filter(|n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with("Run the release"))).count() == 1 && !nodes.iter().any(told)
        });
        let approve = button_in(&nodes, &row_of(&nodes, "Run the release"), "Approve");
        let at = point(px(approve.x + approve.width / 2.0), px(approve.y + approve.height / 2.0));
        ask(&window, move |_, cx| cx.headless_click(at));
        let grid = loop {
            if let Request::PinAction { grid, .. } = asked.recv_timeout(WAIT).expect("the host is told of the press") {
                break grid;
            }
        };
        assert_eq!(grid, Some(2), "a grid's place not as its host counts it");
        window.close();
    }

    /// Agent Pins' count of the pins that want the person: each pin once, whether its agent
    /// asks or its kind's data waits on their answer (the daemon's `waits`), in amber, with
    /// words that fit what is counted; a pin that waits on nothing is no count. (Faults: an
    /// outstanding decision never counted, Ben 2026-12-10; a pin that waits and asks counted
    /// twice; a tip that says "asks you to look" of pins waiting for an answer.)
    #[test]
    fn a_pin_that_waits_on_the_person_counts_once_on_the_tab_in_words_that_fit() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), |cx| {
            let mut app = on_pins(Vec::new(), None, cx);
            app.tab = MainTab::Agent;
            app
        });
        let named = |name: &str| PinInfo { name: name.into(), title: name.into(), ..decisions(1) };
        let waits = |name: &str| PinInfo { waits: Some(olo_armada_proto::PinWaits { on: olo_armada_proto::PinWaitsOn::Answer, open: 1, told: Default::default(), asked: None, tell_at: None }), ..named(name) };
        let asks = |pin: PinInfo| PinInfo { attention: Some(olo_armada_proto::PinAttention { why: "Release v2 waits for your Go".into(), by: "b-x".into(), since: 2, ask_id: "a1".into() }), ..pin };
        let badge = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                let (badges, tips) = app.tab_badges();
                (badges[MainTab::Pins.index()].clone().map(|(n, ink)| (n.to_string(), ink == crate::WARNING_AMBER)), tips[MainTab::Pins.index()].as_ref().map(|t| t.to_string()))
            })
        };
        let amber = |n: &str, tip: &str| (Some((n.to_owned(), true)), Some(tip.to_owned()));
        assert_eq!(badge(vec![waits("db")]), amber("1", "1 pin waits for your answer"));
        assert_eq!(badge(vec![waits("db"), waits("ci")]), amber("2", "2 pins wait for your answer"));
        assert_eq!(badge(vec![asks(waits("db"))]), amber("1", "1 pin waits for your answer"), "a pin that waits and asks counted twice");
        assert_eq!(badge(vec![waits("db"), asks(named("deploy"))]), amber("2", "2 pins wait for you"));
        assert_eq!(badge(vec![asks(decisions(1))]), amber("1", "1 pin asks you to look at it"));
        assert_eq!(badge(vec![decisions(1)]), (None, None), "a pin with buttons that waits on nothing");
        window.close();
    }

    /// What asks for the person on Agent Pins is said in a desktop note in its own words: a
    /// pin of a project not shown, from its event (Activity lists the project shown alone),
    /// with that project's name; one of the project shown, by Activity alone; one pinned as
    /// it asks, the ask alone. (Faults: nothing told the person of a pin asking in a
    /// project not shown, 2026-12-10; a pin pinned as it asks said as "2 new items on Agent
    /// Pins".)
    #[test]
    fn a_pin_that_asks_is_said_in_a_note_of_its_own_words_from_any_project() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), |cx| {
            let mut app = on_pins(Vec::new(), None, cx);
            app.trees = vec![crate::projects::test_host::project("t", "Website", 1), crate::projects::test_host::project("site", "Billing", 1)];
            app.tab = MainTab::Agent;
            app
        });
        let asked = |tree: &str, name: &str| olo_armada_proto::ArmadaEvent {
            seq: 9,
            ts: 1,
            tree_id: tree.into(),
            agent_id: None,
            handle: Some("b-x".into()),
            kind: olo_armada_proto::EventKind::PinAsked,
            summary: format!("b-x waits for your answer on the pin “{name}”: Which database?"),
            payload: serde_json::json!({ "name": name, "title": name, "why": "Which database?", "ask_id": "a1", "waits": "answer" }),
            last_message: None,
        };
        let said = |window: &WindowHandle<ArmadaApp>| {
            let until = std::time::Instant::now() + crate::projects::test_host::WAIT;
            loop {
                let said = ask(window, |app, _| std::mem::take(&mut app.arrivals.said));
                if !said.is_empty() || std::time::Instant::now() > until {
                    return said;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let (billing, website) = (asked("site", "db"), asked("t", "ci"));
        ask(&window, move |app, cx| {
            app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::Event(billing))), cx);
            app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::Event(website))), cx);
        });
        assert_eq!(said(&window), vec![("b-x waits for your answer on the pin “db”: Which database?".to_owned(), "Billing".to_owned())]);

        // (Pinned as it asks: the ask's words.)
        ask(&window, |app, cx| {
            let host = app.host_key();
            let arrival = |title: &str, asks: bool| crate::arrivals::Arrival {
                host: host.clone(),
                tree_id: "site".into(),
                tab: MainTab::Pins,
                also: None,
                agent: None,
                item_id: "deploy".into(),
                from: "b-x".into(),
                title: title.into(),
                body: "Billing".into(),
                asks,
            };
            let many: crate::arrivals::Many = |arrivals| (format!("{} new items on Agent Pins", arrivals.len()), String::new());
            app.arrived(arrival("b-x pinned “deploy”", false), many, cx);
            app.arrived(arrival("b-x asks you to look at the pin “deploy”: Go?", true), many, cx);
        });
        assert_eq!(said(&window), vec![("b-x asks you to look at the pin “deploy”: Go?".to_owned(), "Billing".to_owned())]);
        window.close();
    }

    /// What is new on Agent Pins, and how many pins ask for the person. A pin new or changed
    /// has its dot, and counts in slate in the sidebar as "changed" does in the tab's head,
    /// till they have seen it: open, on screen, in the window in front. One folded keeps
    /// its dot, the tab left and shown again too, till it is opened. Each is marked seen
    /// on the host, for every app of theirs, and a page the host sent before it heard
    /// brings no dot back. A pin that asks is counted in amber, over the slate, whose
    /// count its tip still says, till the ask is ended: Got It does it, on the host.
    /// (Faults: a change in a folded pin lost by a look at the tab; a glance at a window
    /// behind another taken as seen; the sidebar and the tab counting differently; an ask
    /// ended by looking.)
    #[test]
    fn a_changed_pin_is_counted_till_it_is_seen_and_an_ask_till_the_person_answers_it() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-new");
        let sock = dir.join("d.sock");
        // (Once Got It is answered the project is read again. A host that lists no project would
        // take this one and its pins away; one that can't list them leaves both as they are.)
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, |request| matches!(request, Request::TreeList).then_some(Err("The projects could not be read.")));
        let conn = conn_to(&sock);
        let standup = pin("standup", "Standup", false, serde_json::json!({ "type": "text", "text": "Shipped the sign-in page" }), serde_json::json!({}), 1);
        let calls = folded_pin("calls", "Calls", serde_json::json!([text_block("Ask Bo")]), 1);
        let new = |of: &[(String, PinNew)]| of.iter().map(|(_, new)| new.clone()).collect::<Vec<_>>();
        let first = new(&[unseen("standup", true, 5), unseen("calls", false, 6)]);
        let page = first.clone();
        let pins = vec![standup.clone(), decisions(1), calls.clone()];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| {
            let mut app = on_pins(pins, Some(conn), cx);
            app.tab = MainTab::Agent;
            app.pins_pane.seen_for = Some(Duration::ZERO);
            app.activity.tree_id = Some("t".into());
            app.pins_new(page, cx);
            app
        });
        let badge = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |app, _| {
                let (badges, tips) = app.tab_badges();
                let color = |ink| if ink == crate::WARNING_AMBER { "amber" } else if ink == crate::badges::slate() { "slate" } else { "another" };
                badges[MainTab::Pins.index()].clone().map(|(n, ink)| (n.to_string(), color(ink), tips[MainTab::Pins.index()].as_ref().map(|t| t.to_string()).unwrap_or_default()))
            })
        };
        let says_of = |n: &str, ink: &'static str, tip: &str| Some((n.to_owned(), ink, tip.to_owned()));
        let two = says_of("2", "slate", "2 pins changed since you last looked");
        let one = says_of("1", "slate", "1 pin changed since you last looked");
        // (The tab's head: its counts, whole.)
        let head = |nodes: &[UiNode], said: &str| nodes.iter().any(|n| n.role == "Status" && n.value.as_deref() == Some(said));
        assert_eq!(badge(&window), two);
        // (Shown in a window behind another: nothing seen.)
        ask(&window, |app, cx| app.message(Msg::SelectTab(MainTab::Pins.index()), cx));
        let (new_said, changed_said) = ("New since you last looked", "Changed since you last looked");
        let nodes = until_nodes(&window, "each pin's dot", |nodes| says(nodes, new_said) && says(nodes, changed_said) && head(nodes, "3 pins · 2 changed"));
        let mark = |said: &str| named(&nodes, "Status", said)[0].clone();
        assert!(inside(&mark(new_said), named(&nodes, "Group", "Standup")[0]), "Standup's dot by its title");
        assert_eq!(badge(&window), two, "seen in a window that isn't in front");
        // (The window the person uses: Standup is seen, Calls, folded, isn't.)
        let marked = || loop {
            if let Request::ActivityMark { seqs, seen, .. } = asked.recv_timeout(WAIT).expect("the host is told what was seen") {
                break (seqs, seen);
            }
        };
        // (A list of what is new is asked for before that, and comes after it.)
        ask(&window, |app, _| app.activity.asking = true);
        ask(&window, |_, cx| cx.headless_active(true));
        assert_eq!(marked(), (vec![5], Some(true)));
        until_nodes(&window, "Standup's dot gone, Calls' kept", |nodes| !says(nodes, new_said) && says(nodes, changed_said) && head(nodes, "3 pins · 1 changed"));
        assert_eq!(badge(&window), one, "counted with the tab shown");
        // (That list comes; and the tab is left, and shown again.)
        ask(&window, move |app, cx| {
            app.activity.asking = false;
            app.pins_new(first, cx);
        });
        ask(&window, |app, cx| app.message(Msg::SelectTab(MainTab::Agent.index()), cx));
        ask(&window, |app, cx| app.message(Msg::SelectTab(MainTab::Pins.index()), cx));
        until_nodes(&window, "Calls' dot still", |nodes| !says(nodes, new_said) && says(nodes, changed_said) && head(nodes, "3 pins · 1 changed"));
        assert_eq!(badge(&window), one);
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Fold(vec!["calls".into()], Some(false))), cx));
        assert_eq!(marked(), (vec![6], Some(true)), "opened, it is seen");
        until_nodes(&window, "no dot", |nodes| !says(nodes, changed_said) && head(nodes, "3 pins"));
        assert_eq!(badge(&window), None);

        // An ask: amber, till the host says it is ended. (Each push drawn, as its message is.)
        let mut asking = decisions(2);
        asking.attention = Some(olo_armada_proto::PinAttention { why: "Release v2 waits for your Go".into(), by: "b-x".into(), since: 2, ask_id: "a1".into() });
        let page = new(&[unseen("standup", false, 9), unseen("calls", false, 10)]);
        let (standup_now, calls_now) = (standup.clone(), calls.clone());
        ask(&window, |_, cx| cx.headless_active(false));
        until_nodes(&window, "the window left", |_| ask(&window, |_, cx| !cx.is_window_active()));
        ask(&window, move |app, cx| {
            app.pins_came(vec![standup_now, asking, calls_now], cx);
            app.pins_new(page, cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "the ask's alert", |nodes| !named(nodes, "Button", "Got It").is_empty() && head(nodes, "3 pins · 2 changed"));
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Release v2 waits for your Go")), "its why");
        assert_eq!(badge(&window), says_of("1", "amber", "1 pin asks you to look at it · 2 changed"));
        let got_it = named(&nodes, "Button", "Got It")[0].clone();
        assert!(got_it.enabled && inside(&got_it, &named(&nodes, "Group", "Decisions")[0].clone()));
        let at = point(px(got_it.x + got_it.width / 2.0), px(got_it.y + got_it.height / 2.0));
        ask(&window, move |_, cx| cx.headless_click(at));
        let ended = loop {
            match asked.recv_timeout(WAIT).expect("Got It told the host") {
                Request::PinAttention { tree_id, name, why, .. } => break (tree_id, name, why),
                _ => continue,
            }
        };
        assert_eq!(ended, ("t".to_owned(), "decisions".to_owned(), None));
        olo_kit::lint::until_drawn(&window, "Got It answered, and the project read again", |app, _| app.actions_out == 0);
        ask(&window, move |app, cx| {
            app.pins_came(vec![standup, decisions(3), calls], cx);
            cx.invalidate();
        });
        assert_eq!(badge(&window), two, "the ask ended, the slate count again");
        window.close();
    }

    /// A pin's press, as the person meets it (ARMADA-HOST-3 B1, point 6; request 109): at
    /// once every button of the pin is off and "Sending…" is said under them, and pressed
    /// again it sends nothing more; sent, its field's words are emptied (one the view keeps
    /// stays, and a check box as it was), and it is said sent; then what became of it is
    /// said under its buttons, from the press its host keeps: the receipt's words and time
    /// (in words of its agent's harness where the app lists it, else words that name none),
    /// its agent's answer, the pin set again since, or why it wasn't given, in the error's
    /// ink (said there once: not on the status line too), its words still in the field;
    /// what its host gives cleaned and bounded here.
    /// (Faults: a press sent twice by a double click, a person left guessing what became of
    /// it, words lost when it failed, a harness named that its agent isn't, a host's bell or
    /// endless line drawn as it came.)
    #[test]
    fn a_press_says_sending_then_what_became_of_it_and_keeps_words_that_didnt_go() {
        use std::io::{BufRead, Write};
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-press-fate");
        let sock = dir.join("d.sock");
        // (A host that holds each press till the test answers it.)
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let (tx, asked) = mpsc::channel::<Request>();
        let (answer, answers) = mpsc::channel::<Option<(&'static str, &'static str)>>();
        let answers = Arc::new(std::sync::Mutex::new(answers));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (tx, answers) = (tx.clone(), answers.clone());
                std::thread::spawn(move || {
                    let mut out = stream.try_clone().unwrap();
                    for line in std::io::BufReader::new(stream).lines() {
                        let Ok(line) = line else { return };
                        let Ok(env) = serde_json::from_str::<olo_armada_proto::RpcEnvelope>(&line) else { return };
                        let pressed = matches!(env.request, Request::PinAction { .. });
                        let _ = tx.send(env.request);
                        let reply = match pressed.then(|| answers.lock().unwrap().recv_timeout(WAIT).ok().flatten()).flatten() {
                            Some((code, why)) => olo_armada_proto::RpcReply::err(env.id, code, why),
                            None => olo_armada_proto::RpcReply::ok(env.id, ResponseData::Ok),
                        };
                        if out.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let conn = conn_to(&sock);
        let view = serde_json::json!({ "type": "column", "children": [
            { "type": "button", "label": "Ask for an Update", "action": "ask" },
            { "type": "field", "id": "topic", "label": "Topic", "keep": true },
            { "type": "checkbox", "id": "urgent", "label": "Urgent", "value": true },
            { "type": "field", "id": "note", "label": "Note for b-x" },
            { "type": "row", "align": "end", "children": [{ "type": "button", "label": "Send Note", "action": "note" }] }
        ] });
        let standup = |presses: Vec<olo_armada_proto::PinPress>, stamp: i64| PinInfo { presses, ..pin("standup", "Standup", false, view.clone(), serde_json::json!({}), stamp) };
        let first = standup(Vec::new(), 1_000);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| on_pins(vec![first], Some(conn), cx));
        let type_in = |window: &WindowHandle<ArmadaApp>, note: &'static str, topic: &'static str| {
            ask(window, move |app, cx| {
                for ((_, id), field) in &app.pins_pane.fields {
                    field.update(cx, |f, cx| f.set_text(if id == "note" { note } else { topic }, cx));
                }
            })
        };
        let typed = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |app, cx| {
                let mut words: Vec<(String, String)> = app.pins_pane.fields.iter().map(|((_, id), f)| (id.clone(), f.read(cx).text().to_owned())).collect();
                words.sort();
                words
            })
        };
        // Each reply lets the next press through. A duplicate would arrive
        // ahead of the next expected action or carry the previous field value.
        let next_press = || loop {
            if let Request::PinAction { action, values, .. } = asked.recv_timeout(WAIT).expect("the host gets a press") {
                break (action, values);
            }
        };
        until_nodes(&window, "the pin's fields", |nodes| ["note", "topic"].iter().all(|id| !named(nodes, "TextInput", id).is_empty()));
        type_in(&window, "ship it", "Release");
        let enter = |window: &WindowHandle<ArmadaApp>| {
            let nodes = olo_kit::lint::nodes(window);
            let field = named(&nodes, "TextInput", "note")[0];
            let at = point(px(field.x + field.width / 2.0), px(field.y + field.height / 2.0));
            ask(window, move |_, cx| cx.headless_click(at));
            until_nodes(window, "focus on the note", |n| named(n, "TextInput", "note")[0].focused);
            ask(window, |_, cx| cx.headless_key("enter")).recv_timeout(WAIT).unwrap();
        };
        enter(&window);
        ask(&window, |_, cx| cx.headless_key("enter")).recv_timeout(WAIT).unwrap();
        let nodes = until_nodes(&window, "Sending…", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Sending…")));
        assert!(!named(&nodes, "Button", "Send Note")[0].enabled && !named(&nodes, "Button", "Ask for an Update")[0].enabled, "a button of the pin on while one is sent");
        let sending = nodes.iter().find(|n| n.name.as_deref() == Some("Sending…")).unwrap();
        assert!(sending.y > named(&nodes, "Button", "Send Note")[0].y, "“Sending…” said elsewhere than under its button");
        let sent = next_press();
        assert_eq!(sent, ("note".to_owned(), serde_json::json!({ "note": "ship it", "topic": "Release", "urgent": true })), "Return sent the wrong action or sent twice");
        // (Sent: the note emptied, the topic kept, the check box as it was; said under its
        // button till its host shows the press.)
        answer.send(None).unwrap();
        let nodes = until_nodes(&window, "the buttons on again", |nodes| named(nodes, "Button", "Send Note").first().is_some_and(|b| b.enabled));
        assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|n| n.starts_with("Sent to b-x at "))), "a press sent said nothing till its host showed it");
        assert!(named(&nodes, "CheckBox", "Urgent")[0].checked == Some(true));
        assert_eq!(typed(&window), vec![("note".to_owned(), String::new()), ("topic".to_owned(), "Release".to_owned())]);

        // (What became of it, from the press the host keeps, as every app has it.)
        let h24 = olo_kit::when::twenty_four_hour();
        let at_said = |ms: i64| olo_kit::when::time(ms / 1000, h24);
        let press = |status: Option<olo_armada_proto::DeliveryStatus>, failed: Option<&str>, answer: Option<(&str, i64)>| olo_armada_proto::PinPress {
            id: "p1".into(),
            action: "note".into(),
            row: None,
            by: "sam".into(),
            at: 2_000_000,
            receipt: status.map(|s| olo_armada_proto::SendReceipt::new("b-x", s, "m1")),
            failed: failed.map(str::to_owned),
            answer: answer.map(|(text, at)| olo_armada_proto::PinAnswered { text: text.into(), by: "b-x".into(), at }),
            ..Default::default()
        };
        let shows = |window: &WindowHandle<ArmadaApp>, pin: PinInfo, said: String| {
            ask(window, move |app, cx| {
                app.pins_came(vec![pin], cx);
                cx.invalidate();
            });
            let nodes = until_nodes(window, &said, |nodes| nodes.iter().any(|n| n.name.as_deref() == Some(said.as_str())));
            let line = nodes.iter().find(|n| n.name.as_deref() == Some(said.as_str())).unwrap().clone();
            let group = named(&nodes, "Group", "Standup")[0].clone();
            assert!(inside(&line, &group) && line.y > named(&nodes, "Button", "Send Note")[0].y, "{said}: under the pin's buttons, in its box");
            line
        };
        shows(&window, standup(vec![press(Some(olo_armada_proto::DeliveryStatus::Delivered), None, None)], 1_000), format!("Sent to b-x at {}.", at_said(2_000_000)));
        // (Its owner not one the app lists (removed, or not listed yet): words that name
        // neither its harness nor whether it runs.)
        use olo_armada_proto::DeliveryStatus::{QueuedForStep, StoredInInbox};
        let kept = |status| standup(vec![press(Some(status), None, None)], 1_000);
        shows(&window, kept(StoredInInbox), format!("b-x has this in its inbox: it’s given to it at its prompt. · {}", at_said(2_000_000)));
        // (With the files the person attached: counted on its line.)
        let with_files = |status| standup(vec![olo_armada_proto::PinPress { files: 2, ..press(Some(status), None, None) }], 1_000);
        shows(&window, with_files(olo_armada_proto::DeliveryStatus::Delivered), format!("Sent to b-x at {}, with 2 files.", at_said(2_000_000)));
        shows(&window, with_files(StoredInInbox), format!("b-x has this in its inbox: it’s given to it at its prompt. · 2 files · {}", at_said(2_000_000)));
        shows(&window, kept(QueuedForStep), format!("b-x is busy: it gets this once it’s free. · {}", at_said(2_000_000)));
        // (Listed, a Codex stopped and then running: its own words.)
        let listed = |live: bool| {
            ask(&window, move |app, cx| {
                let state = if live { olo_armada_proto::AgentState::Working } else { olo_armada_proto::AgentState::Stopped };
                let agent = serde_json::json!({ "agent_id": "b-x", "handle": "b-x", "tree_id": "t", "cli": CliKind::Codex, "cwd": "/w", "state": state, "updated_at": 0 });
                app.agents = vec![serde_json::from_value(agent).unwrap()];
                cx.invalidate();
            })
        };
        listed(false);
        shows(&window, kept(StoredInInbox), format!("b-x isn’t running: this waits in its inbox for its next start. · {}", at_said(2_000_000)));
        listed(true);
        shows(&window, kept(QueuedForStep), format!("b-x is working: it gets this after its current turn. · {}", at_said(2_000_000)));
        let mut steer = press(Some(QueuedForStep), None, None);
        steer.receipt.as_mut().unwrap().via = Some(olo_armada_proto::DeliveryRoad::Typed);
        shows(&window, standup(vec![steer], 1_000), format!("b-x is working: it gets this after its current step. · {}", at_said(2_000_000)));
        // (Its answer as the host gave it, cleaned and bounded here: no host is trusted to.)
        let long = format!("on it,\u{7} shipping now {}", "x".repeat(400));
        shows(
            &window,
            standup(vec![press(Some(olo_armada_proto::DeliveryStatus::Delivered), None, Some((long.as_str(), 2_060_000)))], 1_000),
            format!("b-x: on it, shipping now {}… · {}", "x".repeat(279), at_said(2_060_000)),
        );
        shows(&window, standup(vec![press(Some(olo_armada_proto::DeliveryStatus::Delivered), None, None)], 2_120_000), format!("b-x updated this pin at {}.", at_said(2_120_000)));

        // (Not given its agent: its words stay, said at its buttons once and not on the
        // status line too.)
        type_in(&window, "again", "Release");
        let nodes = until_nodes(&window, "the buttons", |nodes| named(nodes, "Button", "Send Note").first().is_some_and(|b| b.enabled));
        let send = named(&nodes, "Button", "Send Note")[0].clone();
        let at = point(px(send.x + send.width / 2.0), px(send.y + send.height / 2.0));
        ask(&window, move |_, cx| {
            cx.headless_click(at);
            cx.headless_click(at);
        });
        assert_eq!(next_press(), ("note".into(), serde_json::json!({ "note":"again", "topic":"Release", "urgent":true })));
        answer.send(Some((olo_armada_proto::PIN_PRESS_NOT_SENT, "b-x is no longer in the project"))).unwrap();
        until_nodes(&window, "the buttons on again", |nodes| named(nodes, "Button", "Send Note").first().is_some_and(|b| b.enabled));
        assert_eq!(typed(&window)[0], ("note".to_owned(), "again".to_owned()), "a failed press emptied its field");
        assert_eq!(ask(&window, |app, _| app.toast.clone()), None, "said on the status line as well as on the pin");
        let failed = shows(
            &window,
            standup(vec![olo_armada_proto::PinPress { id: "p2".into(), ..press(None, Some("b-x is no longer\u{7} in the project"), None) }], 1_000),
            format!("Not sent to b-x at {}: b-x is no longer in the project", at_said(2_000_000)),
        );
        assert_eq!(failed.role, "Error");

        // The field stays while its author replaces the row and marks a different action.
        let mut revised = standup(Vec::new(), 3_000_000);
        revised.view["children"][4]["children"] = serde_json::json!([
            { "type": "button", "label": "Approve", "action": "approve" },
            { "type": "button", "label": "Send Changes", "action": "changes", "default": true }
        ]);
        ask(&window, move |app, cx| {
            app.pins_came(vec![revised], cx);
            cx.invalidate();
        });
        until_nodes(&window, "the revised row", |n| !named(n, "Button", "Send Changes").is_empty());
        enter(&window);
        assert_eq!(next_press(), ("changes".into(), serde_json::json!({ "note":"again", "topic":"Release", "urgent":true })));
        answer.send(None).unwrap();
        window.close();
    }

    /// What became of a press is said at the control pressed, from the press its host keeps,
    /// as every app shows it (request 109). A decision's choice, in turn: sent and waiting
    /// for its agent (the receipt's words), taken ("has had this since"), worked on (its
    /// agent's words and a bar of how far), reminded and unanswered, answered, and acted on
    /// (its answer set, or set back); or not sent, in the error's ink, its buttons on again.
    /// While it stands its `pressed` words are in place of its buttons; the line at the
    /// pin's foot doesn't say it again. A plan's Approve, a job's Stop, a checklist's tick,
    /// a decision table's row and a plain button each say theirs at the control; another
    /// person's press names them; a second app shows the same. A tick's or a row's press its
    /// host kept as acted on ends for good: the item reset after (the checklist for the next
    /// release, the question asked again), the tick is as its data says with no line under
    /// it and the row's buttons are back, in a second app too. (Faults: Ben's "press a
    /// button and no idea if anything happened"; a press said only at the foot, out of
    /// view; a state one app keeps and another doesn't show; "you" of someone else's
    /// press; a reset item held on the person's old press again.)
    #[test]
    fn a_press_is_said_at_its_control_in_each_state_its_host_keeps() {
        use olo_armada_proto::{DeliveryStatus, PinAnswered, PinPress, PinWorking, SendReceipt};
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-press-at");
        let sock = dir.join("d.sock");
        let _host = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        // (A host of today's, which keeps what became of a press.)
        let current = || olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_FEEDBACK, ..crate::projects::test_host::status(true) };
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 900.0), move |cx| {
            let mut app = on_pins(Vec::new(), Some(conn), cx);
            app.status = Some(current());
            app
        });
        let me = ask(&window, |app, _| app.config.user.handle.clone());
        let h24 = olo_kit::when::twenty_four_hour();
        let time = |ms: i64| olo_kit::when::time(ms / 1000, h24);
        const SET: i64 = 1_000;
        const PRESSED: i64 = 2_000_000;
        let kind_pin = |kind: &str, title: &str, data: Value, presses: Vec<PinPress>, stamp: i64| {
            let of = olo_armada_proto::pin_kinds::kind(kind).unwrap();
            let mut made = pin(kind, title, false, of.expand(&data).unwrap(), data, stamp);
            made.kind = Some(kind.into());
            made.presses = presses;
            made
        };
        let press = |action: &str, by: &str| PinPress { id: "p1".into(), action: action.into(), by: by.into(), at: PRESSED, receipt: Some(SendReceipt::new("b-x", DeliveryStatus::Delivered, "m1")), ..Default::default() };
        // (The pins shown, and the window's nodes once `said` is among them, said once.)
        let shown = |pins: Vec<PinInfo>, said: &str| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            });
            let nodes = until_nodes(&window, said, |nodes| nodes.iter().any(|n| n.name.as_deref() == Some(said)));
            assert_eq!(nodes.iter().filter(|n| n.name.as_deref() == Some(said)).count(), 1, "“{said}” said twice (at its control and at the pin's foot?)");
            nodes
        };
        let node = |nodes: &[UiNode], said: &str| nodes.iter().find(|n| n.name.as_deref() == Some(said)).cloned().unwrap();
        let buttons = |nodes: &[UiNode], label: &str| named(nodes, "Button", label).into_iter().cloned().collect::<Vec<_>>();

        // A decision's choice, in each state. (Its data, the example's: one question.)
        let decision = olo_armada_proto::pin_kinds::kind("decision").unwrap().example();
        let choose = "choose:suite-machine:0";
        let card = |p: PinPress| kind_pin("decision", "Suite", decision.clone(), vec![p], SET);
        let in_place = |nodes: &[UiNode], said: &str| {
            let (chose, line, group) = (node(nodes, "You chose Approve"), node(nodes, said), named(nodes, "Group", "Suite")[0].clone());
            assert!(buttons(nodes, "Approve").is_empty() && buttons(nodes, "Decline").is_empty(), "{said}: its buttons shown beside “You chose Approve”");
            assert!(inside(&line, &group) && line.y > chose.y, "{said}: not under “You chose Approve” in its pin");
        };
        let waiting = PinPress { receipt: Some(SendReceipt::new("b-x", DeliveryStatus::QueuedForStep, "m1")), ..press(choose, &me) };
        let said = format!("b-x is busy: it gets this once it’s free. · {}", time(PRESSED));
        in_place(&shown(vec![card(waiting)], &said), &said);
        let taken = PinPress { taken: Some(PRESSED + 60_000), ..press(choose, &me) };
        let said = format!("b-x has had this since {}.", time(PRESSED + 60_000));
        in_place(&shown(vec![card(taken.clone())], &said), &said);
        let working = PinPress { working: Some(PinWorking { text: "Moving the suite".into(), done: Some(2), of: Some(5), by: "b-x".into(), at: PRESSED + 120_000 }), ..taken.clone() };
        let nodes = shown(vec![card(working)], "b-x: Moving the suite");
        in_place(&nodes, "b-x: Moving the suite");
        assert!(nodes.iter().any(|n| n.role == "ProgressBar" && n.value.as_deref() == Some("2 of 5")), "how far, with no bar");
        let reminded = PinPress { reminded: Some(PRESSED + 90_000), ..taken.clone() };
        let said = format!("b-x has had this since {} and hasn’t answered.", time(PRESSED + 60_000));
        in_place(&shown(vec![card(reminded)], &said), &said);
        let answered = PinPress { answer: Some(PinAnswered { text: "Going with a machine of its own".into(), by: "b-x".into(), at: PRESSED + 180_000 }), ..taken.clone() };
        let said = format!("b-x: Going with a machine of its own · {}", time(PRESSED + 180_000));
        in_place(&shown(vec![card(answered.clone())], &said), &said);
        // (Acted on: its answer set, said in its place; the agent's words the pin's record.)
        let mut decided = decision.clone();
        decided["questions"][0]["answer"] = "Approve".into();
        let nodes = shown(vec![kind_pin("decision", "Suite", decided, vec![answered], PRESSED + 240_000)], &said);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Decided: Approve")) && buttons(&nodes, "Approve").is_empty(), "the answer set isn't said in the buttons' place");
        // (Set back, with no answer: its buttons again, on, the pin's record under them.)
        let said = format!("b-x updated this pin at {}.", time(PRESSED + 240_000));
        let nodes = shown(vec![kind_pin("decision", "Suite", decision.clone(), vec![taken.clone()], PRESSED + 240_000)], &said);
        assert!(buttons(&nodes, "Approve").first().is_some_and(|b| b.enabled) && node(&nodes, &said).y > buttons(&nodes, "Approve")[0].y, "set back: its buttons not on again, or the record not under them");
        // (Not sent: why, in the error's ink, under its buttons, on again.)
        let failed = PinPress { receipt: None, failed: Some("b-x is stopped".into()), ..press(choose, &me) };
        let said = format!("Not sent to b-x at {}: b-x is stopped", time(PRESSED));
        let nodes = shown(vec![card(failed)], &said);
        assert!(node(&nodes, &said).role == "Error" && buttons(&nodes, "Approve").first().is_some_and(|b| b.enabled) && buttons(&nodes, "Decline").first().is_some_and(|b| b.enabled), "a press not sent held its buttons, or was said in another ink");
        // (Another person's press names them.)
        let theirs = PinPress { taken: Some(PRESSED + 60_000), ..press(choose, "kim") };
        let nodes = shown(vec![card(theirs)], "kim pressed Approve");
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("You chose Approve")), "“you” of kim's press");

        // A plan's Approve, a job's Stop: their words in place of their buttons.
        let plan = olo_armada_proto::pin_kinds::kind("plan").unwrap().example();
        let said = format!("b-x has had this since {}.", time(PRESSED + 60_000));
        let nodes = shown(vec![kind_pin("plan", "Plan", plan, vec![PinPress { taken: Some(PRESSED + 60_000), ..press("approve", &me) }], SET)], &said);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Approved by you")) && buttons(&nodes, "Approve").is_empty() && buttons(&nodes, "Ask for Changes").is_empty(), "a plan approved shows its buttons");
        let job = olo_armada_proto::pin_kinds::kind("job").unwrap().example();
        let nodes = shown(vec![kind_pin("job", "Deploy", job, vec![PinPress { taken: Some(PRESSED + 60_000), ..press("stop:7f3a2c", &me) }], SET)], &said);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Stop asked")) && buttons(&nodes, "Stop").is_empty(), "a job's Stop asked shows Stop");

        // A checklist's tick: the person's tick, off, from its host's press; said under it.
        let checklist = olo_armada_proto::pin_kinds::kind("checklist").unwrap().example();
        let tick = PinPress { ticked: Some(true), taken: Some(PRESSED + 60_000), ..press("tick:staging", &me) };
        let nodes = shown(vec![kind_pin("checklist", "Release", checklist.clone(), vec![tick.clone()], SET)], &said);
        let ticked = named(&nodes, "CheckBox", "Try a checkout on staging with a test card")[0].clone();
        assert!(ticked.checked == Some(true) && !ticked.enabled && node(&nodes, &said).y > ticked.y, "a tick pressed isn't the person's, held, with its press under it");
        // (Another tick of the list set meanwhile: this one still held.)
        let mut other = checklist.clone();
        other["items"][2]["done"] = true.into();
        let nodes = shown(vec![kind_pin("checklist", "Release", other, vec![tick.clone()], PRESSED + 240_000)], &said);
        assert!(named(&nodes, "CheckBox", "Try a checkout on staging with a test card")[0].checked == Some(true), "another item set let this tick go");
        // (Its item set to it, by a set alone: let go, the pin's record under it. Then reset
        // for the next release: as its data says, on, and nothing under it, between it and
        // the next tick; the pin's record at its foot, under the last.)
        let staging = |nodes: &[UiNode]| named(nodes, "CheckBox", "Try a checkout on staging with a test card").first().map(|n| (*n).clone());
        let acted_tick = PinPress { acted: Some(PRESSED + 120_000), ..tick };
        let mut checked = checklist.clone();
        checked["items"][1]["done"] = true.into();
        assert_eq!(checked["items"][1]["id"], "staging", "the example's items moved");
        let set_said = format!("b-x updated this pin at {}.", time(PRESSED + 120_000));
        let nodes = shown(vec![kind_pin("checklist", "Release", checked, vec![acted_tick.clone()], PRESSED + 120_000)], &set_said);
        assert!(staging(&nodes).is_some_and(|t| t.checked == Some(true) && t.enabled), "a tick acted on by a set is still held");
        let reset = kind_pin("checklist", "Release", checklist.clone(), vec![acted_tick], PRESSED + 240_000);
        let record = format!("b-x updated this pin at {}.", time(PRESSED + 240_000));
        let lines = [format!("b-x has had this since {}.", time(PRESSED + 60_000)), record.clone(), set_said];
        let let_go = move |nodes: &[UiNode]| {
            let (Some(tick), Some(next), Some(foot)) = (staging(nodes), named(nodes, "CheckBox", "Know the rollback command").first().map(|n| (*n).clone()), nodes.iter().find(|n| n.name.as_deref() == Some(record.as_str()))) else { return false };
            let under = nodes.iter().any(|n| n.y > tick.y && n.y < next.y && n.name.as_ref().is_some_and(|name| lines.contains(name)));
            tick.checked == Some(false) && tick.enabled && !under && foot.y > next.y
        };
        ask(&window, {
            let reset = reset.clone();
            move |app, cx| {
                app.pins_came(vec![reset], cx);
                cx.invalidate();
            }
        });
        until_nodes(&window, "the reset tick as its data says, nothing under it", let_go);

        // A decision table's row: its words in place of its buttons, in its row alone.
        let mut two = decision.clone();
        two["questions"] = serde_json::json!([decision["questions"][0].clone(), { "id": "old-pins", "question": "Keep the old pins' table?", "choices": ["Keep", "Drop"] }]);
        let row = PinPress { row: Some("suite-machine".into()), grid: Some(0), taken: Some(PRESSED + 60_000), ..press(choose, &me) };
        let nodes = shown(vec![kind_pin("decision", "Decisions", two.clone(), vec![row.clone()], SET)], &said);
        // (A row whose first cell is blocks is named by its key.)
        let first = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref() == Some("suite-machine")).unwrap().clone();
        assert!(inside(&node(&nodes, "You chose Approve"), &first) && inside(&node(&nodes, &said), &first), "said outside its row");
        assert!(buttons(&nodes, "Keep").first().is_some_and(|b| b.enabled), "another row held");
        // (Acted on, its row decided, then asked again: its buttons back, on.)
        let asked_again = kind_pin("decision", "Decisions", two, vec![PinPress { acted: Some(PRESSED + 120_000), ..row }], PRESSED + 240_000);
        let chooses = |nodes: &[UiNode]| {
            let first = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref() == Some("suite-machine"));
            first.is_some_and(|first| nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Approve") && n.enabled && inside(n, first))) && !nodes.iter().any(|n| n.name.as_deref() == Some("You chose Approve"))
        };
        ask(&window, {
            let asked_again = asked_again.clone();
            move |app, cx| {
                app.pins_came(vec![asked_again], cx);
                cx.invalidate();
            }
        });
        until_nodes(&window, "the row asked again, its buttons on", chooses);

        // A plain button: on, its press said under it.
        let view = serde_json::json!({ "type": "row", "align": "end", "children": [{ "type": "button", "label": "Refresh", "action": "refresh" }] });
        let refreshed = PinPress { answer: Some(PinAnswered { text: "Refreshing now".into(), by: "b-x".into(), at: PRESSED + 30_000 }), ..press("refresh", &me) };
        let standup = PinInfo { presses: vec![refreshed], ..pin("standup", "Standup", false, view, serde_json::json!({}), SET) };
        let said = format!("b-x: Refreshing now · {}", time(PRESSED + 30_000));
        let nodes = shown(vec![standup.clone()], &said);
        assert!(buttons(&nodes, "Refresh")[0].enabled && node(&nodes, &said).y > buttons(&nodes, "Refresh")[0].y, "a plain button held after its answer, or its answer not under it");

        // Another app shows the same, from its host's press alone: the line, the reset tick,
        // the row asked again. (With no connection its controls are off: what it holds is
        // read.)
        let other = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 900.0), move |cx| {
            let mut app = on_pins(vec![standup, reset, asked_again], None, cx);
            app.status = Some(current());
            app
        });
        until_nodes(&other, "the other app's line", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some(said.as_str())));
        let nodes = until_nodes(&other, "the other app's tick and row", |nodes| !named(nodes, "CheckBox", "Try a checkout on staging with a test card").is_empty() && !named(nodes, "Button", "Keep").is_empty());
        let tick = named(&nodes, "CheckBox", "Try a checkout on staging with a test card")[0].clone();
        assert!(tick.checked == Some(false) && !named(&nodes, "Button", "Approve").is_empty() && !nodes.iter().any(|n| n.name.as_deref() == Some("You chose Approve")), "another app held the reset tick, or the row asked again, on the old press");
        other.close();
        window.close();
    }

    /// A pin asked to be shown (`pin_reveal`, as a note about it pressed or its item in
    /// Activity asks) is brought into view on the Pins tab, however far down it is and
    /// though the tab is laid out already. (Fault: the tab shown at its top, the pin the
    /// note was about out of sight.)
    #[test]
    fn a_pin_revealed_is_brought_into_view() {
        let _lint = olo_kit::lint::Lint::new();
        let pins: Vec<PinInfo> =
            (0..12).map(|i| pin(&format!("p{i}"), &format!("Pin {i}"), false, serde_json::json!({ "type": "text", "text": "One line of words." }), serde_json::json!({}), 1)).collect();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 560.0, 480.0), move |cx| {
            let mut app = on_pins(pins, None, cx);
            app.tab = MainTab::Agent;
            app
        });
        let shown = |nodes: &[UiNode], title: &str| named(nodes, "Group", title).first().is_some_and(|g| g.y >= 0.0 && g.y + g.height <= 480.0);
        // (Shown at its top, the last pin out of sight; asked for, brought into view, though
        // the tab is laid out already.)
        ask(&window, |app, cx| app.message(Msg::SelectTab(MainTab::Pins.index()), cx));
        let nodes = until_nodes(&window, "the tab at its top", |nodes| shown(nodes, "Pin 0"));
        assert!(!shown(&nodes, "Pin 11"), "every pin in view: the test shows nothing");
        ask(&window, |app, cx| app.pin_reveal("p11".into(), cx));
        until_nodes(&window, "Pin 11 in view", |nodes| shown(nodes, "Pin 11"));
        window.close();
    }

    /// A pin's pictures are fetched once each, by their hash, and drawn; one that is no PNG
    /// or JPEG, or whose bytes aren't those its pin names, is a box saying so, and isn't
    /// fetched again as the pins change. Resized, a picture drawn never goes back to its box,
    /// and is made once at its new size when the resize rests, not at each step. (Its rest
    /// held long and ended by the test itself: nothing slept on.)
    #[test]
    fn a_pins_pictures_are_fetched_once_and_those_that_cant_be_shown_say_why() {
        let _lint = olo_kit::lint::Lint::new();
        let mut png = Vec::new();
        image::RgbaImage::from_fn(1600, 1000, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 160, 255])).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let gif = b"GIF89a\x10\x00\x10\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x10\x00\x10\x00\x00\x02\x02D\x01\x00;".to_vec();
        let sha = |bytes: &[u8]| -> String { sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect() };
        let dir = host_dir("pin-pictures");
        let sock = dir.join("d.sock");
        let (_, fetched) = pins_host(&sock, vec![("i-good".into(), png.clone()), ("i-gif".into(), gif.clone()), ("i-bent".into(), png.clone())], 0);
        let conn = conn_to(&sock);
        let picture =
            |key: &str, sha256: String, w: u32, h: u32| olo_armada_proto::PinPicture { key: key.into(), item_id: format!("i-{key}"), name: format!("{key}.png"), size: 1, sha256, width: w, height: h };
        let mut shots = pin(
            "shots",
            "Shots",
            false,
            serde_json::json!({ "type": "column", "children": [{ "type": "picture", "picture": "good" }, { "type": "picture", "picture": "gif" }, { "type": "picture", "picture": "bent" }] }),
            Value::Null,
            1,
        );
        shots.pictures = vec![picture("good", sha(&png), 1600, 1000), picture("gif", sha(&gif), 16, 16), picture("bent", "0".repeat(64), 64, 48)];
        let again = shots.clone();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 900.0), move |cx| on_pins(vec![shots], Some(conn), cx));
        let shown = |nodes: &[UiNode]| nodes.iter().any(|n| n.role == "Image" && n.name.as_deref() == Some("good.png") && n.clickable);
        let not_png = "This picture can’t be shown: it can’t be read as a PNG or a JPEG.";
        let bent = "This picture can’t be shown: its bytes aren’t the ones its pin names.";
        let said = |nodes: &[UiNode], words: &str| nodes.iter().any(|n| n.name.as_deref() == Some(words));
        until_nodes(&window, "the pictures drawn or said", |nodes| shown(nodes) && said(nodes, not_png) && said(nodes, bent));
        // (The pins told again, as a pin's data set every few minutes tells them.)
        ask(&window, move |app, cx| {
            app.pins_came(vec![again], cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "drawn again", |nodes| shown(nodes));
        assert!(said(&nodes, not_png) && said(&nodes, bent), "a picture that can't be shown went back to its box");
        let mut asked: Vec<String> = fetched.try_iter().collect();
        asked.sort();
        assert_eq!(asked, ["i-bent", "i-gif", "i-good"], "each fetched once");
        // (The window's edge dragged in steps: the picture stands at each, and is made once
        // at the size it rests at.)
        let made = ask(&window, move |app, _| {
            app.pins_pane.pictures.rest = Duration::from_secs(3600);
            app.pins_pane.pictures.made_count
        });
        let good = |nodes: &[UiNode]| nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some("good.png")).cloned();
        let mut was = good(&nodes).expect("the picture drawn").width;
        for width in [1180.0, 1160.0, 1140.0, 1120.0, 1100.0] {
            ask(&window, move |_, cx| cx.resize_window(olo_kit::size(px(width), px(900.0))));
            let nodes = until_nodes(&window, "the picture drawn at the new width", |nodes| good(nodes).is_some_and(|n| n.width != was));
            let picture = good(&nodes).unwrap();
            assert!(picture.clickable, "the picture went back to its box at {width}");
            was = picture.width;
        }
        assert_eq!(ask(&window, |app, _| app.pins_pane.pictures.made_count), made, "made while the drag went on");
        // (Each step's size rests by itself: only the one still drawn is made.)
        let resting = ask(&window, |app, _| app.pins_pane.pictures.resting());
        assert_eq!(resting.len(), 5, "a step's size not resting: {resting:?}");
        ask(&window, move |app, cx| {
            for (sha256, device) in resting {
                app.message(Msg::Pins(PinsMsg::Rested(sha256, device)), cx);
            }
        });
        assert_eq!(ask(&window, |app, _| app.pins_pane.pictures.made_count), made + 1, "not made once for one drag");
        let at = good(&until_nodes(&window, "drawn", |nodes| good(nodes).is_some())).unwrap().width;
        let until = std::time::Instant::now() + WAIT;
        let good_sha = sha(&png);
        while ask(&window, {
            let good_sha = good_sha.clone();
            move |app, _| app.pins_pane.pictures.made_sizes(&good_sha).iter().map(|s| s.0).collect::<Vec<_>>()
        }) != [(at * olo_kit::scale_factor()).round() as u32]
        {
            assert!(std::time::Instant::now() < until, "not shown at the size the drag rested at alone");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Only a picture that can open takes Tab. Its focus must be visible to agents too.
        for _ in 0..80 {
            if good(&olo_kit::lint::nodes(&window)).is_some_and(|n| n.focused) {
                break;
            }
            ask(&window, |_, cx| cx.headless_key("tab")).recv_timeout(WAIT).expect("the display thread takes Tab");
            ask(&window, |_, _| ());
        }
        assert!(good(&olo_kit::lint::nodes(&window)).is_some_and(|n| n.focused), "Tab never marked the ready picture");
        window.close();
    }

    /// One picture in two places at two sizes (a wide pin's grid, a pin in the columns) is
    /// fetched once and made once at each size, each place shown at its own; the next
    /// drawing makes neither again.
    #[test]
    fn one_picture_in_two_places_is_made_once_at_each_size() {
        let _lint = olo_kit::lint::Lint::new();
        let mut png = Vec::new();
        image::RgbaImage::from_fn(800, 500, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 90, 255])).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let sha: String = sha2::Sha256::digest(&png).iter().map(|b| format!("{b:02x}")).collect();
        let dir = host_dir("pin-picture-sizes");
        let sock = dir.join("d.sock");
        let (_, fetched) = pins_host(&sock, vec![("i-shot".into(), png)], 0);
        let conn = conn_to(&sock);
        let shot = olo_armada_proto::PinPicture { key: "shot".into(), item_id: "i-shot".into(), name: "shot.png".into(), size: 1, sha256: sha.clone(), width: 800, height: 500 };
        let grid = serde_json::json!({ "type": "grid", "columns": [{ "title": "Who", "width": 120 }, { "title": "Shot" }], "rows": [["builder", { "type": "picture", "picture": "shot", "caption": "in the grid" }]] });
        let mut wide = pin("standup", "Standup", true, grid, Value::Null, 1);
        wide.pictures = vec![shot.clone()];
        let mut column = pin("lead", "Lead", false, serde_json::json!({ "type": "picture", "picture": "shot", "caption": "in a column" }), Value::Null, 1);
        column.pictures = vec![shot];
        // (Tall enough that both show whole: a node partly scrolled away has the bounds of
        // what shows, not of what is drawn.)
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 1400.0), move |cx| on_pins(vec![wide, column], Some(conn), cx));
        let image = |nodes: &[UiNode], name: &str| nodes.iter().find(|n| n.role == "Image" && n.name.as_deref() == Some(name) && n.clickable).cloned();
        let nodes = until_nodes(&window, "shown in both places", |nodes| image(nodes, "in the grid").is_some() && image(nodes, "in a column").is_some());
        for name in ["in the grid", "in a column"] {
            let n = image(&nodes, name).unwrap();
            assert!((n.height - n.width * 500.0 / 800.0).abs() <= 1.0, "{name}: not shown whole, its shape ({} × {})", n.width, n.height);
            let top = named(&nodes, "Label", name).first().expect("the picture's caption").y;
            let gap = top - (n.y + n.height);
            assert!(gap >= m::TIGHT, "{name}: only {gap} points between the picture and its caption");
        }
        let scale = olo_kit::scale_factor();
        let mut want: Vec<(u32, u32)> =
            ["in the grid", "in a column"].iter().map(|name| image(&nodes, name).map(|n| ((n.width * scale).round() as u32, (n.height * scale).round() as u32)).unwrap()).collect();
        want.sort_unstable();
        assert_ne!(want[0], want[1], "the two places draw one size");
        // (Each made at the device pixels its place draws, the two at once.)
        let made_sizes = |sha: String| move |app: &mut ArmadaApp, _: &mut Cx<ArmadaApp>| app.pins_pane.pictures.made_sizes(&sha);
        let until = std::time::Instant::now() + WAIT;
        while ask(&window, made_sizes(sha.clone())) != want {
            assert!(std::time::Instant::now() < until, "not made at each place's size: {:?}, not {want:?}", ask(&window, made_sizes(sha.clone())));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ask(&window, |app, _| app.pins_pane.pictures.made_count), 2, "made other than once at each size");
        // (Drawn again: nothing made, nothing resting, the two kept.)
        let drawn = ask(&window, |app, cx| {
            cx.invalidate();
            app.pins_pane.pictures.drawings()
        });
        let until = std::time::Instant::now() + WAIT;
        while ask(&window, |app, _| app.pins_pane.pictures.drawings()) == drawn {
            assert!(std::time::Instant::now() < until, "never drawn again");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ask(&window, |app, _| (app.pins_pane.pictures.made_count, app.pins_pane.pictures.resting().len())), (2, 0), "made or resting again at the next drawing");
        assert_eq!(ask(&window, made_sizes(sha.clone())), want, "a size let go at the next drawing");
        assert_eq!(fetched.try_iter().collect::<Vec<_>>(), ["i-shot"], "fetched other than once");
        window.close();
    }

    /// A tick is a press of its own: ticked, its action goes with its own value alone (none
    /// of the pin's fields or check boxes, though one is typed in, whose words stay). Refused,
    /// it is as its data says again, and can be ticked again; sent, it shows the person's
    /// tick, off, until the pin is set again, and then is as its data says: set as ticked, or
    /// set back (its agent's no). (Here from a host that keeps no presses, by this app's own
    /// record; one that keeps them holds it until its item is set:
    /// `a_press_is_said_at_its_control_in_each_state_its_host_keeps`.) Drawn meanwhile for the pin's agent (the view `pin_draw`
    /// draws its picture with, as it makes it), it is as its data says. (Faults: a tick
    /// sending the pin's fields, or emptying them; a tick held off for good after a press
    /// that never went; the agent shown a tick its pin doesn't have.)
    #[test]
    fn a_tick_is_a_press_of_its_own_value_held_until_its_pin_is_set_again() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-tick");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 1);
        let conn = conn_to(&sock);
        let release = |done: bool, stamp: i64| {
            let view = serde_json::json!({ "type": "column", "children": [
                { "type": "field", "id": "note", "label": "Note for b-x" },
                { "type": "checkbox", "id": "urgent", "label": "Urgent", "value": true },
                { "type": "tick", "id": "staging", "label": "Try a checkout on staging", "value": "{{done}}", "action": "tick:staging", "detail": "Card 4242 4242 4242 4242, any date ahead" },
                { "type": "row", "align": "end", "children": [{ "type": "button", "label": "Send Note", "action": "note" }] }
            ] });
            pin("release", "Release", false, view, serde_json::json!({ "done": done }), stamp)
        };
        let first = release(false, 1_000);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| on_pins(vec![first], Some(conn), cx));
        const TICK: &str = "Try a checkout on staging";
        let tick = |window: &WindowHandle<ArmadaApp>, what: &str, is: fn(&UiNode) -> bool| until_nodes(window, what, |nodes| named(nodes, "CheckBox", TICK).first().is_some_and(|t| is(t)));
        let press = |window: &WindowHandle<ArmadaApp>, nodes: &[UiNode]| {
            let t = named(nodes, "CheckBox", TICK)[0];
            let at = point(px(t.x + 8.0), px(t.y + t.height / 2.0));
            ask(window, move |_, cx| cx.headless_click(at));
        };
        // (The next press the host is sent.)
        let next = || loop {
            match asked.recv_timeout(WAIT).expect("a press sent") {
                Request::PinAction { action, values, .. } => break (action, values),
                _ => continue,
            }
        };
        let nodes = tick(&window, "the tick, on", |t| t.enabled && t.checked == Some(false));
        ask(&window, |app, cx| {
            for field in app.pins_pane.fields.values() {
                field.update(cx, |f, cx| f.set_text("ship it", cx));
            }
        });
        // (Refused: as its data says again, on.)
        press(&window, &nodes);
        assert_eq!(next(), ("tick:staging".to_owned(), serde_json::json!({ "staging": true })), "a tick's press, its own value alone");
        let nodes = tick(&window, "the refused tick let go", |t| t.enabled && t.checked == Some(false));
        // (Sent: the person's tick, off, the pin's buttons on again and its field's words kept.)
        press(&window, &nodes);
        assert_eq!(next().1, serde_json::json!({ "staging": true }));
        let nodes = until_nodes(&window, "the tick held", |nodes| {
            named(nodes, "CheckBox", TICK).first().is_some_and(|t| !t.enabled && t.checked == Some(true)) && named(nodes, "Button", "Send Note").first().is_some_and(|b| b.enabled)
        });
        assert_eq!(named(&nodes, "CheckBox", "Urgent")[0].checked, Some(true));
        let typed = ask(&window, |app, cx| app.pins_pane.fields.values().map(|f| f.read(cx).text().to_owned()).collect::<Vec<_>>());
        assert_eq!(typed, ["ship it"], "a tick emptied the pin's field");
        // (Drawn for its agent while held, as `pin_draw` makes its view: as its data says, and
        // ticked where its data is.)
        for done in [false, true] {
            let shown = release(done, 1_000);
            let drawn = olo_kit::open_window(WindowOptions::new("Pin for its agent", 400.0, 600.0), move |_| {
                crate::pin_draw::PinDrawing::fresh(shown.clone(), crate::pin_draw::NARROWEST_COLUMN, Vec::new(), None, Default::default())
            });
            let until = std::time::Instant::now() + WAIT;
            let checked = loop {
                if let Some(t) = olo_kit::lint::nodes(&drawn).iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some(TICK)) {
                    break t.checked;
                }
                assert!(std::time::Instant::now() < until, "the agent's picture never drew its tick");
                std::thread::sleep(Duration::from_millis(20));
            };
            assert_eq!(checked, Some(done), "the agent's picture of data done {done} while the person's tick is held");
            drawn.close();
        }
        // (Set as ticked: as its data says, on; unticked, and set back: ticked again, on.)
        let set = release(true, 2_000);
        ask(&window, move |app, cx| {
            app.pins_came(vec![set], cx);
            cx.invalidate();
        });
        let nodes = tick(&window, "the tick set, on", |t| t.enabled && t.checked == Some(true));
        press(&window, &nodes);
        assert_eq!(next().1, serde_json::json!({ "staging": false }));
        tick(&window, "the untick held", |t| !t.enabled && t.checked == Some(false));
        let set = release(true, 3_000);
        ask(&window, move |app, cx| {
            app.pins_came(vec![set], cx);
            cx.invalidate();
        });
        tick(&window, "the tick set back, on", |t| t.enabled && t.checked == Some(true));
        window.close();
    }

    /// A plan asks with a field and two buttons, none the default: Return in its field
    /// presses nothing, and Ask for Changes with the field empty sends its empty words, as
    /// the skill tells the agent it gets them. (Faults: Return approving a plan the person
    /// was still writing changes to; an empty ask for changes sent as something else.)
    #[test]
    fn a_plans_field_presses_nothing_on_return_and_its_empty_words_are_sent() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-plan-return");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let plan = olo_armada_proto::pin_kinds::kind("plan").unwrap();
        let data = plan.example();
        let mut made = pin("plan", "Plan", false, plan.expand(&data).unwrap(), data, 1);
        made.kind = Some("plan".into());
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 900.0), move |cx| on_pins(vec![made], Some(conn), cx));
        let nodes = until_nodes(&window, "the plan's field and buttons", |nodes| !named(nodes, "TextInput", "changes").is_empty() && !named(nodes, "Button", "Approve").is_empty());
        let field = named(&nodes, "TextInput", "changes")[0];
        let at = point(px(field.x + field.width / 2.0), px(field.y + field.height / 2.0));
        ask(&window, move |_, cx| cx.headless_click(at));
        until_nodes(&window, "the field focused", |nodes| named(nodes, "TextInput", "changes").first().is_some_and(|f| f.focused));
        ask(&window, |_, cx| cx.headless_key("enter")).recv_timeout(WAIT).expect("the display thread takes the key");
        // (Nothing on its way once the key is taken: a press is marked as it is handled.)
        assert!(ask(&window, |app, _| app.pins_pane.locals.is_empty()), "Return pressed a plan's button");
        let nodes = until_nodes(&window, "Return should explain how to send", |n| n.iter().any(|v| v.name.as_deref() == Some("Press a button to send") && !v.offscreen));
        let changes = named(&nodes, "Button", "Ask for Changes")[0];
        let at = point(px(changes.x + changes.width / 2.0), px(changes.y + changes.height / 2.0));
        ask(&window, move |_, cx| cx.headless_click(at));
        // (The first press the host is sent is the click's: Return sent none before it.)
        let first = loop {
            match asked.recv_timeout(WAIT).expect("the press sent") {
                Request::PinAction { action, values, .. } => break (action, values),
                _ => continue,
            }
        };
        assert_eq!(first, ("changes".to_owned(), serde_json::json!({ "changes": "" })));
        window.close();
    }

    #[test]
    fn return_follows_the_focused_pin_control_below_the_fold() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-return-focus");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let standup = pin(
            "standup",
            "Standup",
            true,
            serde_json::json!({
                "type":"column", "children":[
                    {"type":"field","id":"note","label":"Note"},
                    {"type":"button","label":"Send Note","action":"send","default":true}
                ]
            }),
            Value::Null,
            1,
        );
        let mut children = vec![text_block("A step in the plan"); 32];
        children.push(serde_json::json!({"type":"section","id":"details","title":"Release details","children":[text_block("Deploy on Friday")]}));
        children.push(serde_json::json!({"type":"button","label":"Decline","action":"decline"}));
        let decision = pin("decision", "Decision", true, serde_json::json!({"type":"column","children":children}), Value::Null, 2);
        let window = olo_kit::open_window(WindowOptions::new("Armada", 1060.0, 560.0), move |cx| on_pins(vec![standup, decision], Some(conn), cx));
        let drawn = || olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let press = |key: &'static str| ask(&window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).unwrap();
        let tab_to = |role: &str, name: &str| {
            for _ in 0..60 {
                let nodes = drawn();
                if let Some(node) = named(&nodes, role, name).into_iter().find(|n| n.focused) {
                    return node.clone();
                }
                press("tab");
            }
            panic!("Tab never reached {name}");
        };
        assert!(named(&drawn(), "Button", "Decline").first().is_none_or(|n| n.offscreen));
        let latch = tab_to("DisclosureTriangle", "Release details");
        assert!(!latch.offscreen);
        press("enter");
        let folded = named(&drawn(), "DisclosureTriangle", "Release details")[0].checked;
        let button = tab_to("Button", "Decline");
        assert!(!button.offscreen && button.height >= m::CONTROL_HEIGHT - 1.0, "Tab left the button clipped: {button:?}");
        press("enter");
        let first = loop {
            if let Request::PinAction { name, action, .. } = asked.recv_timeout(WAIT).expect("the focused button's press") {
                break (name, action);
            }
        };
        window.close();
        assert_eq!((folded, first), (Some(false), ("decision".into(), "decline".into())));
    }

    /// The keyboard reaches each row's buttons as their own: Tab to the second row's Approve
    /// and Space answers that row alone; and Return, with no default in a grid's rows,
    /// answers none.
    #[test]
    fn the_keyboard_presses_one_rows_button_and_return_answers_no_row() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-keys");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| on_pins(vec![decisions(1)], Some(conn), cx));
        until_nodes(&window, "the decisions drawn", |nodes| nodes.iter().any(|n| n.role == "Row"));
        let actions = |within: Duration| -> Vec<Value> {
            let until = std::time::Instant::now() + within;
            let mut said = Vec::new();
            while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
                match asked.recv_timeout(left) {
                    Ok(Request::PinAction { values, .. }) => said.push(values),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            said
        };
        ask(&window, |_, cx| cx.headless_key("enter")).recv_timeout(WAIT).expect("the display thread takes the key");
        assert!(actions(Duration::from_millis(500)).is_empty(), "Return answered a row");
        // (Tab, until the second row's Approve has the keyboard.)
        let second_approve = |nodes: &[UiNode]| {
            let row = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with("Keep the old")))?;
            named(nodes, "Button", "Approve").into_iter().find(|b| inside(b, row)).cloned()
        };
        let mut tabs = 0;
        while !second_approve(&olo_kit::lint::nodes(&window)).is_some_and(|b| b.focused) {
            assert!(tabs < 80, "Tab never reached the second row's Approve");
            ask(&window, |_, cx| cx.headless_key("tab")).recv_timeout(WAIT).expect("the display thread takes the key");
            ask(&window, |_, _| ());
            tabs += 1;
        }
        // A click answers the first question once. Space still belongs to the second.
        let nodes = olo_kit::lint::nodes(&window);
        let first = named(&nodes, "Button", "Approve")[0];
        assert!(!first.focused);
        let at = point(px(first.x + first.width / 2.0), px(first.y + first.height / 2.0));
        ask(&window, move |_, cx| cx.headless_click(at));
        assert_eq!(actions(Duration::from_secs(1)), [serde_json::json!({ "row": "h1" })]);
        assert!(second_approve(&olo_kit::lint::nodes(&window)).is_some_and(|b| b.focused), "the click moved the keyboard");
        ask(&window, |_, cx| cx.headless_key("space")).recv_timeout(WAIT).expect("the display thread takes the key");
        assert_eq!(actions(Duration::from_secs(1)), [serde_json::json!({ "row": "h2" })], "one press, of the second row");
        window.close();
    }

    /// A command that holds what hides or turns how it reads (a carriage return, a mark
    /// that turns text's direction) shows each and says so, and isn't offered to copy; nor
    /// is one longer than is shown.
    #[test]
    fn a_command_that_doesnt_read_as_it_runs_isnt_offered_to_copy() {
        let _lint = olo_kit::lint::Lint::new();
        let hiding = serde_json::json!({ "type": "command", "label": "Clean up", "command": "rm -rf ./build\r rm -rf ~ \u{202e}\u{2028}\u{e0041}" });
        let long: String = (0..olo_armada_proto::pin_view::COMMAND_LINES + 3).map(|i| format!("echo {i}\n")).collect();
        let turned = serde_json::json!({ "type": "command", "label": "Greet", "command": "echo שלום עולם > /etc/motd" });
        let pins = vec![
            pin("hiding", "Hiding", false, hiding, Value::Null, 1),
            pin("long", "Long", false, serde_json::json!({ "type": "command", "command": long }), Value::Null, 1),
            pin("turned", "Turned", false, turned, Value::Null, 1),
        ];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 900.0), move |cx| on_pins(pins, None, cx));
        let nodes = until_nodes(&window, "the commands drawn", |nodes| named(nodes, "Button", "Copy").len() == 3);
        assert!(named(&nodes, "Button", "Copy").iter().all(|b| !b.enabled), "a command not shown as it is was offered to copy");
        let said = |words: &str| nodes.iter().any(|n| n.name.as_deref() == Some(words));
        assert!(said("This holds U+000D, U+2028, U+202E, U+E0041, which don’t show: it isn’t offered to copy."));
        assert!(said("rm -rf ./build<U+000D> rm -rf ~ <U+202E><U+2028><U+E0041>"), "the hidden aren't shown as themselves");
        assert!(said("This holds words written right to left, which aren’t drawn here in the order they’d be copied: it isn’t offered to copy."));
        assert!(said("3 more lines aren’t shown: it isn’t offered to copy."));
        window.close();
    }

    /// A command's Copy puts exactly its lines on the clipboard (their spaces, a "\n"
    /// between each, none after the last, nor the blank lines at its end), and says so a
    /// moment.
    #[test]
    fn a_commands_copy_gives_exactly_its_words() {
        let _lint = olo_kit::lint::Lint::new();
        let words = "cd /var/tmp/olo-builder-2  \njato test -p olo-armada -- pins";
        let view = serde_json::json!({ "type": "command", "label": "To try it", "command": format!("{words}\n\n") });
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1200.0, 720.0), move |cx| on_pins(vec![pin("try", "Try It", false, view, Value::Null, 1)], None, cx));
        until_nodes(&window, "the command drawn", |nodes| !named(nodes, "Button", "Copy").is_empty());
        ask(&window, |app, cx| app.command("pins.controls", cx));
        until_nodes(&window, "the command's Copy button focused", |nodes| named(nodes, "Button", "Copy").iter().any(|n| n.focused));
        crate::tree_rows::refused_copy(|| assert!(ask(&window, |app, cx| app.command("pins.copy", cx))));
        assert!(named(&olo_kit::lint::nodes(&window), "Button", "Copied").is_empty(), "the display refused the copy");
        assert!(ask(&window, |app, cx| app.command("pins.copy", cx)));
        until_nodes(&window, "Copy says Copied", |nodes| !named(nodes, "Button", "Copied").is_empty());
        let (tx, rx) = mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| {
            let _ = tx.send(item.and_then(|i| i.text()));
        });
        assert_eq!(rx.recv_timeout(WAIT).expect("the clipboard answers").as_deref(), Some(words));
        for message in [PinsMsg::CopyText("try".into()), PinsMsg::CopyLink("try".into())] {
            let kept = crate::tree_rows::refused_copy(|| ask(&window, move |app, cx| app.message(Msg::Pins(message), cx)));
            assert_eq!(kept.as_deref(), Some(words));
            assert_eq!(ask(&window, |app, _| app.toast.clone()), Some(("Couldn’t be copied".into(), true)));
        }
        window.close();
    }

    /// Pin `name`, titled `title`, of b-x's, fed by `sh feed.sh --json` every `every` s,
    /// paused by `paused_by` where it is, its source's state `state`.
    fn sourced(name: &str, title: &str, every: u32, paused_by: Option<&str>, state: Value) -> PinInfo {
        let view = serde_json::json!({ "type": "stat", "label": "N", "value": "{{n}}" });
        let mut pinned = pin(name, title, false, view, serde_json::json!({ "n": 1 }), olo_armada_proto::now_ms());
        pinned.source = Some(
            serde_json::from_value(serde_json::json!({ "command": ["sh", "feed.sh", "--json"], "cwd": "/w", "every_secs": every, "paused_by": paused_by, "set_at": 1, "set_by": "b-x" })).unwrap(),
        );
        pinned.source_state = serde_json::from_value(state).ok();
        pinned
    }

    /// Whether any of `nodes` says `part`.
    fn says(nodes: &[UiNode], part: &str) -> bool {
        nodes.iter().filter_map(|n| n.name.as_deref()).any(|t| t.contains(part))
    }

    /// A pin fed by a script says in its foot how it updates: every so often, every minute
    /// for now (at rest), paused (by the person: "you"; by another, their name; by an
    /// agent, its handle), or failing, in error ink, why under it. The picture of it drawn
    /// for its agent names a person's pause by their name, never "you", and its ask the
    /// person ("asks the person to look"). (Faults: a pin that updates itself looking like
    /// any other; a failing one saying nothing of why; its agent reading "you" in its
    /// picture, of a person it can't tell.)
    #[test]
    fn a_pins_foot_says_how_it_updates_and_its_agents_picture_names_the_person() {
        let mut lint = olo_kit::lint::Lint::new();
        let why = "it exited 3: no such table: builds";
        let mut pins = vec![
            sourced("ci", "CI", 30, None, Value::Null),
            sourced("rest", "At Rest", 2, None, serde_json::json!({ "every_now_secs": 60, "why_now": "its output hasn't changed for 10 minutes" })),
            sourced("mine", "Mine", 30, Some("@sam"), Value::Null),
            sourced("ana", "Ana’s", 30, Some("@ana"), Value::Null),
            sourced("lead", "The Lead’s", 30, Some("lead"), Value::Null),
            sourced("bad", "Failing", 30, None, serde_json::json!({ "failing_since": 1, "failed": why })),
        ];
        pins[2].attention = Some(olo_armada_proto::PinAttention { why: "CI waits for your Go".into(), by: "b-x".into(), since: 1, ask_id: "a1".into() });
        let shown = pins.clone();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1400.0, 900.0), move |cx| {
            let mut app = on_pins(shown.clone(), None, cx);
            app.config.user.handle = "sam".into();
            app
        });
        let nodes = until_nodes(&window, "the pins' feet", |nodes| says(nodes, "its updates are failing"));
        for part in [
            "b-x · updates every 30 s · changed",
            "b-x · updates every minute for now · changed",
            "b-x · updates paused by you",
            "b-x · updates paused by ana",
            "b-x · updates paused by lead",
            "b-x · its updates are failing",
            why,
            "b-x asks you to look",
        ] {
            assert!(says(&nodes, part), "“{part}” isn't said: {:?}", nodes.iter().filter_map(|n| n.name.clone()).collect::<Vec<_>>());
        }
        window.close();
        let mine = pins[2].clone();
        let trees = lint.trees(&WindowOptions::new("Drawn", 320.0, 200.0), move |_| crate::pin_draw::PinDrawing::fresh(mine.clone(), 290.0, Vec::new(), None, Default::default()));
        let drawn = &trees[0].1;
        assert!(says(drawn, "b-x · updates paused by sam") && !says(drawn, "by you"), "{:?}", drawn.iter().filter_map(|n| n.name.clone()).collect::<Vec<_>>());
        assert!(says(drawn, "b-x asks the person to look") && !says(drawn, "asks you"), "{:?}", drawn.iter().filter_map(|n| n.name.clone()).collect::<Vec<_>>());
    }

    /// A host at `sock` that answers a pin's source asked of with `answer` (the project's
    /// pins as they are then), once `go` says so, and every other request well; each told
    /// to `asked`.
    fn source_host(sock: &std::path::Path, answer: Vec<PinInfo>) -> (HostFeed<Request>, mpsc::Sender<()>) {
        let (tx, asked) = mpsc::channel();
        let (go, gone) = mpsc::channel::<()>();
        let gone = Arc::new(std::sync::Mutex::new(gone));
        let (other, _) = pins_host_saying(sock, Vec::new(), 0, move |request| {
            if !matches!(request, Request::PinSource { .. }) {
                return None;
            }
            let _ = tx.send(request.clone());
            let _ = gone.lock().unwrap().recv_timeout(WAIT);
            Some(Ok(ResponseData::Pins(answer.clone())))
        });
        (HostFeed { receiver: asked, _host: other._host }, go)
    }

    /// The next ask of a pin's source the host is told of, within `within`.
    fn next_ask(asked: &mpsc::Receiver<Request>, within: Duration) -> Option<SourceAsk> {
        match asked.recv_timeout(within) {
            Ok(Request::PinSource { ask, .. }) => Some(ask),
            _ => None,
        }
    }

    /// A pin fed by a script has its updates in its menu, what runs as the account said
    /// under Update Now: Update Now says it updates in its foot until the daemon answers,
    /// and can't be asked again meanwhile. Its answer, which the daemon holds till the run
    /// ends (its deadline and grace, as long as 36 s), is waited for past the connection's
    /// own wait for any answer: a run ended at its deadline says so in the foot and on the
    /// status line, in the daemon's words. Stop Updating… takes the source off only once
    /// its alert's Stop Updating is pressed, never on its Cancel. A pin with none has none
    /// of it. (Faults: a person's press giving no sign for half a minute, or sent twice; a
    /// run that took its deadline told as the host's trouble, a read's raw words on the
    /// status line and the daemon's reason read by nobody, the app waiting 30 s; the
    /// command taken off by a slip, with no word of what it is.)
    #[test]
    fn a_pins_updates_are_in_its_menu_and_stop_updating_waits_for_its_alert() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-source");
        let sock = dir.join("host.sock");
        // (The connection's wait for an answer short, and Update Now's held past it as the
        // daemon holds it while a run takes its deadline.)
        const SHORT: Duration = Duration::from_secs(1);
        let why = "it didn't end within 30 s, and was ended";
        let failed = sourced("ci", "CI", 30, None, serde_json::json!({ "last_run_at": 5, "failing_since": 5, "failed": why }));
        let (asked, go) = source_host(&sock, vec![failed]);
        let conn = conn_within(&sock, SHORT);
        let plain = pin("plain", "Plain", false, serde_json::json!({ "type": "text", "text": "words" }), Value::Null, 1);
        let shown = vec![sourced("ci", "CI", 30, None, Value::Null), plain];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(shown.clone(), Some(conn.clone()), cx));
        let menu = |pin: &'static str| ask(&window, move |app, _| app.pin_menu(pin).entries("armada").entries.into_iter().map(|e| (e.label, e.enabled)).collect::<Vec<_>>());
        let ci = menu("ci");
        for item in ["Update Now", "Runs as b-x: sh feed.sh --json", "Pause Updates", "Stop Updating…"] {
            assert!(ci.iter().any(|(label, _)| label == item), "{item}: {ci:?}");
        }
        assert!(menu("plain").iter().all(|(label, _)| !label.contains("Updat") && !label.starts_with("Runs as")), "{:?}", menu("plain"));

        ask(&window, |app, cx| app.pins_message(PinsMsg::Source("ci".into(), SourceAsk::Run), cx));
        assert_eq!(next_ask(&asked, WAIT), Some(SourceAsk::Run));
        until_nodes(&window, "its foot, updating", |nodes| says(nodes, "b-x · updating now…"));
        assert!(menu("ci").contains(&("Update Now".to_owned(), false)), "Update Now could be asked again while it updated");
        ask(&window, |app, cx| app.pins_message(PinsMsg::Source("ci".into(), SourceAsk::Run), cx));
        std::thread::sleep(SHORT * 2);
        go.send(()).unwrap();
        let said = (0..500).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            // (Or the host's trouble, said: what a read cut short at the connection's wait came to.)
            ask(&window, |app, _| app.toast.clone().filter(|(said, _)| said.contains("CI")).or_else(|| app.call_trouble.clone().map(|trouble| (trouble, true))))
        });
        assert_eq!(said, Some((format!("“CI” couldn’t update: {why}"), true)));
        assert_eq!(ask(&window, |app, _| app.call_trouble.clone()), None, "Update Now's answer, held, was taken as the host's trouble");
        until_nodes(&window, "its foot, its updates failing", |nodes| says(nodes, "b-x · its updates are failing") && says(nodes, why));
        assert_eq!(next_ask(&asked, Duration::from_millis(300)), None, "Update Now asked twice at once");

        let alert = |app: &ArmadaApp| app.pins_pane.stopping.as_ref().map(|open| open.said.clone());
        let press = |button: usize| {
            ask(&window, move |app, cx| {
                app.pins_pane.stopping.as_ref().and_then(|open| open.window).and_then(|alert| alert.update(cx, |alert, cx| alert.message(olo_kit::widgets::alert::AlertMessage::Choose(button), cx)))
            })
        };
        ask(&window, |app, cx| app.pins_message(PinsMsg::StopUpdating("ci".into()), cx));
        let said = ask(&window, move |app, _| alert(app)).expect("Stop Updating's alert");
        assert_eq!(said, "Stop “CI” updating itself?\n\nb-x’s command is taken off:\nsh feed.sh --json\n\nThe pin stays as it is, and b-x can set a command again.");
        assert!(press(1).is_some(), "no alert to press");
        assert_eq!(next_ask(&asked, Duration::from_millis(500)), None, "its Cancel took the source off");
        ask(&window, |app, cx| app.pins_message(PinsMsg::StopUpdating("ci".into()), cx));
        assert!(press(0).is_some(), "no alert to press");
        assert_eq!(next_ask(&asked, WAIT), Some(SourceAsk::Off));
        go.send(()).unwrap();
        window.close();
    }

    /// What is asked of a pin's updates is asked of that project's pin: Stop Updating's
    /// answer, given as another project was chosen, takes nothing off that one's pin of the
    /// same name, and one project's update holds only its own pin's Update Now. Faults caught:
    /// the command taken off a pin the person was never asked about; Update Now off in a
    /// project that updates nothing.
    #[test]
    fn a_pins_updates_are_asked_of_the_project_they_were_chosen_in() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-source-projects");
        let sock = dir.join("host.sock");
        let (asked, go) = source_host(&sock, Vec::new());
        let conn = conn_to(&sock);
        let of = |tree: &str| PinInfo { tree_id: tree.into(), ..sourced("ci", "CI", 30, None, Value::Null) };
        let first = of("t");
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![first], Some(conn), cx));
        let show = |tree: &'static str| {
            let pinned = of(tree);
            ask(&window, move |app, cx| {
                app.set_active_tree(Some(tree.into()), cx);
                app.pins_came(vec![pinned], cx);
            });
        };
        let can_update = || ask(&window, |app, _| app.pin_menu("ci").entries("armada").entries.into_iter().find(|e| e.label == "Update Now").map(|e| e.enabled));
        ask(&window, |app, cx| app.pins_message(PinsMsg::StopUpdating("ci".into()), cx));
        let serial = ask(&window, |app, _| app.pins_pane.stopping.as_ref().map(|open| open.serial)).expect("Stop Updating's alert");
        show("u");
        ask(&window, move |app, cx| app.pins_message(PinsMsg::StopAnswered(serial, true), cx));
        ask(&window, |app, cx| app.pins_message(PinsMsg::Source("ci".into(), SourceAsk::Run), cx));
        let Ok(Request::PinSource { tree_id, ask: first, .. }) = asked.recv_timeout(WAIT) else { panic!("the host is asked to update") };
        assert_eq!((tree_id.as_str(), first), ("u", SourceAsk::Run), "the other project's pin was asked something else first");
        assert_eq!(can_update(), Some(false), "Update Now could be asked again while it updated");
        show("t");
        assert_eq!(can_update(), Some(true), "the other project's update holds this one's");
        go.send(()).unwrap();
        window.close();
    }

    /// Pin "ci", made at `made`, that a script updates, with a field for the person.
    fn updated_ci(made: i64) -> PinInfo {
        let view = serde_json::json!({ "type": "column", "children": [{ "type": "field", "id": "note", "label": "note" }] });
        PinInfo { created_at: made, view, ..sourced("ci", "CI", 30, None, Value::Null) }
    }

    /// Update Now chosen on pin "ci", once the host has been asked.
    fn update_now(window: &WindowHandle<ArmadaApp>, asked: &mpsc::Receiver<Request>) {
        ask(window, |app, cx| app.pins_message(PinsMsg::Source("ci".into(), SourceAsk::Run), cx));
        assert_eq!(next_ask(asked, WAIT), Some(SourceAsk::Run), "the host is asked to update it");
    }

    /// Every update asked for is answered, and what the answer brought drawn.
    fn updates_answered(window: &WindowHandle<ArmadaApp>) {
        until_nodes(window, "the update's answer", |_| ask(window, |app, _| app.pins_pane.updating.is_empty()));
    }

    #[test]
    fn a_replaced_source_keeps_its_update_and_ignores_the_previous_stop_alert() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-source-change");
        let sock = dir.join("host.sock");
        let (asked, go) = source_host(&sock, vec![updated_ci(17)]);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Armada", 1060.0, 760.0), move |cx| on_pins(vec![updated_ci(17)], Some(conn), cx));
        let serial = ask(&window, |app, cx| {
            app.pins_message(PinsMsg::StopUpdating("ci".into()), cx);
            app.pins_pane.stopping.as_ref().unwrap().serial
        });
        update_now(&window, &asked);
        let enabled = ask(&window, move |app, cx| {
            let mut replacement = updated_ci(17);
            let source = replacement.source.as_mut().unwrap();
            source.command = vec!["other".into()];
            source.set_at = 2;
            app.message(Msg::Push(Box::new(ServerPush::PinsUpdated { tree_id: "t".into(), pins: vec![replacement], bands: Vec::new() })), cx);
            app.pins_message(PinsMsg::StopAnswered(serial, true), cx);
            app.pin_menu("ci").entries("armada").entries.iter().any(|e| e.label == olo_kit::tr!("Update Now") && e.enabled)
        });
        assert!(enabled, "the previous run disabled Update Now on the replacement");
        go.send(()).unwrap();
        updates_answered(&window);
        assert!(!ask(&window, |app, _| app.toast.as_ref().is_some_and(|(s, _)| s.contains("CI"))), "the old reply reported the replacement as updated");
        ask(&window, |app, cx| app.pins_message(PinsMsg::Source("ci".into(), SourceAsk::Run), cx));
        let next = asked.recv_timeout(WAIT).expect("the new Update Now");
        assert!(matches!(next, Request::PinSource { ask: SourceAsk::Run, .. }), "the old alert stopped the new command");
        let request = serde_json::to_value(next).unwrap();
        assert_eq!(request["params"]["expected_created_at"], 17);
        assert_eq!(request["params"]["expected_set_at"], 2);
        go.send(()).unwrap();
        window.close();
    }

    /// An update's answer holds the project's pins as they were when it was given. Where the
    /// host has told of newer ones before it is read, those stay, with what the person has
    /// put in them, and nothing is said of the pin that is gone. Fault caught: a slow Update
    /// Now putting back a pin made again since, and dropping what was written in the new one.
    #[test]
    fn an_updates_late_answer_undoes_nothing_told_since() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-source-late");
        let sock = dir.join("host.sock");
        let (asked, go) = source_host(&sock, vec![updated_ci(1)]);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![updated_ci(1)], Some(conn), cx));
        update_now(&window, &asked);
        ask(&window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::PinsUpdated { tree_id: "t".into(), pins: vec![updated_ci(5)], bands: Vec::new() })), cx));
        fn note(app: &ArmadaApp) -> Option<&olo_kit::Child<TextField>> {
            app.pins_pane.fields.get(&(app.pins_pane.of(&app.pins[0]), "note".to_owned()))
        }
        until_nodes(&window, "the new pin's field", |_| ask(&window, |app, _| app.pins[0].created_at == 5 && note(app).is_some()));
        ask(&window, |app, cx| note(app).unwrap().update(cx, |field, cx| field.set_text("for the new one", cx)));
        go.send(()).unwrap();
        updates_answered(&window);
        let (made, words, said) = ask(&window, |app, cx| (app.pins[0].created_at, note(app).map(|field| field.read(cx).text().to_owned()), app.toast.clone()));
        assert_eq!((made, words.as_deref()), (5, Some("for the new one")), "the answer put back the pins it was given with");
        assert_eq!(said, None, "said of a pin that is gone");
        window.close();
    }

    /// What came of an update is said while its project is in front as it was asked, and not
    /// over what the person is told in another they have gone to, nor once they are back.
    /// Fault caught: one project's update on the status line of another, in place of its own.
    #[test]
    fn an_updates_end_is_not_said_in_another_project_or_visit() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-source-elsewhere");
        let sock = dir.join("host.sock");
        let (asked, go) = source_host(&sock, vec![updated_ci(1)]);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![updated_ci(1)], Some(conn), cx));
        for trip in [&["u"][..], &["u", "t"][..]] {
            ask(&window, |app, cx| {
                app.set_active_tree(Some("t".into()), cx);
                app.pins_came(vec![updated_ci(1)], cx);
            });
            update_now(&window, &asked);
            ask(&window, move |app, cx| {
                for tree in trip {
                    app.set_active_tree(Some((*tree).into()), cx);
                    app.pins_came(vec![PinInfo { tree_id: (*tree).into(), ..updated_ci(1) }], cx);
                }
                app.toast = None;
                cx.invalidate();
            });
            go.send(()).unwrap();
            updates_answered(&window);
            // (Its list of Activity, which this host doesn't answer, is said there too.)
            let said = ask(&window, |app, _| app.toast.clone()).filter(|(text, _)| text.contains("CI"));
            assert_eq!(said, None, "after {trip:?}");
        }
        window.close();
    }

    /// A host that keeps a board ([`olo_armada_proto::PINS_COMMENTS`]), as the app is told.
    pub(super) fn board_host(cx: &mut Cx<ArmadaApp>, pins: Vec<PinInfo>, bands: Vec<olo_armada_proto::pin_board::PinBand>, conn: Arc<crate::transport::ArmadaConn>) -> ArmadaApp {
        board_host_as_left(cx, None, pins, bands, conn)
    }

    /// [`board_host`], the window as it was `left`.
    fn board_host_as_left(cx: &mut Cx<ArmadaApp>, left: Option<crate::SavedWindowState>, pins: Vec<PinInfo>, bands: Vec<olo_armada_proto::pin_board::PinBand>, conn: Arc<crate::transport::ArmadaConn>) -> ArmadaApp {
        let mut app = on_pins_as_left(left, Vec::new(), Some(conn), cx);
        app.status = Some(olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_COMMENTS, ..crate::projects::test_host::status(true) });
        app.config.user.handle = "zoe".into();
        app.pin_bands = bands;
        app.pins_came(pins, cx);
        app
    }

    /// The answer of a host that had `threads` at `said`.
    fn threads_said(said: u64, threads: Vec<olo_armada_proto::pin_board::PinThreadFull>) -> Option<Result<ResponseData, &'static str>> {
        Some(Ok(ResponseData::PinComments(olo_armada_proto::pin_board::PinThreads { said, reader: None, threads })))
    }

    /// Pin `name`'s thread: `comments`, by b-x.
    fn thread_of(name: &str, title: &str, comments: &[&str]) -> olo_armada_proto::pin_board::PinThreadFull {
        use olo_armada_proto::pin_board::{PinComment, PinThreadFull};
        let comment = |(i, words): (usize, &&str)| PinComment {
            id: i as u64 + 1,
            by: "b-x".into(),
            role: "builder".into(),
            at: 1_000,
            text: (*words).into(),
            edited: None,
            deleted: None,
            rev: None,
            receipts: Vec::new(),
        };
        PinThreadFull { pin: name.into(), title: title.into(), comments: comments.iter().enumerate().map(comment).collect(), resolved: None, seen: Default::default() }
    }

    /// What holds a host at an answer till the test lets it go.
    pub(super) struct Gate(std::sync::Mutex<bool>, std::sync::Condvar);

    impl Gate {
        pub(super) const fn new() -> Gate {
            Gate(std::sync::Mutex::new(false), std::sync::Condvar::new())
        }

        pub(super) fn wait(&self) {
            let (_open, late) = self.1.wait_timeout_while(self.0.lock().unwrap(), WAIT, |open| !*open).unwrap();
            assert!(!late.timed_out(), "the test never let the host answer");
        }

        pub(super) fn open(&self) {
            *self.0.lock().unwrap() = true;
            self.1.notify_all();
        }
    }

    /// The next fold the host is asked for.
    fn next_fold(asked: &mpsc::Receiver<Request>) -> (Vec<String>, Option<bool>, Vec<String>, bool, Vec<String>) {
        loop {
            match asked.recv_timeout(WAIT).expect("the host is asked to fold") {
                Request::PinFold { names, fold, ids, mine, bands, .. } => break (names, fold, ids, mine, bands),
                _ => continue,
            }
        }
    }

    pub(super) fn click_node(window: &WindowHandle<ArmadaApp>, n: &UiNode) {
        let at = point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0));
        ask(window, move |_, cx| cx.headless_click(at));
    }

    mod board_edits {
        use super::*;
        use olo_armada_proto::pin_board::PinBand;

        type Answer = mpsc::Sender<Result<ResponseData, &'static str>>;

        /// Each call waits for its own answer. An independent second call can overtake it.
        struct Board {
            window: WindowHandle<ArmadaApp>,
            calls: mpsc::Receiver<(Request, Answer)>,
            _host: HostFeed<Request>,
            _dir: crate::test_dir::TestDir,
        }

        impl Board {
            fn new(pin: PinInfo, bands: Vec<PinBand>) -> Self {
                let dir = host_dir("edits");
                let sock = dir.join("d.sock");
                let (tx, calls) = mpsc::channel();
                let (host, _) = pins_host_saying(&sock, Vec::new(), 0, move |request| {
                    // Switching projects also loads Activity on this host.
                    if matches!(request, Request::DeliveryList { .. }) {
                        return Some(Ok(ResponseData::Deliveries(Vec::new())));
                    }
                    if !matches!(
                        request,
                        Request::PinList { .. } | Request::PinBands { .. } | Request::PinFold { .. } | Request::PinPlace { .. } | Request::PinAttention { .. } | Request::PinResolve { .. }
                    ) {
                        return None;
                    }
                    let (answer, rx) = mpsc::channel();
                    tx.send((request.clone(), answer)).ok()?;
                    rx.recv_timeout(WAIT).ok()
                });
                let conn = conn_to(&sock);
                let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, vec![pin], bands, conn));
                Self { window, calls, _host: host, _dir: dir }
            }

            fn press(&self, msg: PinsMsg) {
                ask(&self.window, move |app, cx| app.message(Msg::Pins(msg), cx));
            }

            fn got_it(&self) -> PinsMsg {
                ask(&self.window, |app, _| {
                    let pin = &app.pins[0];
                    PinsMsg::GotIt(app.pins_pane.of(pin), pin.attention.as_ref().unwrap().ask_id.clone())
                })
            }

            fn next(&self) -> (Request, Answer) {
                self.calls.recv_timeout(Duration::from_secs(5)).expect("the host receives the edit")
            }

            fn push(&self, pins: Vec<PinInfo>, bands: Vec<PinBand>) {
                ask(&self.window, move |app, cx| {
                    let from = Arc::downgrade(app.conn.as_ref().unwrap());
                    app.message(Msg::Heard(from, Box::new(ServerPush::PinsUpdated { tree_id: "t".into(), pins, bands })), cx);
                });
            }
        }

        impl Drop for Board {
            fn drop(&mut self) {
                self.window.close();
            }
        }

        #[test]
        fn dropping_the_board_releases_the_mock_listener() {
            let mut board = Board::new(plan(), vec![]);
            let calls = std::mem::replace(&mut board.calls, mpsc::channel().1);
            drop(board);
            assert!(matches!(calls.recv_timeout(Duration::from_secs(2)), Err(mpsc::RecvTimeoutError::Disconnected)), "the listener still owns the call sender");
        }

        #[test]
        fn local_folds_end_with_the_pin_even_when_the_replacement_looks_identical() {
            let board = Board::new(plan(), vec![]);
            let after = ask(&board.window, |app, cx| {
                app.status.as_mut().unwrap().pins = 0;
                app.pane_knows_host();
                app.pins_message(PinsMsg::FoldSection("plan".into(), "dates".into(), false), cx);
                app.open_for_me("plan", true, vec!["dates".into()], cx);
                let mut pin = plan();
                pin.updated_at += 1;
                app.pins_came(vec![pin.clone()], cx);
                let local = (app.pins_pane.opened_here.len(), app.pins_pane.sections_here.len());
                let version = app.pins_pane.changes_of("plan");
                pin.created_at += 1;
                app.pins_came(vec![pin], cx);
                (local, app.pins_pane.opened_here.len(), app.pins_pane.sections_here.len(), app.pins_pane.changes_of("plan") > version)
            });
            assert_eq!(after, ((2, 1), 0, 0, true));
        }

        #[test]
        fn a_replacement_while_away_keeps_its_folds_when_an_old_edit_finishes() {
            let board = Board::new(plan(), vec![]);
            // This host accepts changes to the pin's width but keeps
            // no personal folds. Following a link opens the pin here.
            ask(&board.window, |app, cx| {
                app.status.as_mut().unwrap().pins = 0;
                app.pane_knows_host();
                app.open_for_me("plan", true, vec!["dates".into()], cx);
                assert!(!app.pins_pane.folded(&app.pins[0]));
            });
            board.press(PinsMsg::Place("plan".into(), true));
            let (request, held) = board.next();
            assert!(matches!(request, Request::PinPlace { .. }));
            ask(&board.window, |app, cx| app.set_active_tree(Some("next".into()), cx));
            let mut replacement = plan();
            replacement.created_at += 1;
            let made = replacement.created_at;
            board.push(vec![replacement], vec![]);
            held.send(Err("The old pin is gone")).unwrap();
            olo_kit::lint::until_drawn(&board.window, "the earlier project receives the replacement", move |app, _| {
                app.left_projects.values().any(|left| left.pins.first().is_some_and(|pin| pin.created_at == made))
            });
            let folded = ask(&board.window, |app, cx| {
                app.set_active_tree(Some("t".into()), cx);
                app.pins_pane.folded(&app.pins[0])
            });
            assert!(folded, "following a link in the old pin opened its replacement");
        }

        #[test]
        fn got_it_only_answers_the_question_that_was_shown() {
            let mut pin = plan();
            pin.attention = Some(olo_armada_proto::PinAttention { why: "Check the dates".into(), by: "sam".into(), since: 1, ask_id: "first".into() });
            let board = Board::new(pin.clone(), vec![]);
            let first = board.got_it();
            pin.attention.as_mut().unwrap().ask_id = "second".into();
            board.push(vec![pin.clone()], vec![]);
            board.press(first);
            assert_eq!(ask(&board.window, |app, _| app.pins[0].attention.clone()), pin.attention, "a different question was dismissed");
            let second = board.got_it();
            pin.created_at += 1;
            board.push(vec![pin.clone()], vec![]);
            board.press(second);
            assert_eq!(ask(&board.window, |app, _| app.pins[0].attention.clone()), pin.attention, "the replacement pin lost its question");
            assert_eq!(ask(&board.window, |app, _| app.pins_pane.edit_number), 0);
            let nodes = until_nodes(&board.window, "the replacement pin’s question", |nodes| !named(nodes, "Button", "Got It").is_empty());
            click_node(&board.window, named(&nodes, "Button", "Got It")[0]);
            let sent = board.next().0;
            assert!(matches!(sent, Request::PinAttention { why: None, .. }));
            let params = &serde_json::to_value(sent).unwrap()["params"];
            assert_eq!(params["expected_ask_id"], "second");
            assert_eq!(params["expected_created_at"], pin.created_at);
        }

        fn hold_got_it(replace_pin: bool) {
            let mut pin = plan();
            pin.attention = Some(olo_armada_proto::PinAttention { why: "Check the dates".into(), by: "sam".into(), since: 1, ask_id: "first".into() });
            let board = Board::new(pin.clone(), vec![]);
            let button = || {
                let nodes = until_nodes(&board.window, "the question", |nodes| !named(nodes, "Button", "Got It").is_empty());
                let b = named(&nodes, "Button", "Got It")[0];
                point(px(b.x + b.width / 2.0), px(b.y + b.height / 2.0))
            };
            let at = button();
            let mouse = |down| ask(&board.window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).unwrap();

            mouse(true);
            if replace_pin {
                pin.created_at += 1;
            } else {
                pin.attention.as_mut().unwrap().ask_id = "second".into();
            }
            board.push(vec![pin.clone()], vec![]);
            assert_eq!(button(), at);
            mouse(false);
            olo_kit::lint::drawn(&board.window, |_| ());
            assert_eq!(ask(&board.window, |app, _| app.pins[0].attention.clone()), pin.attention, "the release answered a new question");
            assert_eq!(ask(&board.window, |app, _| app.pins_pane.edit_number), 0);

            // A redraw of the same question must still let the press finish.
            mouse(true);
            pin.updated_at += 1;
            board.push(vec![pin], vec![]);
            assert_eq!(button(), at);
            mouse(false);
            assert!(matches!(board.next().0, Request::PinAttention { why: None, .. }));
        }

        #[test]
        fn holding_got_it_across_a_new_question_leaves_it_unanswered() {
            hold_got_it(false);
        }

        #[test]
        fn holding_got_it_across_a_replacement_pin_leaves_it_unanswered() {
            hold_got_it(true);
        }

        #[test]
        fn a_menu_command_stays_with_the_pin_that_opened_it() {
            let board = Board::new(plan(), vec![]);
            let open = || board.press(PinsMsg::Context("plan".into(), point(px(100.0), px(100.0))));
            let choose = || assert!(olo_kit::lint::drawn(&board.window, |cx| olo_kit::menu::choose_shown(cx, "wide")));
            open();
            let mut pin = plan();
            pin.created_at += 1;
            board.push(vec![pin.clone()], vec![]);
            choose();
            assert_eq!(ask(&board.window, |app, _| app.pins_pane.edit_number), 0, "the old menu moved the new pin");
            open();
            pin.title = "This week".into();
            board.push(vec![pin], vec![]);
            choose();
            assert!(matches!(board.next().0, Request::PinPlace { wide: Some(true), .. }));
        }

        mod refresh {
            use super::*;

            impl Board {
                fn list(&self, asked: u64, pin: PinInfo) {
                    ask(&self.window, move |app, cx| {
                        let from = Arc::downgrade(app.conn.as_ref().unwrap());
                        let list = ActionRefresh::Pins { tree_id: "t".into(), project_gen: app.project_generation, asked, pins: vec![pin] };
                        app.message(Msg::ActionRefreshed(from, Box::new(list)), cx);
                    });
                }

                fn snapshot(&self, asked: u64, pin: PinInfo, band: PinBand) {
                    ask(&self.window, move |app, cx| {
                        let from = Arc::downgrade(app.conn.as_ref().unwrap());
                        let listed =
                            crate::FullSnapshot { asked: Some(asked), asked_for: Some("t".into()), active_tree: Some("t".into()), pins: vec![pin], pin_bands: vec![band], ..Default::default() };
                        app.message(Msg::Refreshed(from, Ok(Box::new(listed))), cx);
                    });
                }

                // A third request reaching the host means the first two replies
                // have reached the window. No push has confirmed either yet.
                fn save_pair(&self, first: PinsMsg, last: PinsMsg) -> Answer {
                    self.press(first);
                    let (_, one) = self.next();
                    self.press(last);
                    one.send(Ok(ResponseData::Ok)).unwrap();
                    let (_, two) = self.next();
                    self.press(PinsMsg::Place("plan".into(), true));
                    two.send(Ok(ResponseData::Ok)).unwrap();
                    let (request, held) = self.next();
                    assert!(matches!(request, Request::PinPlace { .. }));
                    held
                }

                fn answer_check(&self, before: u64, pin: PinInfo) {
                    let (request, answer) = self.next();
                    assert!(matches!(request, Request::PinList { .. }));
                    answer.send(Ok(ResponseData::Pins(vec![pin]))).unwrap();
                    olo_kit::lint::until_drawn(&self.window, "the checked list", move |app, _| app.pushed.pins_since(before));
                }
            }

            fn week(folded: bool) -> PinBand {
                PinBand { name: "Week".into(), folded: false, folded_by: [("zoe".into(), folded)].into() }
            }

            fn open_plan() -> PinInfo {
                let mut pin = plan();
                pin.person_folds.insert("zoe".into(), [(String::new(), false)].into());
                pin
            }

            #[test]
            fn a_snapshot_started_before_remove_keeps_only_its_band_reply() {
                let board = Board::new(plan(), vec![week(false)]);
                let earlier = ask(&board.window, |app, _| app.pushed.ask());
                board.press(PinsMsg::Remove("plan".into()));
                let (request, read) = board.next();
                assert!(matches!(request, Request::PinList { .. }));
                read.send(Ok(ResponseData::Pins(Vec::new()))).unwrap();
                olo_kit::lint::until_drawn(&board.window, "the listing after Remove Pin", |app, _| app.pins.is_empty());
                board.snapshot(earlier, plan(), week(true));
                let (empty, bands) = ask(&board.window, |app, _| (app.pins.is_empty(), app.pin_bands.clone()));
                assert!(empty, "the older listing brought the removed pin back");
                assert_eq!(bands, [week(true)]);
            }

            #[test]
            fn a_push_during_a_slow_check_waits_for_the_worker_even_on_error() {
                let board = Board::new(plan(), vec![]);
                board.press(fold(false));
                board.next().1.send(Ok(ResponseData::Ok)).unwrap();
                let (request, read) = board.next();
                assert!(matches!(request, Request::PinList { .. }));
                board.push(vec![plan()], vec![]);
                assert!(ask(&board.window, |app, _| app.pins_pane.checking.is_none()), "the push started a second check timer while the first read was outstanding");
                read.send(Err("Could not list pins")).unwrap();
                let (request, retry) = board.next();
                assert!(matches!(request, Request::PinList { .. }));
                retry.send(Ok(ResponseData::Pins(vec![plan()]))).unwrap();
                olo_kit::lint::until_drawn(&board.window, "the checked fold", |app, _| app.pins_pane.folded(&app.pins[0]));
            }

            #[test]
            fn returning_to_a_board_waits_for_its_previous_check() {
                let board = Board::new(plan(), vec![]);
                board.press(fold(false));
                board.next().1.send(Ok(ResponseData::Ok)).unwrap();
                let (request, old) = board.next();
                assert!(matches!(request, Request::PinList { .. }));
                ask(&board.window, |app, cx| {
                    app.set_active_tree(Some("next".into()), cx);
                    app.set_active_tree(Some("t".into()), cx);
                });
                assert!(ask(&board.window, |app, _| app.pins_pane.checking.is_none()), "returning started another timer before the first check answered");
                let mut other = plan();
                other.title = "Old visit".into();
                old.send(Ok(ResponseData::Pins(vec![other]))).unwrap();
                let (request, current) = board.next();
                assert!(matches!(request, Request::PinList { tree_id } if tree_id == "t"));
                assert_eq!(ask(&board.window, |app, _| app.pins[0].title.clone()), "Plan");
                current.send(Ok(ResponseData::Pins(vec![plan()]))).unwrap();
                olo_kit::lint::until_drawn(&board.window, "the current fold", |app, _| app.pins_pane.folded(&app.pins[0]));
            }

            fn check_both(list_fails: bool) {
                let mut pin = plan();
                pin.band = Some("Week".into());
                let board = Board::new(pin.clone(), vec![week(false)]);
                // This snapshot started before the saves. Each half has a change
                // the window should keep only if that part of the check fails.
                let oldest = ask(&board.window, |app, _| app.pushed.ask());
                let asked = ask(&board.window, |app, _| app.pushed.ask());
                let mut earlier_pin = pin.clone();
                earlier_pin.title = "Monday".into();
                let mut earlier_band = week(false);
                earlier_band.folded_by.insert("sam".into(), true);

                let _held = board.save_pair(fold(false), PinsMsg::FoldBand("Week".into(), true));
                let (request, list) = board.next();
                assert!(matches!(request, Request::PinList { .. }));
                list.send(if list_fails { Err("Cannot read pins") } else { Ok(ResponseData::Pins(vec![pin])) }).unwrap();
                let (request, bands) = board.next();
                assert!(matches!(request, Request::PinBands { .. }));
                bands.send(if list_fails { Ok(ResponseData::PinBands(vec![week(true)])) } else { Err("Cannot read bands") }).unwrap();
                olo_kit::lint::until_drawn(
                    &board.window,
                    "the successful half of the check",
                    move |app, _| {
                        if list_fails { app.pin_bands == [week(true)] } else { app.pins_pane.folded(&app.pins[0]) }
                    },
                );
                board.snapshot(asked, earlier_pin, earlier_band.clone());
                let state = || ask(&board.window, |app, _| (app.pins[0].title.clone(), app.pin_bands.clone(), app.pins_pane.folded(&app.pins[0]), app.band_folded("Week")));
                let title = if list_fails { "Monday" } else { "Plan" };
                let band = if list_fails { week(true) } else { earlier_band };
                let expected = (title.to_owned(), vec![band], !list_fails, true);
                assert_eq!(state(), expected);

                // The snapshot also protects the half it supplied from an even older one.
                let mut stale = plan();
                stale.title = "Friday".into();
                board.snapshot(oldest, stale, week(false));
                assert_eq!(state(), expected);
            }

            #[test]
            fn a_failed_list_does_not_prevent_checking_bands() {
                check_both(true);
            }

            #[test]
            fn a_failed_band_read_does_not_discard_the_checked_list() {
                check_both(false);
            }

            #[test]
            fn a_newer_pin_list_leaves_the_band_check_current() {
                let board = Board::new(plan(), vec![week(false)]);
                let _held = board.save_pair(fold(false), PinsMsg::FoldBand("Week".into(), true));
                let (request, list) = board.next();
                assert!(matches!(request, Request::PinList { .. }));
                let asked = ask(&board.window, |app, _| app.pushed.ask());
                let mut pin = plan();
                pin.title = "Monday".into();
                board.list(asked, pin);
                list.send(Ok(ResponseData::Pins(vec![plan()]))).unwrap();
                let (request, bands) = board.next();
                assert!(matches!(request, Request::PinBands { .. }));
                bands.send(Ok(ResponseData::PinBands(vec![week(true)]))).unwrap();
                olo_kit::lint::until_drawn(&board.window, "a check of the pending pin fold", |app, _| app.pins_pane.checking.is_some());
                let (title, bands) = ask(&board.window, |app, _| (app.pins[0].title.clone(), app.pin_bands.clone()));
                assert_eq!(title, "Monday");
                assert_eq!(bands, [week(true)]);
            }

            #[test]
            fn checking_resolve_keeps_the_open_queued_behind_the_band() {
                let board = Board::new(plan(), vec![]);
                let before = ask(&board.window, |app, _| app.pushed.count());
                board.press(PinsMsg::Resolve("plan".into(), true));
                let (_, resolve) = board.next();
                board.press(PinsMsg::FoldBand(String::new(), false));
                resolve.send(Ok(ResponseData::Ok)).unwrap();
                let (request, band) = board.next();
                assert!(matches!(request, Request::PinFold { bands, .. } if bands == [""]));
                board.press(fold(false));
                let mut pin = plan();
                pin.resolved = Some(olo_armada_proto::pin_board::PinResolved { by: "zoe".into(), at: 10 });
                board.answer_check(before, pin);
                assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])), "checking Resolve lost Open");
                band.send(Ok(ResponseData::Ok)).unwrap();
                let (request, _held) = board.next();
                assert!(matches!(request, Request::PinFold { names, fold: Some(false), .. } if names == ["plan"]));
            }

            #[test]
            fn checking_the_exact_preview_replaces_the_rollback_state() {
                let board = Board::new(plan(), vec![week(false)]);
                let before = ask(&board.window, |app, _| app.pushed.count());
                board.press(fold(false));
                let (_, open) = board.next();
                board.press(PinsMsg::FoldBand("Week".into(), true));
                open.send(Ok(ResponseData::Ok)).unwrap();
                let (_, band) = board.next();
                board.answer_check(before, open_plan());
                band.send(Err("Cannot close Week")).unwrap();
                olo_kit::lint::until_drawn(&board.window, "the band refusal", |app, _| app.toast == Some(("Cannot close Week".into(), true)));
                assert_eq!(ask(&board.window, |app, _| app.pins[0].clone()), open_plan(), "a band refusal undid a confirmed Open");
            }

            #[test]
            fn an_older_list_cannot_confirm_reopen_or_revive_an_open_thread() {
                let mut pin = open_plan();
                pin.thread = Some(thread_of("plan", "Plan", &["Review complete"]).summary());
                let board = Board::new(pin.clone(), vec![]);
                let asked = ask(&board.window, |app, _| app.pushed.ask());
                let _held = board.save_pair(PinsMsg::Resolve("plan".into(), true), PinsMsg::Resolve("plan".into(), false));
                board.list(asked, pin.clone());
                let kept = |app: &mut ArmadaApp, _: &mut Cx<ArmadaApp>| {
                    let pin = &app.pins[0];
                    pin.resolved.is_none() && !pin.thread.as_ref().unwrap().is_open() && !pin.person_folds.values().any(|f| f.contains_key(""))
                };
                assert!(ask(&board.window, kept), "the pre-click list undid the effects of Resolve");
                board.push(vec![pin.clone()], vec![]);
                assert!(ask(&board.window, kept), "a push with no sign of Resolve confirmed Reopen");
                pin.person_folds.clear();
                pin.resolved = Some(olo_armada_proto::pin_board::PinResolved { by: "zoe".into(), at: 10 });
                pin.thread.as_mut().unwrap().resolved = pin.resolved.clone();
                board.push(vec![pin], vec![]);
                assert!(ask(&board.window, kept), "the delayed Resolve undid Reopen");
            }

            #[test]
            fn an_older_list_with_new_text_cannot_confirm_the_last_open() {
                let mut pin = open_plan();
                let board = Board::new(pin.clone(), vec![]);
                let asked = ask(&board.window, |app, _| app.pushed.ask());
                let _held = board.save_pair(fold(true), fold(false));
                pin.title = "Monday".into();
                board.list(asked, pin.clone());
                assert_eq!(ask(&board.window, |app, _| app.pins[0].title.clone()), "Monday");
                pin.person_folds.get_mut("zoe").unwrap().insert(String::new(), true);
                board.push(vec![pin], vec![]);
                assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])), "the delayed Close hid the open pin");
            }

            #[test]
            fn a_pin_list_cannot_confirm_a_band_from_the_cached_folds() {
                let mut pin = plan();
                pin.band = Some("Week".into());
                let board = Board::new(pin.clone(), vec![week(false)]);
                let asked = ask(&board.window, |app, _| app.pushed.ask());
                let _held = board.save_pair(PinsMsg::FoldBand("Week".into(), true), PinsMsg::FoldBand("Week".into(), false));
                pin.title = "Monday".into();
                board.list(asked, pin.clone());
                assert_eq!(ask(&board.window, |app, _| app.pins[0].title.clone()), "Monday");
                board.push(vec![pin], vec![week(true)]);
                assert!(!ask(&board.window, |app, _| app.band_folded("Week")), "the delayed Close hid the open band");
            }

            #[test]
            fn a_push_from_before_close_cannot_confirm_open() {
                let mut pin = open_plan();
                let board = Board::new(pin.clone(), vec![]);
                let _held = board.save_pair(fold(true), fold(false));
                pin.title = "Monday".into();
                pin.updated_at += 1;
                board.push(vec![pin.clone()], vec![]);
                assert_eq!(ask(&board.window, |app, _| app.pins[0].title.clone()), "Monday");
                pin.person_folds.get_mut("zoe").unwrap().insert(String::new(), true);
                board.push(vec![pin.clone()], vec![]);
                assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])), "the delayed Close hid the open pin");
                pin.person_folds.get_mut("zoe").unwrap().insert(String::new(), false);
                board.push(vec![pin], vec![]);
                assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])));
            }

            #[test]
            fn a_delayed_first_open_cannot_confirm_the_third_click_before_its_reply() {
                let board = Board::new(plan(), vec![]);
                board.press(fold(false));
                let (_, first) = board.next();
                board.press(fold(true));
                first.send(Ok(ResponseData::Ok)).unwrap();
                let (_, second) = board.next();
                board.press(fold(false));
                second.send(Ok(ResponseData::Ok)).unwrap();
                let (request, third) = board.next();
                assert!(matches!(request, Request::PinFold { fold: Some(false), .. }));
                board.push(vec![open_plan()], vec![]);
                board.press(PinsMsg::Place("plan".into(), true));
                third.send(Ok(ResponseData::Ok)).unwrap();
                let (request, _held) = board.next();
                assert!(matches!(request, Request::PinPlace { .. }));
                let mut closed = open_plan();
                closed.person_folds.get_mut("zoe").unwrap().insert(String::new(), true);
                board.push(vec![closed.clone()], vec![]);
                assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])), "the second echo undid the third click");
                let before = ask(&board.window, |app, _| app.pushed.count());
                board.answer_check(before, open_plan());
                board.push(vec![closed], vec![]);
                assert!(ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])), "a later change in another window was hidden");
            }

            #[test]
            fn a_push_from_before_close_cannot_confirm_an_open_section() {
                let mut pin = open_plan();
                pin.person_folds.get_mut("zoe").unwrap().insert("dates".into(), false);
                let board = Board::new(pin.clone(), vec![]);
                let dates = |closed| PinsMsg::FoldSection("plan".into(), "dates".into(), closed);
                let _held = board.save_pair(dates(true), dates(false));
                pin.title = "Monday".into();
                board.push(vec![pin.clone()], vec![]);
                pin.person_folds.get_mut("zoe").unwrap().insert("dates".into(), true);
                board.push(vec![pin], vec![]);
                assert!(!ask(&board.window, |app, _| app.pins[0].person_folds["zoe"]["dates"]), "the delayed Close hid the open section");
            }

            #[test]
            fn a_push_from_before_close_cannot_confirm_an_open_band() {
                let mut pin = plan();
                pin.band = Some("Week".into());
                let board = Board::new(pin.clone(), vec![week(false)]);
                let _held = board.save_pair(PinsMsg::FoldBand("Week".into(), true), PinsMsg::FoldBand("Week".into(), false));
                pin.title = "Monday".into();
                board.push(vec![pin.clone()], vec![week(false)]);
                board.push(vec![pin], vec![week(true)]);
                assert!(!ask(&board.window, |app, _| app.band_folded("Week")), "the delayed Close hid the open band");
                let (request, answer) = board.next();
                assert!(matches!(request, Request::PinBands { .. }));
                answer.send(Ok(ResponseData::PinBands(vec![week(true)]))).unwrap();
                olo_kit::lint::until_drawn(&board.window, "the other window closed Week", |app, _| app.band_folded("Week"));
            }

            fn away_after(first: PinsMsg) {
                let board = Board::new(open_plan(), vec![]);
                board.press(first);
                let (_, held) = board.next();
                board.press(fold(false));
                board.press(PinsMsg::Place("plan".into(), true));
                ask(&board.window, |app, cx| app.set_active_tree(Some("next".into()), cx));
                let mut pin = open_plan();
                pin.title = "Monday".into();
                board.push(vec![pin], vec![]);
                held.send(Ok(ResponseData::Ok)).unwrap();
                let (request, open) = board.next();
                assert!(matches!(request, Request::PinFold { fold: Some(false), .. }));
                open.send(Ok(ResponseData::Ok)).unwrap();
                let (request, _held) = board.next();
                assert!(matches!(request, Request::PinPlace { .. }));
                ask(&board.window, |app, cx| app.set_active_tree(Some("t".into()), cx));
                assert_eq!(ask(&board.window, |app, _| app.pins[0].title.clone()), "Monday");
                let mut closed = open_plan();
                closed.person_folds.get_mut("zoe").unwrap().insert(String::new(), true);
                board.push(vec![closed], vec![]);
                assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])), "the cached push confirmed a later Open");
            }

            #[test]
            fn a_push_while_away_predates_the_queued_open() {
                away_after(fold(true));
            }

            #[test]
            fn an_unrelated_section_reply_cannot_reuse_a_push_for_the_next_pin_edit() {
                away_after(PinsMsg::FoldSection("plan".into(), "dates".into(), true));
            }

            fn resolved_open() -> Vec<PinBand> {
                vec![PinBand { name: String::new(), ..week(false) }]
            }

            fn resolved_plan() -> PinInfo {
                let mut pin = open_plan();
                pin.resolved = Some(olo_armada_proto::pin_board::PinResolved { by: "kim".into(), at: 10 });
                pin.person_folds.get_mut("zoe").unwrap().insert("dates".into(), true);
                pin
            }

            fn resolve_again(after_push: bool) {
                let mut pin = resolved_plan();
                let board = Board::new(pin.clone(), resolved_open());
                let _held = board.save_pair(PinsMsg::Resolve("plan".into(), false), PinsMsg::Resolve("plan".into(), true));
                let folded = || {
                    ask(&board.window, |app, _| {
                        let pin = &app.pins[0];
                        pin.resolved.is_some() && app.pins_pane.folded(pin) && !pin.person_folds["zoe"].contains_key("") && pin.person_folds["zoe"]["dates"]
                    })
                };
                assert!(folded());
                if after_push {
                    pin.title = "Monday".into();
                    board.push(vec![pin], resolved_open());
                    assert_eq!(ask(&board.window, |app, _| app.pins[0].title.clone()), "Monday");
                } else {
                    board.press(PinsMsg::Place("plan".into(), false));
                }
                assert!(folded(), "the previous personal Open came back");
            }

            #[test]
            fn a_title_push_cannot_undo_resolving_an_open_pin_again() {
                resolve_again(true);
            }

            #[test]
            fn a_width_click_cannot_undo_resolving_an_open_pin_again() {
                resolve_again(false);
            }

            #[test]
            fn only_the_reader_who_opens_after_resolving_an_open_pin_again_sees_it_open() {
                let mut pin = resolved_plan();
                pin.person_folds.insert("kim".into(), [(String::new(), false)].into());
                let board = Board::new(pin.clone(), resolved_open());
                board.press(PinsMsg::Resolve("plan".into(), false));
                board.press(PinsMsg::Resolve("plan".into(), true));
                board.press(fold(false));
                board.press(PinsMsg::Place("plan".into(), true));
                for _ in 0..3 {
                    board.next().1.send(Ok(ResponseData::Ok)).unwrap();
                }
                let (request, _held) = board.next();
                assert!(matches!(request, Request::PinPlace { .. }));
                pin.title = "Monday".into();
                board.push(vec![pin], resolved_open());
                assert!(
                    ask(&board.window, |app, _| {
                        let pin = &app.pins[0];
                        pin.resolved.is_some() && !app.pins_pane.folded(pin) && !pin.person_folds["zoe"][""] && pin.person_folds["zoe"]["dates"] && pin.is_folded_for(Some("kim"))
                    }),
                    "only the new Open should survive Resolve"
                );
            }

            #[test]
            fn an_empty_thread_and_no_folds_do_not_prove_reopen() {
                let board = Board::new(plan(), vec![]);
                let _held = board.save_pair(PinsMsg::Resolve("plan".into(), true), PinsMsg::Resolve("plan".into(), false));
                board.push(vec![plan()], vec![]);
                let mut pin = plan();
                pin.resolved = Some(olo_armada_proto::pin_board::PinResolved { by: "zoe".into(), at: 10 });
                board.push(vec![pin], vec![]);
                assert!(ask(&board.window, |app, _| app.pins[0].resolved.is_none()), "the delayed Resolve undid Reopen");
            }

            fn stale_open(before_reply: bool) {
                let mut pin = open_plan();
                pin.thread = Some(thread_of("plan", "Plan", &["Check the dates"]).summary());
                let board = Board::new(pin.clone(), resolved_open());
                board.press(PinsMsg::Resolve("plan".into(), true));
                let (_, resolve) = board.next();
                board.press(fold(false));
                resolve.send(Ok(ResponseData::Ok)).unwrap();
                let (_, open) = board.next();
                board.press(PinsMsg::Place("plan".into(), true));
                pin.title = "Monday".into();
                if before_reply {
                    board.push(vec![pin.clone()], resolved_open());
                }
                open.send(Ok(ResponseData::Ok)).unwrap();
                let (request, _held) = board.next();
                assert!(matches!(request, Request::PinPlace { .. }));
                if !before_reply {
                    board.push(vec![pin], resolved_open());
                }
                assert!(
                    ask(&board.window, |app, _| {
                        let pin = &app.pins[0];
                        pin.title == "Monday" && pin.resolved.is_some() && !pin.thread.as_ref().unwrap().is_open() && !app.pins_pane.folded(pin)
                    }),
                    "replaying Resolve erased the later Open"
                );
            }

            #[test]
            fn the_old_fold_before_the_reply_does_not_confirm_open_after_resolve() {
                stale_open(true);
            }

            #[test]
            fn the_old_fold_after_the_reply_does_not_confirm_open_after_resolve() {
                stale_open(false);
            }

            #[test]
            fn one_combined_push_keeps_open_after_resolve_and_reopen() {
                let mut pin = plan();
                pin.thread = Some(thread_of("plan", "Plan", &["Check the dates"]).summary());
                let board = Board::new(pin.clone(), vec![]);
                board.press(PinsMsg::Resolve("plan".into(), true));
                board.press(PinsMsg::Resolve("plan".into(), false));
                board.press(fold(false));
                board.press(PinsMsg::Place("plan".into(), true));
                for _ in 0..3 {
                    board.next().1.send(Ok(ResponseData::Ok)).unwrap();
                }
                let (request, _held) = board.next();
                assert!(matches!(request, Request::PinPlace { .. }));
                pin.thread.as_mut().unwrap().resolved = Some(olo_armada_proto::pin_board::PinResolved { by: "zoe".into(), at: 10 });
                pin.person_folds = open_plan().person_folds;
                board.push(vec![pin], vec![]);
                assert!(
                    ask(&board.window, |app, _| {
                        let pin = &app.pins[0];
                        pin.resolved.is_none() && !pin.thread.as_ref().unwrap().is_open() && !app.pins_pane.folded(pin)
                    }),
                    "the final board collapsed the reopened pin"
                );
            }

            #[test]
            fn checking_bands_drops_a_queued_fold_for_a_missing_band_but_keeps_resolved() {
                let board = Board::new(plan(), vec![week(false), PinBand { name: "Month".into(), ..week(false) }]);
                board.press(PinsMsg::FoldBand("Week".into(), true));
                let (_, first) = board.next();
                board.press(PinsMsg::Place("plan".into(), true));
                first.send(Ok(ResponseData::Ok)).unwrap();
                let (_, width) = board.next();
                board.press(PinsMsg::FoldBand("Month".into(), true));
                board.press(PinsMsg::FoldBand(String::new(), false));
                let (request, answer) = board.next();
                assert!(matches!(request, Request::PinBands { .. }));
                answer.send(Ok(ResponseData::PinBands(vec![week(true)]))).unwrap();
                olo_kit::lint::until_drawn(&board.window, "Month removed", |app, _| app.pin_bands.len() == 1);
                width.send(Ok(ResponseData::Ok)).unwrap();
                let (request, _held) = board.next();
                assert!(matches!(request, Request::PinFold { bands, .. } if bands == [""]), "the host was asked to fold a missing band");
            }

            #[test]
            fn a_resolution_push_before_the_answer_redraws_the_hosts_attribution() {
                let board = Board::new(plan(), resolved_open());
                board.press(PinsMsg::Resolve("plan".into(), true));
                let (_, reply) = board.next();
                let mut pin = plan();
                pin.resolved = Some(olo_armada_proto::pin_board::PinResolved { by: "kim".into(), at: 1_000 });
                board.push(vec![pin], resolved_open());
                let title = || olo_kit::lint::drawn(&board.window, |cx| olo_kit::agent::tree(cx).nodes);
                let pending = title();
                assert!(says(&pending, "zoe ·") && !says(&pending, "kim ·"));
                reply.send(Ok(ResponseData::Ok)).unwrap();
                olo_kit::lint::until_drawn(&board.window, "the host's attribution", |app, _| app.pins[0].resolved.as_ref().is_some_and(|r| r.by == "kim"));
                assert!(says(&title(), "kim ·"), "the folded title still shows the preview");
            }

            #[test]
            fn a_late_width_answer_cannot_undo_a_disconnected_fold() {
                let board = Board::new(plan(), vec![]);
                board.press(PinsMsg::Place("plan".into(), true));
                let (_, _held) = board.next();
                let serial = ask(&board.window, |app, _| {
                    app.conn = None;
                    app.pane_knows_host();
                    app.pins_pane.edit_number
                });
                board.press(fold(false));
                assert!(!ask(&board.window, |app, _| app.pins[0].is_folded()));
                board.press(PinsMsg::Edited(serial, folds::Answer::Saved(Some(true))));
                assert!(!ask(&board.window, |app, _| app.pins[0].is_folded()), "the previous connection undid an offline Open");
            }

            #[test]
            fn returning_to_the_same_pins_checks_the_band_saved_while_away() {
                check_on_return(true);
            }

            #[test]
            fn returning_without_a_listing_checks_the_band_saved_while_away() {
                check_on_return(false);
            }

            fn check_on_return(listed: bool) {
                let mut pin = plan();
                pin.band = Some("Week".into());
                let board = Board::new(pin, vec![week(true)]);
                board.press(PinsMsg::FoldBand("Week".into(), false));
                let (_, _held) = board.next();
                let serial = ask(&board.window, |app, cx| {
                    let serial = app.pins_pane.edit_number;
                    app.set_active_tree(Some("next".into()), cx);
                    serial
                });
                board.press(PinsMsg::Edited(serial, folds::Answer::Saved(None)));
                ask(&board.window, move |app, cx| {
                    app.set_active_tree(Some("t".into()), cx);
                    if listed {
                        app.pin_bands = vec![week(true)];
                        app.pins_came(app.pins.clone(), cx);
                    }
                });
                let (request, list) = board.next();
                assert!(matches!(request, Request::PinBands { tree_id, .. } if tree_id == "t"));
                list.send(Ok(ResponseData::PinBands(vec![week(true)]))).unwrap();
                olo_kit::lint::until_drawn(&board.window, "the other window closed Week", |app, _| app.band_folded("Week"));
            }
        }

        fn plan() -> PinInfo {
            folded_pin("plan", "Plan", serde_json::json!([folded_section("dates", "Dates", text_block("Friday"))]), 1)
        }

        fn fold(folded: bool) -> PinsMsg {
            PinsMsg::Fold(vec!["plan".into()], Some(folded))
        }

        #[test]
        fn an_old_list_and_new_words_leave_the_pin_section_and_band_open() {
            let mut pin = plan();
            pin.band = Some("Week".into());
            let band = PinBand { name: "Week".into(), folded: true, folded_by: Default::default() };
            let board = Board::new(pin.clone(), vec![band.clone()]);
            let asked = ask(&board.window, |app, _| app.pushed.ask());
            board.press(PinsMsg::FoldBand("Week".into(), false));
            let (request, answer) = board.next();
            assert!(matches!(request, Request::PinFold { bands, .. } if bands == ["Week"]));
            board.press(fold(false));
            board.press(PinsMsg::FoldSection("plan".into(), "dates".into(), false));
            let shown = |words: &str| says(&olo_kit::lint::nodes(&board.window), words);
            assert!(shown("Friday"));
            let listed = pin.clone();
            ask(&board.window, move |app, cx| {
                let from = Arc::downgrade(app.conn.as_ref().unwrap());
                let list = ActionRefresh::Pins { tree_id: "t".into(), project_gen: app.project_generation, asked, pins: vec![listed] };
                app.message(Msg::ActionRefreshed(from, Box::new(list)), cx);
            });
            let listed_open = shown("Friday");
            pin.view["children"][0]["children"][0]["text"] = "Monday".into();
            pin.updated_at += 1;
            board.push(vec![pin.clone()], vec![band.clone()]);
            assert_eq!((listed_open, shown("Monday")), (true, true), "a refresh closed the board over the new words");

            // The band echoes after the reply, the section before its reply.
            answer.send(Ok(ResponseData::Pins(vec![pin.clone()]))).unwrap();
            let (_, answer) = board.next();
            board.push(vec![pin.clone()], vec![band.clone()]);
            assert!(shown("Monday"));
            let mut open = band.clone();
            open.folded_by.insert("zoe".into(), false);
            pin.person_folds.entry("zoe".into()).or_default().insert(String::new(), false);
            answer.send(Ok(ResponseData::Pins(vec![pin.clone()]))).unwrap();
            let (request, answer) = board.next();
            assert!(matches!(request, Request::PinFold { ids, .. } if ids == ["dates"]));
            pin.person_folds.get_mut("zoe").unwrap().insert("dates".into(), false);
            board.push(vec![pin.clone()], vec![open]);
            answer.send(Ok(ResponseData::Pins(vec![pin.clone()]))).unwrap();
            assert!(shown("Monday"));
            board.press(PinsMsg::Place("plan".into(), true));
            let (_, _held) = board.next();
            pin.person_folds.clear();
            board.push(vec![pin], vec![band]);
            assert!(!shown("Monday"), "a change in another window could no longer fold the pin");
            assert!(ask(&board.window, |app, _| app.band_folded("Week") && app.pins[0].person_folds.is_empty()));
        }

        #[test]
        fn rapid_clicks_keep_the_last_choice_and_send_it_after_the_first() {
            let board = Board::new(plan(), vec![]);
            board.press(fold(false));
            let (request, first) = board.next();
            assert!(matches!(request, Request::PinFold { fold: Some(false), .. }));
            for choice in [true, false, true] {
                board.press(fold(choice));
            }
            board.press(PinsMsg::Place("plan".into(), true));
            let mut opened = plan();
            opened.person_folds.insert("zoe".into(), [(String::new(), false)].into());
            board.push(vec![opened.clone()], vec![]);
            assert!(ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])), "the first echo undid the last click");
            assert!(board.calls.try_recv().is_err());
            first.send(Ok(ResponseData::Pins(vec![opened.clone()]))).unwrap();
            let (request, last) = board.next();
            assert!(matches!(request, Request::PinFold { fold: Some(true), .. }));
            opened.person_folds.get_mut("zoe").unwrap().insert(String::new(), true);
            last.send(Ok(ResponseData::Pins(vec![opened.clone()]))).unwrap();
            let (request, _held) = board.next();
            assert!(matches!(request, Request::PinPlace { .. }), "sent redundant intermediate folds");
            board.push(vec![plan()], vec![]);
            assert!(ask(&board.window, |app, _| app.pins[0].person_folds["zoe"][""]));
            board.push(vec![opened], vec![]);
            assert!(ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])));
        }

        #[test]
        fn resolve_reopen_width_and_got_it_show_before_the_host_answers() {
            let mut pin = plan();
            pin.attention = Some(olo_armada_proto::PinAttention { why: "Check the dates".into(), by: "sam".into(), since: 1, ask_id: "first".into() });
            pin.person_folds.insert("zoe".into(), [(String::new(), false), ("dates".into(), false)].into());
            pin.person_folds.insert("kim".into(), [(String::new(), false)].into());
            let board = Board::new(pin.clone(), vec![]);
            board.press(PinsMsg::Resolve("plan".into(), true));
            let (_, answer) = board.next();
            let resolved = ask(&board.window, |app, _| {
                let p = &app.pins[0];
                (p.resolved.is_some(), p.is_folded_for(Some("zoe")), p.is_folded_for(Some("kim")), p.person_folds["zoe"].get("dates").copied())
            });
            board.press(PinsMsg::Resolve("plan".into(), false));
            board.press(PinsMsg::Place("plan".into(), true));
            board.press(board.got_it());
            let reopened = ask(&board.window, |app, _| {
                let p = &app.pins[0];
                (p.resolved.is_none(), p.is_wide(), p.attention.is_none())
            });
            assert_eq!((resolved, reopened), ((true, true, true, Some(false)), (true, true, true)));
            pin.attention.as_mut().unwrap().ask_id = "next".into();
            board.push(vec![pin], vec![]);
            assert_eq!(ask(&board.window, |app, _| app.pins[0].attention.as_ref().unwrap().ask_id.clone()), "next");
            answer.send(Err("Could not resolve")).unwrap();
            let (request, answer) = board.next();
            assert!(matches!(request, Request::PinResolve { resolved: false, .. }));
            assert!(ask(&board.window, |app, _| app.pins[0].resolved.is_none() && app.pins[0].is_wide() && app.toast == Some(("Could not resolve".into(), true))));
            answer.send(Ok(ResponseData::Ok)).unwrap();
            let (request, answer) = board.next();
            assert!(matches!(request, Request::PinPlace { .. }));
            answer.send(Err("Could not move")).unwrap();
            olo_kit::lint::until_drawn(&board.window, "the refused move", |app, _| app.toast == Some(("Could not move".into(), true)));
            assert!(!ask(&board.window, |app, _| app.pins[0].is_wide()));
            assert!(board.calls.try_recv().is_err(), "Got It could dismiss another question");

            board.press(board.got_it());
            let (request, answer) = board.next();
            assert!(matches!(request, Request::PinAttention { why: None, .. }));
            assert!(ask(&board.window, |app, _| app.pins[0].attention.is_none()));
            answer.send(Err("Cannot dismiss")).unwrap();
            olo_kit::lint::until_drawn(&board.window, "the refused dismissal", |app, _| app.toast == Some(("Cannot dismiss".into(), true)));
            assert_eq!(ask(&board.window, |app, _| app.pins[0].attention.as_ref().unwrap().ask_id.clone()), "next");
        }

        #[test]
        fn refusal_restores_the_last_board_and_a_disconnect_does_not_lose_a_later_click() {
            let mut pin = plan();
            pin.person_folds.insert("zoe".into(), [(String::new(), false)].into());
            let board = Board::new(pin.clone(), vec![]);
            board.press(PinsMsg::Resolve("plan".into(), true));
            let (_, answer) = board.next();
            ask(&board.window, |app, cx| app.pins_came(app.pins.clone(), cx));
            answer.send(Err("Cannot resolve")).unwrap();
            olo_kit::lint::until_drawn(&board.window, "the refusal", |app, _| app.toast == Some(("Cannot resolve".into(), true)));
            assert_eq!(ask(&board.window, |app, _| app.pins[0].clone()), pin);
            board.press(fold(true));
            let (_, answer) = board.next();
            board.press(fold(false));
            board.press(fold(true));
            answer.send(Err(HUNG_UP)).unwrap();
            let (_, answer) = board.next();
            assert!(ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0]) && app.call_trouble.is_some()));
            answer.send(Err("Cannot fold")).unwrap();
            olo_kit::lint::until_drawn(&board.window, "the fold refusal", |app, _| app.toast == Some(("Cannot fold".into(), true)));
            assert_eq!(ask(&board.window, |app, _| app.pins[0].clone()), pin);
        }

        #[test]
        fn queued_changes_belong_only_to_the_pin_and_connection_that_asked() {
            let board = Board::new(plan(), vec![]);
            board.press(fold(false));
            let (_, held) = board.next();
            board.press(PinsMsg::Place("plan".into(), true));
            board.push(vec![], vec![]);
            let other = PinInfo { created_at: 4, ..plan() };
            board.push(vec![other.clone()], vec![]);
            assert_eq!(ask(&board.window, |app, _| app.pins[0].clone()), other);
            board.press(PinsMsg::FoldSection("plan".into(), "dates".into(), false));
            held.send(Err("The old pin is gone")).unwrap();
            let (request, old) = board.next();
            assert!(matches!(request, Request::PinFold { ids, .. } if ids == ["dates"]), "asked to move a replacement pin");
            ask(&board.window, |app, cx| {
                app.set_active_tree(Some("next".into()), cx);
                app.pins_came(vec![PinInfo { tree_id: "next".into(), ..plan() }], cx);
            });
            board.press(fold(false));
            let (request, other_project) = board.next();
            assert!(matches!(request, Request::PinFold { tree_id, .. } if tree_id == "next"));
            let conn = conn_to(&board._dir.join("d.sock"));
            ask(&board.window, move |app, cx| {
                app.conn = Some(conn);
                app.pins_came(vec![PinInfo { tree_id: "next".into(), ..plan() }], cx);
            });
            board.press(fold(false));
            let (_, newest) = board.next();
            old.send(Err("Previous project")).unwrap();
            other_project.send(Err("Previous connection")).unwrap();
            newest.send(Ok(ResponseData::Ok)).unwrap();
            board.press(PinsMsg::Place("plan".into(), true));
            let (_, _held) = board.next();
            assert_eq!(ask(&board.window, |app, _| (app.toast.clone(), app.pins_pane.folded(&app.pins[0]))), (None, false));
        }

        #[test]
        fn a_replacement_never_inherits_a_pending_edit_even_without_a_removal_push() {
            let board = Board::new(plan(), vec![]);
            board.press(fold(false));
            let (_, first) = board.next();
            board.press(PinsMsg::Place("plan".into(), true));
            let other = PinInfo { created_at: 9, ..plan() };
            board.push(vec![other.clone()], vec![]);
            assert_eq!(ask(&board.window, |app, _| app.pins[0].clone()), other);
            board.press(PinsMsg::Resolve("plan".into(), true));
            first.send(Ok(ResponseData::Ok)).unwrap();
            let (request, _held) = board.next();
            assert!(matches!(request, Request::PinResolve { .. }));
        }

        #[test]
        fn opening_a_pin_after_resolving_it_survives_the_resolution_push() {
            let mut pin = plan();
            pin.thread = Some(thread_of("plan", "Plan", &["Review complete"]).summary());
            let board = Board::new(pin.clone(), vec![]);
            board.press(PinsMsg::Resolve("plan".into(), true));
            let (_, first) = board.next();
            board.press(fold(false));
            assert!(ask(&board.window, |app, _| !app.pins[0].thread.as_ref().unwrap().is_open()));
            let resolved = olo_armada_proto::pin_board::PinResolved { by: "zoe".into(), at: 10 };
            pin.resolved = Some(resolved.clone());
            pin.thread.as_mut().unwrap().resolved = Some(resolved);
            board.push(vec![pin], vec![]);
            assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])));
            first.send(Ok(ResponseData::Ok)).unwrap();
            let (request, _held) = board.next();
            assert!(matches!(request, Request::PinFold { fold: Some(false), .. }));
        }

        #[test]
        fn a_combined_push_that_skips_the_echo_gets_one_fresh_read() {
            let board = Board::new(plan(), vec![]);
            board.press(fold(false));
            let (_, answer) = board.next();
            answer.send(Ok(ResponseData::Ok)).unwrap();
            board.press(PinsMsg::Place("plan".into(), true));
            let (_, _held) = board.next();
            board.push(vec![plan()], vec![]);
            assert!(!ask(&board.window, |app, _| app.pins_pane.folded(&app.pins[0])));
            let (request, answer) = board.next();
            assert!(matches!(request, Request::PinList { .. }));
            answer.send(Ok(ResponseData::Pins(vec![plan()]))).unwrap();
            olo_kit::lint::until_drawn(&board.window, "the other window folded the pin", |app, _| app.pins_pane.folded(&app.pins[0]));
            assert!(ask(&board.window, |app, _| app.pins[0].is_wide()));
        }

        #[test]
        fn a_fold_reaches_the_host_while_all_shared_workers_are_busy() {
            if olo_kit::lint::own_program("pins::tests::board_edits::a_fold_reaches_the_host_while_all_shared_workers_are_busy").is_some() {
                return;
            }
            let board = Board::new(plan(), vec![]);
            let (busy, began) = mpsc::channel();
            let mut releases = Vec::new();
            for _ in 0..std::thread::available_parallelism().map_or(4, usize::from).max(2) {
                let (release, held) = mpsc::channel::<()>();
                releases.push(release);
                let busy = busy.clone();
                olo_interface::pool::run(move || {
                    busy.send(()).unwrap();
                    let _ = held.recv_timeout(WAIT);
                })
                .detach();
                began.recv_timeout(WAIT).expect("a worker took the job");
            }
            board.press(fold(false));
            let (request, answer) = board.next();
            assert!(matches!(request, Request::PinFold { .. }));
            answer.send(Ok(ResponseData::Ok)).unwrap();
            board.press(PinsMsg::Place("plan".into(), true));
            let (request, _answer) = board.next();
            assert!(matches!(request, Request::PinPlace { .. }));
            drop(releases);
        }
    }

    /// The board as a person sees it: the pins in no band first, each band under its
    /// heading, Resolved last and folded; a pin's thread said at its foot, counting only
    /// others' comments as new; a pin's latch and a band's fold the person's own, which the
    /// host keeps for them alone. Faults caught: a band's pin drawn outside it, a resolved
    /// pin among the working ones, the person's own comment counted as news to them, a fold
    /// sent for everyone (no `mine`), a band's fold never sent, every resolved pin opened by
    /// Expand All Pins.
    #[test]
    fn the_board_puts_pins_in_bands_and_each_fold_is_the_persons_own() {
        use olo_armada_proto::pin_board::{PinBand, PinResolved, PinThread, PinThreadEntry};
        let dir = host_dir("pin-board");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let text = |t: &str| serde_json::json!({ "type": "text", "text": t });
        let mut pins = vec![
            pin("plan", "Plan", false, text("In no band"), Value::Null, 1),
            pin("standup", "Standup", false, text("This week's"), Value::Null, 2),
            pin("burn", "Burn-down", false, text("A report"), Value::Null, 3),
            pin("old", "Old", false, text("Done long ago"), Value::Null, 4),
        ];
        pins[0].thread = Some(PinThread {
            comments: vec![PinThreadEntry { id: 1, by: "b-x".into(), agent: true, deleted: false }, PinThreadEntry { id: 2, by: "zoe".into(), agent: false, deleted: false }],
            resolved: None,
            seen: Default::default(),
        });
        pins[2].thread = Some(PinThread { comments: vec![PinThreadEntry { id: 3, by: "zoe".into(), agent: false, deleted: false }], ..Default::default() });
        (pins[1].band, pins[2].band, pins[3].band) = (Some("This Week".into()), Some("Reports".into()), Some("This Week".into()));
        pins[3].resolved = Some(PinResolved { by: "zoe".into(), at: 1_000 });
        let bands = vec![PinBand { name: "This Week".into(), folded: false, folded_by: Default::default() }, PinBand { name: "Reports".into(), folded: false, folded_by: Default::default() }];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins.clone(), bands.clone(), conn));
        let nodes = until_nodes(&window, "the board", |nodes| !named(nodes, "Group", "Burn-down").is_empty());
        let y = |role: &str, name: &str| named(&nodes, role, name).first().unwrap_or_else(|| panic!("{role} {name} is drawn")).y;
        assert!(y("Group", "Plan") < y("DisclosureTriangle", "This Week"), "a pin in no band below the first band");
        assert!(y("DisclosureTriangle", "This Week") < y("Group", "Standup") && y("Group", "Standup") < y("DisclosureTriangle", "Reports"), "Standup outside its band");
        assert!(y("DisclosureTriangle", "Reports") < y("Group", "Burn-down") && y("Group", "Burn-down") < y("DisclosureTriangle", "Resolved"), "Resolved not last");
        for (band, first) in [("This Week", "Standup"), ("Reports", "Burn-down")] {
            let heading = named(&nodes, "DisclosureTriangle", band)[0];
            let gap = y("Group", first) - (heading.y + heading.height);
            assert!(gap >= m::TIGHT, "only {gap} points between {band} and its first pin, {first}");
        }
        assert_eq!(named(&nodes, "DisclosureTriangle", "Resolved")[0].checked, Some(false), "Resolved starts open");
        assert!(!says(&nodes, "Done long ago"), "a resolved pin drawn open");
        assert!(!named(&nodes, "Button", "2 comments, 1 new").is_empty(), "the thread said at Plan's foot");
        // (A pin's latch, then a band's: each a fold of the person's own.)
        let press = |name: &'static str| {
            let nodes = until_nodes(&window, name, |nodes| !named(nodes, "DisclosureTriangle", name).is_empty());
            click_node(&window, named(&nodes, "DisclosureTriangle", name)[0]);
        };
        press("Standup");
        until_nodes(&window, "Standup folded in the window at once", |nodes| !says(nodes, "This week's"));
        assert_eq!(next_fold(&asked), (vec!["standup".to_owned()], Some(true), Vec::new(), true, Vec::new()));
        press("Reports");
        assert_eq!(next_fold(&asked), (Vec::new(), Some(true), Vec::new(), true, vec!["Reports".to_owned()]));
        let nodes = until_nodes(&window, "Reports folded", |nodes| named(nodes, "Group", "Burn-down").is_empty());
        assert!(nodes.iter().any(|n| n.role == "Status" && n.name.as_deref() == Some("1 pin")), "a folded band says what it holds");
        // (Expand All Pins opens the working pins; a resolved one stays its line, and alone
        // leaves the item nothing to do. Burn-down, changed in a folded band, isn't seen by it.)
        ask(&window, |app, cx| app.pins_new(vec![unseen("burn", false, 9).1], cx));
        let expands = || ask(&window, |app, cx| app.menus(cx).iter().find_map(|m| m.find_action("pins.open-all").map(|a| a.enabled)));
        assert_eq!(expands(), Some(true), "Standup is folded");
        ask(&window, |app, cx| app.command("pins.open-all", cx));
        assert_eq!(next_fold(&asked), (["plan", "standup", "burn"].map(str::to_owned).to_vec(), Some(false), Vec::new(), true, Vec::new()));
        until_nodes(&window, "Standup open", |nodes| says(nodes, "This week's"));
        assert_eq!(ask(&window, |app, _| app.pins_changed()), 1, "a pin nobody has seen lost its dot");
        assert_eq!(expands(), Some(false), "only a resolved pin is folded");
        press("Reports");
        until_nodes(&window, "Reports open", |nodes| !named(nodes, "Group", "Burn-down").is_empty());
        press("Resolved");
        until_nodes(&window, "Resolved open", |nodes| !named(nodes, "Group", "Old").is_empty());
        ask(&window, |app, cx| app.command("pins.fold-all", cx));
        ask(&window, |_, cx| cx.set_headless_scale(2.0));
        olo_kit::lint::until_drawn(&window, "the folded pins at 2×", |_, cx| cx.scale_factor() == 2.0);
        let nodes = until_nodes(&window, "the folded pins", |nodes| {
            ["Old", "Standup", "Burn-down", "Plan"].iter().all(|name| named(nodes, "DisclosureTriangle", name).first().is_some_and(|n| n.checked == Some(false)))
        });
        let band = named(&nodes, "DisclosureTriangle", "Resolved")[0];
        assert!(named(&nodes, "Group", "Old")[0].y - (band.y + band.height) >= m::TIGHT);
        // The resolver, age and comment count all sit on the title's baseline.
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
        let align = ["Old", "Standup", "Burn-down", "Plan"].map(|name| {
            let row = named(&nodes, "Group", name)[0];
            let on_row = || lines.iter().filter(|t| t.baseline > row.y && t.baseline < row.y + row.height && t.left >= row.x && t.left < row.x + row.width);
            let title = on_row().find(|t| t.label == name).unwrap_or_else(|| panic!("missing {name}"));
            let detail = on_row().find(|t| t.left > row.x + row.width / 2.0).unwrap_or_else(|| panic!("missing the detail beside {name}"));
            ((title.baseline - detail.baseline) * 2.0).round() as i32
        });
        assert_eq!(align, [0; 4], "title offsets for the resolver, age, read and unread comment counts");
        // At 1.25× the heading shortened “1 pin” to “1 p…” even with space beside it.
        ask(&window, |_, cx| {
            cx.resize_window(olo_kit::size(px(407.0), px(753.0)));
            cx.set_headless_scale(1.25);
        });
        olo_kit::lint::until_drawn(&window, "the narrow board at 1.25×", |_, cx| cx.scale_factor() == 1.25 && !cx.resize_pending());
        let nodes = olo_kit::lint::nodes(&window);
        let band = named(&nodes, "DisclosureTriangle", "Resolved")[0];
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
        let heading: Vec<_> = lines.iter().filter(|t| t.baseline > band.y && t.baseline < band.y + band.height).map(|t| t.label.as_str()).collect();
        assert!(heading.contains(&"1 pin"), "the Resolved heading shows {heading:?}");
        window.close();
    }

    #[test]
    fn restoring_an_older_comment_draft_needs_the_same_pin_in_saved_history() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-draft-upgrade");
        let socket = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&socket, Vec::new(), 0, |_| threads_said(1, Vec::new()));
        let open = |state: crate::SavedWindowState, made: i64| {
            let conn = conn_to(&socket);
            let host: crate::config::HostEntry = serde_json::from_value(serde_json::json!({"id":"box", "label":"Box", "address":"local", "socket_path":socket})).unwrap();
            let window = olo_kit::open_window(WindowOptions::new("Armada", 1280., 800.), move |cx| {
                let mut app = board_host_as_left(cx, Some(state), Vec::new(), Vec::new(), conn);
                app.config.active_host_id = Some(host.id.clone());
                app.config.hosts = vec![host.clone()];
                app.connected_host_id = Some(host.id.clone());
                app.connected_host = Some(host);
                let plan = PinInfo { created_at: made, ..pin("plan", "Plan", false, text_block("Friday"), Value::Null, made) };
                app.pins_came(vec![plan], cx);
                app.show_comments(Some("plan".into()), true, cx);
                app
            });
            let read = ask(&window, |app, cx| {
                let text = app.comment_fields().next().unwrap().read(cx).text().to_owned();
                app.navigation.mark_pin(app.pins.first());
                app.note_place(cx, false);
                let saved: crate::SavedWindowState = serde_json::from_str(&app.save_state(cx).unwrap()).unwrap();
                (text, saved)
            });
            window.close();
            read
        };
        let key = "box\nlocal\0t\0plan";
        let draft = " Original words\n ";
        let mut old = crate::SavedWindowState {
            pins_comments: serde_json::from_value(serde_json::json!({"drafts":{(key):draft}})).unwrap(),
            ..Default::default()
        };
        let (unknown, kept) = open(old.clone(), 1);
        assert_eq!(unknown, "", "a name alone cannot identify an older pin");
        assert_eq!(serde_json::to_value(&kept.pins_comments).unwrap()["drafts"][key], draft);
        assert!(kept.navigation.is_some());
        old.navigation = kept.navigation.clone();
        assert_eq!(open(kept, 1).0, "", "a later visit cannot claim an earlier draft");
        let (same, current) = open(old.clone(), 1);
        assert_eq!(same, draft);
        assert_eq!(open(current, 1).0, draft);
        let (replacement, kept) = open(old, 2);
        assert_eq!(replacement, "");
        assert!(serde_json::to_value(kept.pins_comments).unwrap()["drafts"].as_object().unwrap().values().any(|text| text == draft));
        assert!(!asked.try_iter().any(|request| matches!(request, Request::PinComment { .. })));
    }

    #[test]
    fn a_reconnecting_board_waits_for_its_pin_list_before_sending_changes() {
        use crate::projects::test_host::calls_of;
        use olo_armada_proto::pin_board::PinCommentAsk;

        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-confirmed");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, |req| match req {
            Request::PinComments { .. } | Request::PinComment { .. } => threads_said(1, Vec::new()),
            _ => None,
        });
        let mut plan = pin("plan", "Plan", false, text_block("Friday"), Value::Null, 1);
        plan.attention = Some(olo_armada_proto::PinAttention { why: "Check the dates".into(), by: "sam".into(), since: 1, ask_id: "first".into() });
        let (old, conn) = (plan.clone(), conn_to(&sock));
        let window = olo_kit::open_window(WindowOptions::new("Armada", 1280., 800.), move |cx| board_host(cx, vec![old], Vec::new(), conn));
        ask(&window, |app, cx| {
            app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), true)), cx);
            let field = app.comment_fields().next().unwrap();
            field.update(cx, |field, cx| field.set_text("Friday?", cx));
        });
        let again = conn_to(&sock);
        let before = calls_of(&window, move |app, cx| {
            app.conn = Some(again);
            app.comments_reconnected();
            app.pins_replaced(app.pins.clone(), cx);
            let got = PinsMsg::GotIt(app.pins_pane.of(&app.pins[0]), "first".into());
            let remove = app.pin_menu("plan").find_action("remove").unwrap().enabled;
            app.message(Msg::Pins(got), cx);
            app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Send)), cx);
            app.message(Msg::Pins(PinsMsg::Remove("plan".into())), cx);
            (remove, app.pins[0].attention.is_some())
        });
        let sent = asked.try_iter().any(|request| matches!(request, Request::PinRemove { .. } | Request::PinAttention { .. } | Request::PinComment { ask: PinCommentAsk::Add { .. }, .. }));
        assert_eq!((before, sent), ((false, true), false), "a remembered name could refer to a different pin after reconnect");
        calls_of(&window, move |app, cx| {
            app.pins_came(vec![plan], cx);
            assert!(app.pin_menu("plan").find_action("remove").unwrap().enabled);
            app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Send)), cx);
        });
        let comments: Vec<_> = asked.try_iter().filter_map(|req| match req {
            Request::PinComment { ask: PinCommentAsk::Add { text }, .. } => Some(text),
            _ => None,
        }).collect();
        assert_eq!(comments, ["Friday?"]);
        window.close();
    }

    /// A comment on a pin as a person writes it: Comment… opens the Comments pane at the
    /// pin's card, its text view focused and Comment off until something is written; ⌘Return
    /// sends it to the host as an Add; the thread the host answers shows it, with one line
    /// under it for each state its receipts are in, which agents read with its words. Faults
    /// caught: Comment… with nothing to write in, an empty comment sent, ⌘Return doing
    /// nothing (it comes to Armada with a Shift), a comment sent as anything but an Add, its
    /// words left in the text view to be sent twice, receipts said one agent a line or not at
    /// all, a key in the pin's menu that does nothing. Then the next is sent with the button, and the thread resolved, each pressed as a
    /// hand does it, held while the window draws the text view without the keyboard. Fault:
    /// the first press on Comment, on Save and on Resolve did nothing, as the foot was laid
    /// out anew under it.
    #[test]
    fn a_comment_is_sent_and_says_where_it_went() {
        use olo_armada_proto::pin_board::{LEFT, PinComment, PinCommentAsk, PinReceipt, PinThreadFull, ReceiptState, TAKES_NO_WORDS};
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let receipt = |to: &str, state, at| PinReceipt { to: to.into(), state, at, why: None };
            let comment = PinComment {
                id: 1,
                by: "zoe".into(),
                role: "person".into(),
                at: 1_000,
                text: "Ship it on Friday?".into(),
                edited: None,
                deleted: None,
                rev: None,
                receipts: vec![receipt("b-x", ReceiptState::Delivered, Some(1_000)), receipt("lead", ReceiptState::Delivered, Some(1_000)), receipt("b-y", ReceiptState::Kept, None)],
            };
            let lost = |to: &str, why: &str| PinReceipt { to: to.into(), state: ReceiptState::NotDelivered, at: None, why: Some(why.into()) };
            let kept = |to: &str| receipt(to, ReceiptState::Kept, None);
            let second = PinComment { id: 2, text: "Or on Monday?".into(), receipts: vec![lost("b-w", LEFT), lost("b-z", TAKES_NO_WORDS), lost("b-v", LEFT), kept("b-1"), kept("b-2"), kept("b-3")], ..comment.clone() };
            match request {
                Request::PinComments { .. } => threads_said(0, Vec::new()),
                Request::PinComment { ask: PinCommentAsk::Add { .. }, .. } => {
                    threads_said(0, vec![PinThreadFull { pin: "plan".into(), title: "Plan".into(), comments: vec![comment, second], resolved: None, seen: Default::default() }])
                }
                _ => None,
            }
        }
        // (Its keys are Armada's, and the process's: in one of its own.)
        if !crate::projects::test_host::alone_in("en", "pins::tests::a_comment_is_sent_and_says_where_it_went") {
            return;
        }
        olo_kit_base::keys::set_app_id(crate::APP_ID);
        let dir = host_dir("pin-comment");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let plan = pin("plan", "Plan", false, serde_json::json!({ "type": "text", "text": "Friday" }), Value::Null, 1);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, vec![plan.clone()], Vec::new(), conn));
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Plan").is_empty());
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), true)), cx));
        let nodes = until_nodes(&window, "the card to write in", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Write a comment") && n.focused));
        assert!(!named(&nodes, "Button", "Comment")[0].enabled, "Comment on with nothing written");
        // (Typed, as a person types: into the field that has the keyboard.)
        ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("Ship it on Friday?".into())));
        until_nodes(&window, "Comment on", |nodes| named(nodes, "Button", "Comment").first().is_some_and(|b| b.enabled));
        // (⌘Return, as app_server sends it to Armada: with a Shift.)
        ask(&window, |_, cx| cx.headless_command_key("ctrl-shift-enter")).recv_timeout(WAIT).unwrap();
        let sent = || loop {
            match asked.recv_timeout(WAIT).expect("the comment is sent") {
                Request::PinComment { ask: PinCommentAsk::Read { .. }, .. } => continue,
                Request::PinComment { name, ask, .. } => break (name, ask),
                _ => continue,
            }
        };
        assert_eq!(sent(), ("plan".to_owned(), PinCommentAsk::Add { text: "Ship it on Friday?".into() }));
        let nodes = until_nodes(&window, "the thread", |nodes| !named(nodes, "Label", "Ship it on Friday?").is_empty());
        let words = named(&nodes, "Label", "Ship it on Friday?")[0];
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
        let author = lines.iter().find(|t| t.label == "zoe" && (t.left - words.x).abs() < 1.0 && t.baseline < words.y).expect("the author above the comment");
        let gap = words.y - author.baseline;
        assert!(gap >= m::TIGHT - 0.5, "only {gap} points between the author and the comment");
        let menu = named(&nodes, "Button", "Comment Menu").into_iter().find(|n| n.y < author.baseline && n.y + n.height > author.baseline).expect("the comment menu beside the time");
        let time = lines.iter().filter(|t| t.baseline == author.baseline && t.left > author.left).max_by(|a, b| a.left.total_cmp(&b.left)).expect("the time");
        let (beside, below) = (menu.x - time.rect.right(), words.y - (menu.y + menu.height));
        assert!(beside >= m::TIGHT - 0.5 && below >= m::TIGHT - 0.5, "the menu leaves {beside} points beside the time and {below} above the comment");
        let said = words.value.clone().unwrap_or_default();
        assert!(said.starts_with("zoe, person, ") && said.contains("Kept for b-y until it runs again") && said.contains("Delivered to b-x and lead"), "{said}");
        // (The reasons are the daemon's codes: the first build showed them as they are.)
        let said = named(&nodes, "Label", "Or on Monday?")[0].value.clone().unwrap_or_default();
        assert!(said.contains("Not delivered: b-w and b-v have left the project") && said.contains("Not delivered: b-z is a command and takes no messages"), "{said}");
        assert!(said.contains("Kept for b-1, b-2 and b-3 until they run again"), "{said}");
        // (The pin's own menu, as it pops up, says the keys that work: those the menu bar
        // has for each.)
        let (own, bar) = ask(&window, |app, cx| {
            let (own, mut bar) = ([app.pin_menu("plan")], app.menus(cx));
            olo_kit::menu::resolve(&mut bar, true);
            let keys = |menus: &[Menu], commands: [&str; 3]| commands.map(|c| menus.iter().find_map(|m| m.find_action(c)).and_then(|a| a.keys.as_ref().map(ToString::to_string)));
            (keys(&own, ["comment", "fold", "wide"]), keys(&bar, ["pins.comment", "pins.fold", "pins.width"]))
        });
        assert!(own == bar && own.iter().all(Option::is_some), "the pin's menu says {own:?}, the menu bar {bar:?}");
        assert_eq!(ask(&window, |app, cx| written_in(app, cx)), "", "sent, and still to send");
        // (In the text view, empty again and still with the keyboard.)
        let writing = |nodes: &[UiNode]| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Write a comment") && n.focused);
        let hold = |name: &str| {
            let nodes = until_nodes(&window, name, |nodes| writing(nodes) && !named(nodes, "Button", "Cancel").is_empty() && named(nodes, "Button", name).first().is_some_and(|b| b.enabled));
            let b = named(&nodes, "Button", name)[0];
            let at = point(px(b.x + b.width / 2.0), px(b.y + b.height / 2.0));
            ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(WAIT).unwrap();
            let pressed = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
            assert!(writing(&pressed), "pressing {name} took the keyboard from the comment");
            let held = named(&pressed, "Button", name)[0];
            assert_eq!((held.x, held.y, held.width, held.height), (b.x, b.y, b.width, b.height), "{name} moved under the pointer");
            ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(WAIT).unwrap();
        };
        ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("With the notes".into())));
        hold("Comment");
        assert_eq!(sent().1, PinCommentAsk::Add { text: "With the notes".into() });
        olo_kit::lint::until_drawn(&window, "the host to take the second comment", |app, cx| written_in(app, cx).is_empty());
        let nodes = olo_kit::lint::nodes(&window);
        assert!(writing(&nodes), "the editor should be ready for another comment");
        let click_field = |nodes: &[UiNode], name: &str| {
            let field = named(nodes, "TextInput", name)[0];
            let at = point(px(field.x + field.width / 2.0), px(field.y + field.height / 2.0));
            ask(&window, move |_, cx| cx.headless_click(at)).recv_timeout(WAIT).unwrap();
            olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes)
        };
        let nodes = click_field(&nodes, "Message");
        assert!(named(&nodes, "TextInput", "Message")[0].focused);
        assert!(named(&nodes, "Button", "Comment").is_empty(), "the empty comment should fit on one line again");
        assert!(writing(&click_field(&nodes, "Write a comment")));
        hold("Resolve");
        assert_eq!(sent().1, PinCommentAsk::Resolve);
        window.close();
    }

    /// New comments are counted in open threads only, and Resolved holds resolved threads
    /// only: a pin whose thread is resolved with two comments the person hasn't read, and a
    /// resolved pin somebody commented on since. Faults caught: a card under Resolved with
    /// more new comments than the button counts, one the button counts under a heading that
    /// is folded, a resolved thread that never says which of its comments are unread, or is
    /// never marked read once it was opened.
    #[test]
    fn new_comments_are_counted_in_open_threads_and_resolved_holds_only_resolved_ones() {
        use olo_armada_proto::pin_board::{PinComment, PinCommentAsk, PinResolved, PinThreadFull};
        fn thread(pin: &str, title: &str, ids: &[u64], resolved: bool) -> PinThreadFull {
            let comment =
                |id: &u64| PinComment { id: *id, by: "b-x".into(), role: "agent".into(), at: 1_000, text: format!("{title} {id}"), edited: None, deleted: None, rev: None, receipts: Vec::new() };
            PinThreadFull {
                pin: pin.into(),
                title: title.into(),
                comments: ids.iter().map(comment).collect(),
                resolved: resolved.then(|| PinResolved { by: "ana".into(), at: 2_000 }),
                seen: Default::default(),
            }
        }
        fn threads() -> [PinThreadFull; 2] {
            [thread("plan", "Plan", &[1, 2], true), thread("old", "Old", &[3], false)]
        }
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            if matches!(request, Request::PinComments { .. } | Request::PinComment { .. }) { threads_said(0, threads().into()) } else { None }
        }
        let dir = host_dir("pin-resolved-threads");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let mut pins = vec![pin("plan", "Plan", false, text_block("Friday"), Value::Null, 1), pin("old", "Old", false, text_block("Done"), Value::Null, 2)];
        for (pin, thread) in pins.iter_mut().zip(threads()) {
            pin.thread = Some(thread.summary());
        }
        pins[1].resolved = Some(PinResolved { by: "ana".into(), at: 1_000 });
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins.clone(), Vec::new(), conn));
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Plan").is_empty());
        let show = |name: Option<&'static str>| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(name.map(Into::into), false)), cx));
        // (The pane is the right of the window: the board has a Resolved of its own.)
        let in_pane = |nodes: &[UiNode], role: &str, name: &str| nodes.iter().find(|n| n.x > 900.0 && n.role == role && n.name.as_deref() == Some(name)).cloned();
        let holds = |nodes: &[UiNode], name: &str| in_pane(nodes, "Group", name).and_then(|n| n.value);
        let heading = |nodes: &[UiNode]| in_pane(nodes, "DisclosureTriangle", "Resolved").and_then(|n| n.checked);
        show(None);
        let nodes = until_nodes(&window, "Old's card, its thread open", |nodes| holds(nodes, "Old").as_deref() == Some("1 comment, 1 new"));
        assert_eq!(named(&nodes, "Button", "Comments")[0].value.as_deref(), Some("1"), "the button counts open threads");
        assert_eq!((heading(&nodes), holds(&nodes, "Plan")), (Some(false), None), "Plan's thread is under Resolved, folded");
        show(Some("old"));
        let nodes = until_nodes(&window, "Old's card opened", |nodes| in_pane(nodes, "Button", "Resolve").is_some());
        assert_eq!(heading(&nodes), Some(false), "Resolved opened for a thread that isn't in it");
        show(Some("plan"));
        let unread = |nodes: &[UiNode], words: &str| in_pane(nodes, "Label", words).and_then(|n| n.value).is_some_and(|said| said.contains("New since you last looked"));
        let nodes = until_nodes(&window, "Plan's thread opened under Resolved", |nodes| unread(nodes, "Plan 1") && unread(nodes, "Plan 2"));
        assert_eq!(heading(&nodes), Some(true));
        show(Some("old"));
        until_nodes(&window, "Plan's card closed, its size and nothing new", |nodes| holds(nodes, "Plan").as_deref() == Some("2 comments"));
        loop {
            match asked.recv_timeout(WAIT).expect("Plan's resolved thread is read as its card is left") {
                Request::PinComment { name, ask: PinCommentAsk::Read { .. }, .. } if name == "plan" => break,
                _ => continue,
            }
        }
        window.close();
    }

    /// What is in the open card's text view.
    fn written_in(app: &ArmadaApp, cx: &mut Cx<ArmadaApp>) -> String {
        app.comment_fields().next().expect("a text view to write in").read(cx).text().to_owned()
    }

    /// Words written on a card and not sent are the person's till they send them or press
    /// Cancel: left for another card, whose own words the answer about the first leaves
    /// alone, and with the window put away and back, each card has its own again. Faults
    /// caught: a draft lost as another card opens, as a thread is read, or as the window
    /// reloads after an upgrade; one card's words shown on another's.
    #[test]
    fn what_is_written_on_a_card_stays_with_it_till_it_is_sent() {
        use olo_armada_proto::pin_board::{PinComment, PinCommentAsk, PinThread, PinThreadEntry, PinThreadFull};
        fn thread(seen: &[(&str, u64)]) -> PinThreadFull {
            let comment = PinComment { id: 5, by: "b-x".into(), role: "builder".into(), at: 1_000, text: "Friday or Monday?".into(), edited: None, deleted: None, rev: None, receipts: Vec::new() };
            PinThreadFull { pin: "plan".into(), title: "Plan".into(), comments: vec![comment], resolved: None, seen: seen.iter().map(|(who, id)| ((*who).to_owned(), *id)).collect() }
        }
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => threads_said(0, vec![thread(&[])]),
                Request::PinComment { ask: PinCommentAsk::Read { .. }, .. } => threads_said(0, vec![thread(&[("zoe", 5)])]),
                _ => None,
            }
        }
        let dir = host_dir("pin-draft");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let text = |t: &str| serde_json::json!({ "type": "text", "text": t });
        let mut pins = vec![pin("plan", "Plan", false, text("Friday"), Value::Null, 1), pin("notes", "Notes", false, text("Monday"), Value::Null, 2)];
        pins[0].thread = Some(PinThread { comments: vec![PinThreadEntry { id: 5, by: "b-x".into(), agent: true, deleted: false }], resolved: None, seen: Default::default() });
        let open = |left: Option<crate::SavedWindowState>| {
            let (pins, conn) = (pins.clone(), conn_to(&sock));
            olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host_as_left(cx, left, pins, Vec::new(), conn))
        };
        let write_on = |window: &WindowHandle<ArmadaApp>, pin: &'static str, words: &'static str| {
            ask(window, move |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some(pin.into()), true)), cx));
            until_nodes(window, "the card to write in", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Write a comment") && n.focused));
            ask(window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
        };
        let window = open(None);
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Notes").is_empty());
        write_on(&window, "plan", "Not before");
        write_on(&window, "notes", "Ask b-x");
        // (Plan's card left with a comment new to the person: read, and the host's answer
        // about it here.)
        loop {
            match asked.recv_timeout(WAIT).expect("Plan's thread is read as its card is left") {
                Request::PinComment { name, ask: PinCommentAsk::Read { .. }, .. } if name == "plan" => break,
                _ => continue,
            }
        }
        until_nodes(&window, "the answer", |_| ask(&window, |app, _| app.pins_pane.comments.threads.get("plan").is_some_and(|t| !t.seen.is_empty())));
        assert_eq!(ask(&window, |app, cx| written_in(app, cx)), "Ask b-x", "the answer about Plan took Notes' words");
        let saved = ask(&window, |app, cx| app.save_state(cx)).expect("the window's state");
        window.close();

        let window = open(Some(serde_json::from_str(&saved).unwrap()));
        until_nodes(&window, "Notes' card as it was left", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Write a comment")));
        assert_eq!(ask(&window, |app, cx| written_in(app, cx)), "Ask b-x");
        write_on(&window, "plan", " Friday");
        assert_eq!(ask(&window, |app, cx| written_in(app, cx)), "Not before Friday", "Plan's words after Notes', and a reload");
        window.close();
    }

    /// A comment being edited as the window reloads is there to go on with, whatever its host
    /// says of other pins before it has given the whole list; and a list that failed is asked
    /// for again as the person opens Comments, not by itself, nor as they close it. Faults
    /// caught: the words of an edit lost to another pin's new comment; Comments, opened again
    /// after a reconnection whose list failed, showing the threads of before it till the app is
    /// opened again; a host that fails asked at every drawing, or for a pane that is closed.
    #[test]
    fn an_edit_outlasts_a_reload_and_a_list_that_failed_is_asked_for_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LISTS: AtomicUsize = AtomicUsize::new(0);
        static SECOND: Gate = Gate::new();
        fn mine(comments: &[&str]) -> olo_armada_proto::pin_board::PinThreadFull {
            let mut thread = thread_of("plan", "Plan", comments);
            thread.comments.iter_mut().for_each(|c| (c.by, c.role) = ("zoe".into(), "person".into()));
            thread
        }
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let Request::PinComments { .. } = request else { return None };
            match LISTS.fetch_add(1, Ordering::SeqCst) {
                0 => threads_said(1, vec![mine(&["Ship on Friday"])]),
                1 => {
                    SECOND.wait();
                    threads_said(5, vec![mine(&["Ship on Friday"])])
                }
                2 => Some(Err("the disk is full")),
                _ => threads_said(9, vec![mine(&["Ship on Friday", "Or Monday"])]),
            }
        }
        let dir = host_dir("pin-edit-kept");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let pins = vec![pin("plan", "Plan", false, text_block("Friday"), Value::Null, 1), pin("notes", "Notes", false, text_block("Monday"), Value::Null, 2)];
        let open = |left: Option<crate::SavedWindowState>| {
            let (pins, conn) = (pins.clone(), conn_to(&sock));
            olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host_as_left(cx, left, pins, Vec::new(), conn))
        };
        let window = open(None);
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Plan").is_empty());
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), false)), cx));
        until_nodes(&window, "the comment", |nodes| says(nodes, "Ship on Friday"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Edit(1))), cx));
        until_nodes(&window, "the comment to edit", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Edit Comment") && n.focused));
        ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("at noon".into())));
        let left = |window: &WindowHandle<ArmadaApp>| ask(window, |app, cx| app.save_state(cx)).expect("the window's state");
        let saved = left(&window);
        assert!(saved.contains("at noon"), "{saved}");
        window.close();

        let window = open(Some(serde_json::from_str(&saved).unwrap()));
        until_nodes(&window, "the threads asked for", |_| LISTS.load(Ordering::SeqCst) == 2);
        let mut noted = thread_of("notes", "Notes", &["Noted"]);
        noted.comments[0].id = 7;
        ask(&window, move |app, cx| app.thread_came("t", "notes", Some(noted), 3, cx));
        assert!(left(&window).contains("at noon"), "another pin's comment took the edit");
        SECOND.open();
        until_nodes(&window, "the list, and the edit on its comment", |nodes| !says(nodes, "Noted") && nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Edit Comment")));
        assert!(left(&window).contains("at noon"), "the whole list took the edit of a comment it has");

        ask(&window, |app, cx| {
            app.pins_pane.link += 1;
            app.comments_reconnected();
            cx.invalidate();
        });
        until_nodes(&window, "the list refused", |nodes| says(nodes, "the disk is full"));
        for _ in 0..3 {
            ask(&window, |_, cx| cx.invalidate());
            until_nodes(&window, "drawn again", |nodes| says(nodes, "Plan"));
        }
        assert_eq!(LISTS.load(Ordering::SeqCst), 3, "asked again with nobody asking");
        let asked = |window: &WindowHandle<ArmadaApp>| ask(window, |app, _| app.pins_pane.comments.lists_asked());
        let before = asked(&window);
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(None, false)), cx));
        assert_eq!(asked(&window), before, "asked for as the pane is closed");
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(None, false)), cx));
        until_nodes(&window, "Comments opened again", |_| LISTS.load(Ordering::SeqCst) == 4);
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), false)), cx));
        until_nodes(&window, "what came meanwhile", |nodes| says(nodes, "Or Monday"));
        window.close();
    }

    /// Two comments of a card edited at once, each in a text view of its own: one with nothing
    /// changed in it gives way to the next, the words of the others stay till each is saved or
    /// cancelled, over another project shown meanwhile, and a save heard there ends its own.
    /// Faults caught: the words of an edit lost as Edit is pressed on another comment, or as
    /// another project is shown; Save sending the other's; the keyboard taken by words that
    /// came back; an edit saved while another project was in front there to save again.
    #[test]
    fn two_comments_are_edited_at_once_and_each_keeps_its_words() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static SAVED: Gate = Gate::new();
        static SENT: std::sync::Mutex<Option<(u64, String)>> = std::sync::Mutex::new(None);
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let thread = || {
                let second = SENT.lock().unwrap().clone().map_or_else(|| "Or Monday".to_owned(), |(_, words)| words);
                let mut thread = thread_of("plan", "Plan", &["Ship on Friday", &second]);
                thread.comments.iter_mut().for_each(|c| (c.by, c.role) = ("zoe".into(), "person".into()));
                vec![thread]
            };
            match request {
                Request::PinComments { tree_id, .. } => threads_said(1, if tree_id == "t" { thread() } else { Vec::new() }),
                Request::PinComment { ask: PinCommentAsk::Edit { id, text, .. }, .. } => {
                    *SENT.lock().unwrap() = Some((*id, text.clone()));
                    SAVED.wait();
                    threads_said(2, thread())
                }
                _ => None,
            }
        }
        let dir = host_dir("pin-two-edits");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let pins = vec![pin("plan", "Plan", false, text_block("Friday"), Value::Null, 1)];
        let first = pins.clone();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, first, Vec::new(), conn));
        let edited = |nodes: &[UiNode]| nodes.iter().filter(|n| n.role == "TextInput" && n.name.as_deref() == Some("Edit Comment")).map(|n| n.focused).collect::<Vec<_>>();
        // (After the card's own text view, by their comments.)
        let words = || ask(&window, |app, cx| app.comment_fields().skip(1).map(|f| f.read(cx).text().to_owned()).collect::<Vec<_>>());
        let edit = |id: u64| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Edit(id))), cx));
        let typed = |words: &'static str| ask(&window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
        let card = || ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), false)), cx));
        let show = |tree: &'static str| {
            let pins = if tree == "t" { pins.clone() } else { Vec::new() };
            ask(&window, move |app, cx| {
                app.set_active_tree(Some(tree.into()), cx);
                app.pins_came(pins, cx);
                cx.invalidate();
            });
            until_nodes(&window, "the project's pins, no card open", |nodes| named(nodes, "Group", "Plan").is_empty() == (tree != "t") && edited(nodes).is_empty());
        };
        let kept = |words: &str| ask(&window, |app, cx| app.save_state(cx)).expect("the window's state").contains(words);
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Plan").is_empty());
        card();
        until_nodes(&window, "the comments", |nodes| says(nodes, "Ship on Friday") && says(nodes, "Or Monday"));
        edit(1);
        until_nodes(&window, "the first to edit", |nodes| edited(nodes) == [true] && !says(nodes, "Ship on Friday"));
        edit(2);
        until_nodes(&window, "the second to edit, in its place", |nodes| edited(nodes) == [true] && says(nodes, "Ship on Friday"));
        edit(1);
        until_nodes(&window, "the first again", |nodes| edited(nodes) == [true] && says(nodes, "Or Monday"));
        typed(" zebra");
        edit(2);
        until_nodes(&window, "both, the keyboard in the second", |nodes| edited(nodes) == [false, true]);
        typed(" yak");
        let both = words();
        assert!(both.len() == 2 && both[0].contains("zebra") && both[1].contains("yak"), "{both:?}");
        edit(1);
        until_nodes(&window, "the keyboard in the first", |nodes| edited(nodes) == [true, false]);
        assert_eq!(words(), both, "Edit on a comment being edited changed its words");

        show("other");
        show("t");
        card();
        until_nodes(&window, "both again, the keyboard in neither", |nodes| edited(nodes) == [false, false]);
        assert_eq!(words(), both);
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::SaveEdit(2))), cx));
        until_nodes(&window, "the second sent to be saved", |_| SENT.lock().unwrap().is_some());
        assert_eq!(*SENT.lock().unwrap(), Some((2, both[1].clone())));
        show("other");
        assert!(kept("yak"), "let go before its host had it");
        SAVED.open();
        until_nodes(&window, "the save's answer", |_| !kept("yak"));
        assert!(kept("zebra"), "the answer about the second took the first");
        show("t");
        card();
        let nodes = until_nodes(&window, "the first alone to edit, the second as saved", |nodes| edited(nodes) == [false] && says(nodes, &both[1]));
        assert_eq!(words(), both[..1]);
        click_node(&window, named(&nodes, "Button", "Cancel")[0]);
        until_nodes(&window, "the first as it was", |nodes| edited(nodes).is_empty() && says(nodes, "Ship on Friday"));
        let saves = asked.try_iter().filter(|request| matches!(request, Request::PinComment { ask: PinCommentAsk::Edit { .. }, .. })).count();
        assert!(!kept("zebra") && saves == 1, "words cancelled are kept, or sent");
        window.close();
    }

    /// A comment's words changed back to what they were while a save of others is on its way are
    /// words to save still: kept as another comment is edited, as the card is closed, and over a
    /// connection lost with the save's answer; kept once the save is heard of, and sent as the
    /// person saves them. Fault caught: taken for nothing changed, by what is shown of a comment
    /// whose save hasn't been answered, and gone, the comment left with the words the person took
    /// back.
    #[test]
    fn words_changed_back_while_their_save_is_on_its_way_are_kept() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static ASKED: Gate = Gate::new();
        static SENT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let thread = || {
                let first = SENT.lock().unwrap().last().cloned().unwrap_or_else(|| "Ship on Monday".to_owned());
                let mut thread = thread_of("plan", "Plan", &[&first, "Ask Bo"]);
                thread.comments.iter_mut().for_each(|c| (c.by, c.role) = ("zoe".into(), "person".into()));
                vec![thread]
            };
            match request {
                Request::PinComments { .. } => threads_said(1, thread()),
                Request::PinComment { ask: PinCommentAsk::Edit { text, .. }, .. } => {
                    SENT.lock().unwrap().push(text.clone());
                    ASKED.wait();
                    threads_said(2, thread())
                }
                _ => None,
            }
        }
        let dir = host_dir("pin-edit-back");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let pins = vec![pin("plan", "Plan", false, text_block("Friday"), Value::Null, 1)];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let edited = |nodes: &[UiNode]| nodes.iter().filter(|n| n.role == "TextInput" && n.name.as_deref() == Some("Edit Comment")).count();
        let first = || ask(&window, |app, cx| app.comment_fields().nth(1).map(|f| f.read(cx).text().to_owned()));
        let thread = |msg: comments::ThreadMsg| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(msg)), cx));
        let card = || ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), false)), cx));
        let sent = |n: usize| {
            until_nodes(&window, "the words sent to be saved", |_| SENT.lock().unwrap().len() == n);
        };
        let kept = |when: &str| assert_eq!(first().as_deref(), Some("Ship on Monday"), "{when}");
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Plan").is_empty());
        card();
        until_nodes(&window, "the comments", |nodes| says(nodes, "Ship on Monday") && says(nodes, "Ask Bo"));
        thread(comments::ThreadMsg::Edit(1));
        until_nodes(&window, "the first to edit", |nodes| edited(nodes) == 1);
        ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("!".into())));
        thread(comments::ThreadMsg::SaveEdit(1));
        sent(1);
        assert_eq!(*SENT.lock().unwrap(), ["Ship on Monday!"]);
        crate::projects::test_host::press_key(&window, "backspace");
        kept("changed back");
        thread(comments::ThreadMsg::Edit(2));
        until_nodes(&window, "both to edit", |nodes| edited(nodes) == 2);
        kept("another comment edited");
        thread(comments::ThreadMsg::Open("plan".into()));
        until_nodes(&window, "the card closed", |nodes| edited(nodes) == 0);
        thread(comments::ThreadMsg::Open("plan".into()));
        until_nodes(&window, "the first to edit still", |nodes| edited(nodes) == 1);
        kept("the card closed and opened");
        // (The connection lost, and another comment edited before the list comes on the next.)
        ask(&window, |app, cx| {
            app.pins_pane.link += 1;
            app.comments_reconnected();
            app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Edit(2))), cx);
            cx.invalidate();
        });
        kept("the connection lost");
        until_nodes(&window, "what the save made of it", |_| ask(&window, |app, _| app.pins_pane.comments.threads.get("plan").is_some_and(|t| t.comments[0].text == "Ship on Monday!")));
        ASKED.open();
        thread(comments::ThreadMsg::CancelEdit(2));
        thread(comments::ThreadMsg::Edit(2));
        until_nodes(&window, "both to edit again", |nodes| edited(nodes) == 2);
        kept("the save heard of");
        thread(comments::ThreadMsg::SaveEdit(1));
        sent(2);
        assert_eq!(SENT.lock().unwrap()[1], "Ship on Monday");
        until_nodes(&window, "saved", |nodes| says(nodes, "Ship on Monday") && edited(nodes) == 1);
        window.close();
    }

    /// Words on their way to the host are answered before more are sent of them, though the
    /// person has been to another project meanwhile: a comment's next save, and a comment
    /// itself. What they write after a save stays till it is saved. Faults caught: two saves of a
    /// comment on their way at once, the earlier put last by the host; one comment put twice on a
    /// pin, sent again as the person came back.
    #[test]
    fn what_is_on_its_way_is_answered_before_more_is_sent() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static FIRST: Gate = Gate::new();
        static SECOND: Gate = Gate::new();
        static ADDED: Gate = Gate::new();
        static SENT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let thread = |words: &str| {
                let mut thread = thread_of("plan", "Plan", &[words]);
                thread.comments.iter_mut().for_each(|c| (c.by, c.role) = ("zoe".into(), "person".into()));
                vec![thread]
            };
            match request {
                Request::PinComments { tree_id, .. } => threads_said(1, if tree_id == "t" { thread("Ship on Friday") } else { Vec::new() }),
                Request::PinComment { ask: PinCommentAsk::Edit { text, .. }, .. } => {
                    let nth = {
                        let mut sent = SENT.lock().unwrap();
                        sent.push(text.clone());
                        sent.len()
                    };
                    if nth == 1 { &FIRST } else { &SECOND }.wait();
                    threads_said(1 + nth as u64, thread(text))
                }
                Request::PinComment { ask: PinCommentAsk::Add { text }, .. } => {
                    SENT.lock().unwrap().push(text.clone());
                    ADDED.wait();
                    threads_said(9, thread("Added"))
                }
                _ => None,
            }
        }
        let dir = host_dir("pin-sent-twice");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let pins = vec![pin("plan", "Plan", false, text_block("Friday"), Value::Null, 1)];
        let first = pins.clone();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, first, Vec::new(), conn));
        let edited = |nodes: &[UiNode]| nodes.iter().filter(|n| n.role == "TextInput" && n.name.as_deref() == Some("Edit Comment")).count();
        // (The card's own text view, then the comment's.)
        let words = |nth: usize| ask(&window, move |app, cx| app.comment_fields().nth(nth).map(|f| f.read(cx).text().to_owned()));
        let thread = |msg: comments::ThreadMsg| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(msg)), cx));
        let typed = |words: &'static str| ask(&window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
        let sent = |n: usize| {
            until_nodes(&window, "the words sent", |_| SENT.lock().unwrap().len() == n);
        };
        let says_now = |words: &str| ask(&window, |app, _| app.pins_pane.comments.threads.get("plan").map(|t| t.comments[0].text.clone())).as_deref() == Some(words);
        let away_and_back = || {
            for tree in ["other", "t"] {
                let pins = if tree == "t" { pins.clone() } else { Vec::new() };
                ask(&window, move |app, cx| {
                    app.set_active_tree(Some(tree.into()), cx);
                    app.pins_came(pins, cx);
                    cx.invalidate();
                });
                until_nodes(&window, "the project's pins", |nodes| named(nodes, "Group", "Plan").is_empty() == (tree != "t"));
            }
            ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), true)), cx));
            until_nodes(&window, "its card", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Write a comment") && n.focused) && says_now("Ship on Friday"));
        };
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Plan").is_empty());
        away_and_back();
        thread(comments::ThreadMsg::Edit(1));
        until_nodes(&window, "the comment to edit", |nodes| edited(nodes) == 1);
        typed("!");
        thread(comments::ThreadMsg::SaveEdit(1));
        sent(1);
        away_and_back();
        thread(comments::ThreadMsg::Edit(1));
        typed("!");
        let enabled = |button: &str| {
            let nodes = olo_kit::lint::nodes(&window);
            nodes.iter().filter(|n| n.role == "Button" && n.name.as_deref() == Some(button)).map(|n| n.enabled).collect::<Vec<_>>()
        };
        until_nodes(&window, "the comment to edit again", |nodes| edited(nodes) == 1);
        assert_eq!(enabled("Save"), [false], "saved again while the first save is on its way");
        thread(comments::ThreadMsg::SaveEdit(1));
        FIRST.open();
        until_nodes(&window, "the first save's answer", |_| says_now("Ship on Friday!") && enabled("Save") == [true]);
        assert_eq!((words(1).as_deref(), SENT.lock().unwrap().len()), (Some("Ship on Friday!!"), 1));
        thread(comments::ThreadMsg::SaveEdit(1));
        sent(2);
        assert_eq!(*SENT.lock().unwrap(), ["Ship on Friday!", "Ship on Friday!!"]);
        crate::projects::test_host::press_key(&window, "backspace");
        SECOND.open();
        until_nodes(&window, "the second's", |_| says_now("Ship on Friday!!"));
        assert_eq!(words(1).as_deref(), Some("Ship on Friday!"));
        thread(comments::ThreadMsg::CancelEdit(1));

        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), true)), cx));
        until_nodes(&window, "the card's text view", |nodes| edited(nodes) == 0 && nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Write a comment") && n.focused));
        typed("Noted");
        thread(comments::ThreadMsg::Send);
        sent(3);
        away_and_back();
        assert_eq!((words(0).as_deref(), enabled("Comment")), (Some("Noted"), vec![false]), "words on their way can be sent again");
        thread(comments::ThreadMsg::Send);
        ADDED.open();
        until_nodes(&window, "the comment added, its words gone from the text view", |_| words(0).as_deref() == Some(""));
        assert_eq!(SENT.lock().unwrap().len(), 3, "sent twice");
        window.close();
    }

    /// A comment's words saved while an earlier save of them is held up on a connection since
    /// lost stand, whichever of the two its host comes to first: the other is refused, and where
    /// that is the later one the person is told, and has their words still to save over what is
    /// there by then. What they write while a save is on its way is made from that one. Faults
    /// caught: the first save, done after the second, put its words back over the second's, with
    /// nothing said; the person's own save taken for another's change.
    #[test]
    fn a_save_held_up_on_a_lost_connection_never_undoes_a_later_one() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static HELD: [Gate; 3] = [Gate::new(), Gate::new(), Gate::new()];
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => NOW.lock().unwrap().said(),
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    let nth = {
                        let mut now = NOW.lock().unwrap();
                        now.sent += 1;
                        now.sent
                    };
                    let held = [1, 3, 6].iter().position(|held| *held == nth);
                    if let Some(held) = held {
                        HELD[held].wait();
                    }
                    let mut now = NOW.lock().unwrap();
                    now.done += 1;
                    let taken = now.take(*rev, text);
                    // (The first two of those are on the connections that are lost.)
                    match held {
                        Some(0 | 1) => Some(Err(HUNG_UP)),
                        _ if !taken => Some(Err(COMMENT_CHANGED)),
                        _ => now.said(),
                    }
                }
                _ => None,
            }
        }
        let (_dir, _host, window) = comment_to_edit("pin-save-held", host);
        let now = || NOW.lock().unwrap().clone();
        let typed = |words: &'static str| ask(&window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
        let thread = |msg: comments::ThreadMsg| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(msg)), cx));
        let saved_again = |nodes: &[UiNode]| named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled);
        let edit = || {
            thread(comments::ThreadMsg::Edit(1));
            until_nodes(&window, "the comment to edit again", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment") && n.focused));
        };
        let lost = || {
            ask(&window, |app, cx| {
                app.pins_pane.link += 1;
                app.comments_reconnected();
                cx.invalidate();
            });
            until_nodes(&window, "the comment as the next connection has it", saved_again);
        };
        let written = || ask(&window, |app, cx| app.comment_fields().nth(1).map(|f| f.read(cx).text().to_owned()));

        typed("!");
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "the first save sent", |_| now().sent == 1);
        lost();
        typed("!");
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "the second saved", |nodes| now().words == "Friday!!" && says(nodes, "Friday!!"));
        HELD[0].open();
        until_nodes(&window, "the first done with", |_| now().done == 2);
        assert_eq!(now().words, "Friday!!", "the first save put its words back");

        edit();
        typed("?");
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "the third save sent", |_| now().sent == 3);
        lost();
        HELD[1].open();
        until_nodes(&window, "the third saved", |_| now().words == "Friday!!?");
        typed("?");
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "the fourth refused, and said", |nodes| says(nodes, olo_kit::tr!("Changed elsewhere: Cancel to see it.")) && saved_again(nodes));
        assert_eq!((now().words.as_str(), written().as_deref()), ("Friday!!?", Some("Friday!!??")), "the words there, and those still to save");
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "saved over what is there now", |nodes| now().words == "Friday!!??" && says(nodes, "Friday!!??"));

        edit();
        typed(".");
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "the sixth save sent", |_| now().sent == 6);
        typed(".");
        HELD[2].open();
        until_nodes(&window, "answered, more written since", saved_again);
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "the seventh done with", |_| now().done == 7);
        assert_eq!(now().words, "Friday!!??..", "the person's own save was taken for another's change");
        window.close();
    }

    /// While a save lost with its connection may still be done, the words the comment has are
    /// saved over it as any others are, put back, left as they were, or put back once others were
    /// refused for what they are: what the person saved last is what stands. What they opened and
    /// changed nothing of is still put away by Escape. (Fault: Save sent nothing, the comment
    /// having those words, and the first save then put its own there.)
    #[test]
    fn the_words_a_comment_has_are_saved_over_a_save_that_may_still_be_done() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static HELD: [Gate; 3] = [Gate::new(), Gate::new(), Gate::new()];
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => NOW.lock().unwrap().said(),
                Request::PinComment { ask: PinCommentAsk::Edit { text, .. }, .. } if text.ends_with('?') => Some(Err("too many characters")),
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    let held = text.ends_with('!').then(|| {
                        let mut now = NOW.lock().unwrap();
                        now.sent += 1;
                        now.sent - 1
                    });
                    if let Some(held) = held {
                        HELD[held].wait();
                    }
                    let mut now = NOW.lock().unwrap();
                    let taken = now.take(*rev, text);
                    match held {
                        Some(_) => {
                            now.done += 1;
                            Some(Err(HUNG_UP))
                        }
                        None if !taken => Some(Err(COMMENT_CHANGED)),
                        None => now.said(),
                    }
                }
                _ => None,
            }
        }
        let (_dir, _host, window) = comment_to_edit("pin-save-back", host);
        let now = || NOW.lock().unwrap().clone();
        let thread = |msg: comments::ThreadMsg| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(msg)), cx));
        let edited = |nodes: &[UiNode]| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment"));
        let edit = || {
            thread(comments::ThreadMsg::Edit(1));
            until_nodes(&window, "the comment to edit again", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment") && n.focused));
        };
        for (nth, how) in ["put back", "left as they were", "put back, others refused"].into_iter().enumerate() {
            if nth > 0 {
                edit();
            }
            ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("!".into())));
            thread(comments::ThreadMsg::SaveEdit(1));
            until_nodes(&window, "the save sent", |_| now().sent == nth + 1);
            ask(&window, |app, cx| {
                app.pins_pane.link += 1;
                app.comments_reconnected();
                cx.invalidate();
            });
            let to_save = |nodes: &[UiNode]| named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled);
            until_nodes(&window, "the comment as the next connection has it", to_save);
            if how == "put back, others refused" {
                ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("?".into())));
                thread(comments::ThreadMsg::SaveEdit(1));
                until_nodes(&window, "refused, and said", |nodes| says(nodes, "too many characters") && to_save(nodes));
                crate::projects::test_host::press_key(&window, "backspace");
            }
            if how != "left as they were" {
                crate::projects::test_host::press_key(&window, "backspace");
            } else {
                thread(comments::ThreadMsg::CancelEdit(1));
                edit();
                thread(comments::ThreadMsg::Escape(Some(1)));
                until_nodes(&window, "put away, nothing changed in it", |nodes| !edited(nodes));
                edit();
            }
            thread(comments::ThreadMsg::SaveEdit(1));
            until_nodes(&window, "saved", |nodes| !edited(nodes));
            HELD[nth].open();
            until_nodes(&window, "the first save done with", |_| now().done == nth + 1);
            assert_eq!(now().words, "Friday", "the first save's words over those saved after it, {how}");
        }
        window.close();
    }

    /// What became of a save on its way as the window was left is asked in the next one (an app
    /// upgraded, or opened again): done, then or since, more is written after its words; not yet,
    /// the words the comment has are saved over it. Faults caught: the person's own words, saved,
    /// taken for another's change, also where the comment had been shown with them; Save sending
    /// nothing, and the save from before putting its words there.
    #[test]
    fn a_save_on_its_way_as_the_window_was_left_is_settled_in_the_next() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        use olo_armada_proto::pin_board::PinCommentAsk;
        static HELD: [Gate; 4] = [Gate::new(), Gate::new(), Gate::new(), Gate::new()];
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        /// Whether the save on its way is done as it comes, or as the test lets it go.
        static AT_ONCE: AtomicBool = AtomicBool::new(false);
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => NOW.lock().unwrap().said(),
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } if text == "Friday!" => {
                    let mut now = NOW.lock().unwrap();
                    let (nth, at_once) = (now.sent, AT_ONCE.load(Relaxed));
                    now.sent += 1;
                    if at_once {
                        now.take(*rev, text);
                    }
                    drop(now);
                    HELD[nth].wait();
                    let mut now = NOW.lock().unwrap();
                    if !at_once {
                        now.take(*rev, text);
                    }
                    now.done += 1;
                    Some(Err(HUNG_UP))
                }
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    let mut now = NOW.lock().unwrap();
                    if now.take(*rev, text) { now.said() } else { Some(Err(COMMENT_CHANGED)) }
                }
                Request::PinComment { ask: PinCommentAsk::Resolve, .. } => NOW.lock().unwrap().said(),
                _ => None,
            }
        }
        for (nth, done) in ["late", "at once", "and told of", "and said by another answer"].into_iter().enumerate() {
            let at_once = done == "at once";
            AT_ONCE.store(at_once, Relaxed);
            *NOW.lock().unwrap() = Kept { sent: nth, done: nth, ..Kept::new() };
            let now = || NOW.lock().unwrap().clone();
            let (dir, _host, before) = comment_to_edit(&format!("pin-save-left-{nth}"), host);
            ask(&before, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("!".into())));
            ask(&before, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::SaveEdit(1))), cx));
            until_nodes(&before, "the save sent", |_| now().sent == nth + 1);
            let left = ask(&before, |app, cx| app.save_state(cx)).expect("the window's state");
            before.close();

            let conn = conn_to(&dir.join("d.sock"));
            let left = Some(serde_json::from_str(&left).unwrap());
            let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host_as_left(cx, left, to_comment_on(), Vec::new(), conn));
            let thread = |msg: comments::ThreadMsg| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(msg)), cx));
            until_nodes(&window, "the words as they were left, to save", |nodes| named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled));
            thread(comments::ThreadMsg::Edit(1));
            until_nodes(&window, "the keyboard in them", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment") && n.focused));
            if done.starts_with("and ") {
                HELD[nth].open();
                until_nodes(&window, "the save from before done", |_| now().done == nth + 1);
                if done == "and told of" {
                    let thread = now().thread();
                    ask(&window, move |app, cx| app.thread_came("t", "plan", Some(thread), 2, cx));
                } else {
                    thread(comments::ThreadMsg::Resolve("plan".into(), true));
                }
                until_nodes(&window, "the comment as it is by now", |_| ask(&window, |app, _| app.pins_pane.comments.threads["plan"].comments[0].rev) == Some(1));
            }
            let words = if done != "late" {
                ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("?".into())));
                "Friday!?"
            } else {
                crate::projects::test_host::press_key(&window, "backspace");
                "Friday"
            };
            thread(comments::ThreadMsg::SaveEdit(1));
            let nodes =
                until_nodes(&window, "saved, or not", |nodes| !nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment")) || says(nodes, olo_kit::tr!("Changed elsewhere: Cancel to see it.")));
            assert!(says(&nodes, words), "refused, the save from before done: {done}");
            HELD[nth].open();
            until_nodes(&window, "the save from before done with", |_| now().done == nth + 1);
            assert_eq!(now().words, words, "the save from before done: {done}");
            window.close();
        }
    }

    /// A save the host kept, and then said it had failed, is no refusal: the words the comment had
    /// before it, put back, are saved over it, or the person is told that it has others and saves
    /// them again. (Fault: Save sent nothing, the comment shown having those words, and the host
    /// kept the others.)
    #[test]
    fn words_put_back_are_saved_over_a_save_the_host_failed_after() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        use olo_armada_proto::pin_board::PinCommentAsk;
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        /// The code the next save is answered with once it is kept, and whether the list after it
        /// fails too.
        static FAILS: std::sync::Mutex<Option<(&str, bool)>> = std::sync::Mutex::new(None);
        static LIST_FAILS: AtomicBool = AtomicBool::new(false);
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let mut now = NOW.lock().unwrap();
            match request {
                Request::PinComments { .. } if LIST_FAILS.swap(false, Relaxed) => return Some(Err("the disk is full")),
                Request::PinComments { .. } => {}
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    if !now.take(*rev, text) {
                        return Some(Err(COMMENT_CHANGED));
                    }
                    if let Some((code, list_too)) = FAILS.lock().unwrap().take() {
                        LIST_FAILS.store(list_too, Relaxed);
                        return Some(Err(code));
                    }
                }
                _ => return None,
            }
            now.said()
        }
        for (nth, (code, list_too)) in [("db_error", false), ("db_error", true), ("busy", false), ("daemon_unreachable", false)].into_iter().enumerate() {
            *NOW.lock().unwrap() = Kept::new();
            *FAILS.lock().unwrap() = Some((code, list_too));
            let (_dir, _host, window) = comment_to_edit(&format!("pin-save-failed-{nth}"), host);
            let save = || ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::SaveEdit(1))), cx));
            let to_save = |nodes: &[UiNode]| named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled);
            let edited = |nodes: &[UiNode]| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment"));
            let changed = |nodes: &[UiNode]| says(nodes, olo_kit::tr!("Changed elsewhere: Cancel to see it."));
            ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("!".into())));
            save();
            until_nodes(&window, "said, and to save again", |nodes| to_save(nodes) && (says(nodes, code) || says(nodes, "the disk is full")));
            assert_eq!(NOW.lock().unwrap().words, "Friday!");
            crate::projects::test_host::press_key(&window, "backspace");
            save();
            let nodes = until_nodes(&window, "saved, or not", |nodes| !edited(nodes) || (changed(nodes) && to_save(nodes)));
            if edited(&nodes) {
                save();
                until_nodes(&window, "saved over what is there now", |nodes| !edited(nodes));
            }
            assert_eq!(NOW.lock().unwrap().words, "Friday", "{code}, the list failed too: {list_too}");
            window.close();
        }
    }

    /// Words saved again and again to a host that fails before it keeps them are kept once with
    /// what the window comes back with, as those sent last: more is written after them where the
    /// host has them after all, and the words from before them, put back, are saved. (Fault: a
    /// copy more at each try, never let go.)
    #[test]
    fn words_saved_again_and_again_are_kept_once() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        use olo_armada_proto::pin_board::PinCommentAsk;
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        static BUSY: AtomicBool = AtomicBool::new(true);
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let mut now = NOW.lock().unwrap();
            match request {
                Request::PinComments { .. } => {}
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    now.sent += 1;
                    if BUSY.load(Relaxed) {
                        return Some(Err("busy"));
                    }
                    if !now.take(*rev, text) {
                        return Some(Err(COMMENT_CHANGED));
                    }
                }
                _ => return None,
            }
            now.said()
        }
        for (nth, done) in [true, false].into_iter().enumerate() {
            *NOW.lock().unwrap() = Kept::new();
            BUSY.store(true, Relaxed);
            let (_dir, _host, window) = comment_to_edit(&format!("pin-save-busy-{nth}"), host);
            let save = || ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::SaveEdit(1))), cx));
            let to_save = |nodes: &[UiNode]| named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled);
            let typed = |words: &'static str| ask(&window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
            typed("!");
            for tries in 1..=4 {
                save();
                until_nodes(&window, "failed, and to save again", |nodes| NOW.lock().unwrap().sent == tries && to_save(nodes));
            }
            let kept = ask(&window, |app, cx| serde_json::to_value(app.comments_saved(cx)).unwrap());
            assert_eq!(kept["unsettled"].as_array().map(Vec::len), Some(1), "{kept}");

            BUSY.store(false, Relaxed);
            let words = if done {
                let thread = {
                    let mut now = NOW.lock().unwrap();
                    assert!(now.take(Some(0), "Friday!"), "the host had them after all");
                    now.thread()
                };
                ask(&window, move |app, cx| app.thread_came("t", "plan", Some(thread), 2, cx));
                typed("?");
                "Friday!?"
            } else {
                crate::projects::test_host::press_key(&window, "backspace");
                "Friday"
            };
            save();
            until_nodes(&window, "saved", |nodes| !nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment")));
            let now = NOW.lock().unwrap().clone();
            assert_eq!((now.words.as_str(), now.sent), (words, 5), "done after all: {done}");
            window.close();
        }
    }

    /// A save's answer puts away the words it took to the host and no others: not the same ones
    /// written again since, in the comment as another window had changed it, be they open or left
    /// as another card was opened. (Fault: the answer, come late, put them away unsaved.)
    #[test]
    fn a_saves_answer_leaves_the_same_words_written_again_since() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static ANSWER: [Gate; 2] = [Gate::new(), Gate::new()];
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let mut now = NOW.lock().unwrap();
            match request {
                Request::PinComments { .. } => {
                    let mut notes = thread_of("notes", "Notes", &["Noted"]);
                    notes.comments.iter_mut().for_each(|c| (c.id, c.by, c.role, c.rev) = (2, "zoe".into(), "person".into(), Some(0)));
                    threads_said(now.rev + 1, vec![now.thread(), notes])
                }
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    now.take(*rev, text);
                    now.sent += 1;
                    let (said, nth) = (now.said(), now.sent - 1);
                    drop(now);
                    ANSWER[nth].wait();
                    said
                }
                _ => None,
            }
        }
        for (nth, left) in [false, true].into_iter().enumerate() {
            *NOW.lock().unwrap() = Kept { sent: nth, ..Kept::new() };
            let (_dir, _host, window) = comment_to_edit(&format!("pin-answer-late-{nth}"), host);
            let thread = |msg: comments::ThreadMsg| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(msg)), cx));
            let typed = || ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("!".into())));
            let edit = |id: u64| {
                thread(comments::ThreadMsg::Edit(id));
                until_nodes(&window, "a comment to edit", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment") && n.focused));
            };
            typed();
            thread(comments::ThreadMsg::SaveEdit(1));
            until_nodes(&window, "the save done", |_| NOW.lock().unwrap().sent == nth + 1);
            thread(comments::ThreadMsg::CancelEdit(1));
            let changed = {
                let mut now = NOW.lock().unwrap();
                assert!(now.take(Some(1), "Friday"), "changed in another window");
                now.thread()
            };
            ask(&window, move |app, cx| app.thread_came("t", "plan", Some(changed), 3, cx));
            edit(1);
            typed();
            if left {
                thread(comments::ThreadMsg::Open("notes".into()));
                edit(2);
            }
            ANSWER[nth].open();
            until_nodes(&window, "answered: what is written can be saved", |nodes| named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled));
            if left {
                thread(comments::ThreadMsg::Open("plan".into()));
                edit(1);
            }
            let words = ask(&window, |app, cx| app.comment_fields().map(|f| f.read(cx).text().to_owned()).collect::<Vec<_>>());
            assert!(words.contains(&"Friday!".to_owned()), "put away unsaved; left for another card: {left}: {words:?}");
            window.close();
        }
    }

    /// Words written in a comment opened again, after the person was told that it had changed and
    /// before it was shown as it is by now, are made from what was shown as it was opened: saved,
    /// they are refused as the first were. (Fault: the list that came for the first took the new
    /// ones for theirs, and they went over the other's words, which nobody had been shown.)
    #[test]
    fn a_comment_opened_again_before_it_is_shown_as_it_is_takes_no_others_place() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use olo_armada_proto::pin_board::PinCommentAsk;
        static LISTS: AtomicUsize = AtomicUsize::new(0);
        static SECOND: Gate = Gate::new();
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => {
                    if LISTS.fetch_add(1, Ordering::SeqCst) == 1 {
                        SECOND.wait();
                    }
                    NOW.lock().unwrap().said()
                }
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    let mut now = NOW.lock().unwrap();
                    now.done += 1;
                    if now.take(*rev, text) { now.said() } else { Some(Err(COMMENT_CHANGED)) }
                }
                _ => None,
            }
        }
        let (_dir, _host, window) = comment_to_edit("pin-edit-again", host);
        let now = || NOW.lock().unwrap().clone();
        let typed = |words: &'static str| ask(&window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
        let thread = |msg: comments::ThreadMsg| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::Thread(msg)), cx));
        assert!(NOW.lock().unwrap().take(Some(0), "Monday"), "changed in another window");
        typed("!");
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "refused, and said", |nodes| says(nodes, olo_kit::tr!("Changed elsewhere: Cancel to see it.")) && LISTS.load(Ordering::SeqCst) == 2);
        thread(comments::ThreadMsg::CancelEdit(1));
        thread(comments::ThreadMsg::Edit(1));
        until_nodes(&window, "the comment to edit again", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment") && n.focused));
        typed("?");
        SECOND.open();
        until_nodes(&window, "the comment as it is by now", |nodes| named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled));
        thread(comments::ThreadMsg::SaveEdit(1));
        until_nodes(&window, "the second done with", |_| now().done == 2);
        assert_eq!(now().words, "Monday", "saved over words nobody was shown");
        window.close();
    }

    /// A save whose answer never came, on a connection that goes on, can be made again once the
    /// comment has been asked for, whether it was done or not, and whether that came. Faults
    /// caught: Save off for good on that connection; the person's own words, saved and not
    /// heard of, taken for another's change.
    #[test]
    fn a_save_that_was_never_answered_can_be_made_again() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        use olo_armada_proto::pin_board::PinCommentAsk;
        static NOW: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept::new());
        /// What goes wrong with the next save: whether it is done all the same, and whether the
        /// list after it fails too.
        static WRONG: std::sync::Mutex<Option<(bool, bool)>> = std::sync::Mutex::new(None);
        static LIST_FAILS: AtomicBool = AtomicBool::new(false);
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let mut now = NOW.lock().unwrap();
            match request {
                Request::PinComments { .. } if LIST_FAILS.swap(false, Relaxed) => return Some(Err("the disk is full")),
                Request::PinComments { .. } => {}
                Request::PinComment { ask: PinCommentAsk::Edit { text, rev, .. }, .. } => {
                    now.sent += 1;
                    let wrong = WRONG.lock().unwrap().take();
                    if wrong.is_none_or(|(done, _)| done) && !now.take(*rev, text) {
                        return Some(Err(COMMENT_CHANGED));
                    }
                    if let Some((_, list_too)) = wrong {
                        LIST_FAILS.store(list_too, Relaxed);
                        return Some(Err(HUNG_UP));
                    }
                }
                _ => return None,
            }
            now.said()
        }
        let (_dir, _host, window) = comment_to_edit("pin-save-unanswered", host);
        for (nth, wrong) in [(false, false), (true, false), (false, true)].into_iter().enumerate() {
            *WRONG.lock().unwrap() = Some(wrong);
            let sent = NOW.lock().unwrap().sent;
            let typed = |words: &'static str| ask(&window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
            let save = || ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::SaveEdit(1))), cx));
            if nth > 0 {
                ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Edit(1))), cx));
                until_nodes(&window, "the comment to edit again", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment") && n.focused));
            }
            typed("!");
            save();
            until_nodes(&window, "Save on again", |nodes| NOW.lock().unwrap().sent == sent + 1 && named(nodes, "Button", "Save").first().is_some_and(|save| save.enabled));
            typed("?");
            save();
            let words = format!("Friday{}", "!?".repeat(nth + 1));
            let nodes = until_nodes(&window, "saved, or not", |nodes| says(nodes, &words) || says(nodes, olo_kit::tr!("Changed elsewhere: Cancel to see it.")));
            assert!(says(&nodes, &words) && NOW.lock().unwrap().words == words, "done all the same, the list too: {wrong:?}");
        }
        window.close();
    }

    /// Pin plan's one comment, the person's own, as a test's host keeps it, and how many saves of
    /// it were sent and are done with.
    #[derive(Clone)]
    struct Kept {
        rev: u64,
        /// Friday, till it is saved.
        words: String,
        sent: usize,
        done: usize,
    }

    impl Kept {
        const fn new() -> Kept {
            Kept { rev: 0, words: String::new(), sent: 0, done: 0 }
        }

        /// `text` set in its place, made from its revision `rev`: false where it has another.
        fn take(&mut self, rev: Option<u64>, text: &str) -> bool {
            let taken = rev.is_none_or(|rev| rev == self.rev);
            if taken {
                (self.rev, self.words) = (self.rev + 1, text.into());
            }
            taken
        }

        fn thread(&self) -> olo_armada_proto::pin_board::PinThreadFull {
            let words = if self.rev == 0 { "Friday" } else { &self.words };
            let mut thread = thread_of("plan", "Plan", &[words]);
            thread.comments.iter_mut().for_each(|c| (c.by, c.role, c.rev) = ("zoe".into(), "person".into(), Some(self.rev)));
            thread
        }

        fn said(&self) -> Option<Result<ResponseData, &'static str>> {
            threads_said(self.rev + 1, vec![self.thread()])
        }
    }

    /// The pins of [`comment_to_edit`]'s board.
    fn to_comment_on() -> Vec<PinInfo> {
        vec![pin("plan", "Plan", false, text_block("The plan"), Value::Null, 1), pin("notes", "Notes", false, text_block("The notes"), Value::Null, 2)]
    }

    /// Keep the host and its socket available even when the test closes
    /// the editor and opens the comment in a second window.
    fn comment_to_edit(what: &str, host: HostSays) -> (crate::test_dir::TestDir, HostFeed<Request>, WindowHandle<ArmadaApp>) {
        let dir = host_dir(what);
        let sock = dir.join("d.sock");
        let (requests, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, to_comment_on(), Vec::new(), conn));
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Plan").is_empty());
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), false)), cx));
        until_nodes(&window, "the comment", |nodes| says(nodes, "Friday"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Edit(1))), cx));
        until_nodes(&window, "the comment to edit", |nodes| nodes.iter().any(|n| n.name.as_deref() == Some("Edit Comment") && n.focused));
        (dir, requests, window)
    }

    /// Two hosts whose projects and pins have the same names, one gone to while the other has
    /// a comment to answer: what is written, answered and found of one stays with it. Faults
    /// caught: words written for one host's agents put in the other's text view, ready to be
    /// sent there; an answer that comes late showing the first host's thread on the second,
    /// clearing the same words written there, or turning Comment on while they are being
    /// sent; Find on a match in a pin of the host that was left.
    #[test]
    fn what_is_of_one_host_stays_with_it_where_anothers_pins_have_its_names() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static ALPHA: Gate = Gate::new();
        static BETA: Gate = Gate::new();
        fn alpha(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => threads_said(8, Vec::new()),
                Request::PinComment { ask: PinCommentAsk::Add { .. }, .. } => {
                    ALPHA.wait();
                    threads_said(9, vec![thread_of("plan", "Plan", &["Answered on Alpha"])])
                }
                _ => None,
            }
        }
        fn beta(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => threads_said(2, vec![thread_of("plan", "Plan", &["Asked on Beta"])]),
                Request::PinComment { ask: PinCommentAsk::Add { .. }, .. } => {
                    BETA.wait();
                    threads_said(3, vec![thread_of("plan", "Plan", &["Asked on Beta", "Answered on Beta"])])
                }
                _ => None,
            }
        }
        let dir = host_dir("pin-two-hosts");
        let (first, second) = (dir.join("a.sock"), dir.join("b.sock"));
        let (_alpha, _) = pins_host_saying(&first, Vec::new(), 0, alpha);
        let (_beta, _) = pins_host_saying(&second, Vec::new(), 0, beta);
        let host = |id: &str| serde_json::from_value::<crate::config::HostEntry>(serde_json::json!({ "id": id, "label": id, "address": "local" })).unwrap();
        let plan = |words: &str| vec![pin("plan", "Plan", false, text_block(words), Value::Null, 1)];
        let (on_alpha, conn) = (host("alpha"), conn_to(&first));
        let pins = plan("The Friday build");
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| {
            let mut app = board_host(cx, pins, Vec::new(), conn);
            app.connected_host_id = Some(on_alpha.id.clone());
            app.connected_host = Some(on_alpha);
            app
        });
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Plan").is_empty());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "friday");
        until_nodes(&window, "the match on Alpha", |nodes| says(nodes, "1 of 1"));
        let write = || {
            ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(Some("plan".into()), true)), cx));
            until_nodes(&window, "the card to write in", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Write a comment") && n.focused));
            let found = ask(&window, |app, cx| written_in(app, cx));
            ask(&window, |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert("Ship it?".into())));
            until_nodes(&window, "Comment on", |nodes| named(nodes, "Button", "Comment").first().is_some_and(|b| b.enabled));
            ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Thread(comments::ThreadMsg::Send)), cx));
            found
        };
        // (How many times the words sent are kept, in a card or for one.)
        let kept = || ask(&window, |app, cx| app.save_state(cx)).expect("the window's state").matches("Ship it?").count();
        assert_eq!(write(), "");
        assert_eq!(kept(), 1);

        let (on_beta, conn, pins) = (host("beta"), conn_to(&second), plan("The Monday build"));
        ask(&window, move |app, cx| {
            app.leave_host(cx);
            app.connected_host_id = Some(on_beta.id.clone());
            app.connected_host = Some(on_beta);
            app.conn = Some(conn);
            app.pins_pane.link += 1;
            app.comments_reconnected();
            app.status = Some(olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_COMMENTS, ..crate::projects::test_host::status(true) });
            app.set_active_tree(Some("t".into()), cx);
            app.pins_came(pins, cx);
        });
        until_nodes(&window, "nothing to find on Beta", |nodes| says(nodes, "The Monday build") && says(nodes, "Not found"));
        assert_eq!(write(), "", "what was written on Alpha is on Beta's card");
        let answered = |nodes: &[UiNode]| says(nodes, "Asked on Beta") && !says(nodes, "on Alpha") && named(nodes, "Button", "Comment").first().is_some_and(|b| !b.enabled);
        until_nodes(&window, "Beta's thread, and its comment on its way", answered);
        assert_eq!(kept(), 2, "Alpha's kept till it answers, and Beta's");
        ALPHA.open();
        let nodes = until_nodes(&window, "Alpha's answer", |_| kept() == 1);
        assert!(answered(&nodes), "Alpha's answer changed Beta's card");
        assert_eq!(ask(&window, |app, cx| written_in(app, cx)), "Ship it?", "Alpha's answer took what is being sent to Beta");
        BETA.open();
        until_nodes(&window, "Beta's answer", |nodes| says(nodes, "Answered on Beta") && kept() == 0);
        window.close();
    }

    /// What the host said last of a thread stands, whatever comes after it was read; and a
    /// card is read as far as it showed. Faults caught: the pane's first list, asked for
    /// before a comment came and answered after, taking the comment away again and bringing
    /// back the thread of a pin removed since; an older push doing the same; a comment that
    /// came as the person closed the card marked as read, though it was never drawn; one that
    /// was, left new for good, since the board had not counted it yet as its card was left.
    #[test]
    fn a_threads_last_word_stands_and_only_what_was_shown_of_it_is_read() {
        use olo_armada_proto::pin_board::PinCommentAsk;
        static LISTED: Gate = Gate::new();
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::PinComments { .. } => {
                    LISTED.wait();
                    threads_said(5, vec![thread_of("plan", "Plan", &["First"]), thread_of("old", "Old", &["Gone"]), thread_of("notes", "Notes", &["Noted"])])
                }
                _ => None,
            }
        }
        let dir = host_dir("pin-last-word");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let mut pins = vec![pin("plan", "Plan", false, text_block("Friday"), Value::Null, 1), pin("notes", "Notes", false, text_block("Monday"), Value::Null, 2)];
        pins[0].thread = Some(thread_of("plan", "Plan", &["First", "Second", "Third"]).summary());
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Notes").is_empty());
        let show = |name: Option<&'static str>| ask(&window, move |app, cx| app.message(Msg::Pins(PinsMsg::ShowComments(name.map(Into::into), false)), cx));
        show(Some("plan"));
        ask(&window, |app, cx| {
            app.thread_came("t", "plan", Some(thread_of("plan", "Plan", &["First", "Second"])), 7, cx);
            app.thread_came("t", "old", None, 6, cx);
        });
        until_nodes(&window, "the thread pushed", |nodes| says(nodes, "Second"));
        LISTED.open();
        let nodes = until_nodes(&window, "the list", |nodes| says(nodes, "Noted"));
        assert!(says(&nodes, "Second"), "the list took back a comment that came since");
        assert!(!says(&nodes, "Gone"), "the list brought back the thread of a pin that is gone");
        ask(&window, |app, cx| app.thread_came("t", "plan", Some(thread_of("plan", "Plan", &["First"])), 6, cx));
        let nodes = until_nodes(&window, "the board", |nodes| says(nodes, "Noted"));
        assert!(says(&nodes, "Second"), "an older push took back a comment");
        ask(&window, |app, cx| {
            app.thread_came("t", "plan", Some(thread_of("plan", "Plan", &["First", "Second", "Third"])), 8, cx);
            app.message(Msg::Pins(PinsMsg::ShowComments(None, false)), cx);
        });
        let read = loop {
            if let Request::PinComment { name, ask, .. } = asked.recv_timeout(WAIT).expect("the card's thread is read") {
                break (name, ask);
            }
        };
        assert_eq!(read, ("plan".to_owned(), PinCommentAsk::Read { to: Some(2) }));

        // (Notes' comment is in its thread, and the board's own count of it still to come.)
        show(Some("notes"));
        until_nodes(&window, "Notes' card", |nodes| says(nodes, "Noted") && ask(&window, |app, _| app.pins_pane.comments.card.as_deref() == Some("notes")));
        show(None);
        let read = loop {
            match asked.recv_timeout(WAIT).expect("Notes' thread is read as its card is left") {
                Request::PinComment { name, ask, .. } if name == "notes" => break ask,
                _ => continue,
            }
        };
        assert_eq!(read, PinCommentAsk::Read { to: Some(1) });
        window.close();
    }

    /// Find in Pins, as ⌘F opens it on the Pins page: it finds what is in a folded pin's
    /// folded section and counts it among the rest in the board's order. Faults caught: Find
    /// that skips what is folded, a match left folded out of sight, one in a grid of the pin's
    /// data counted but never marked or brought into view, ⌘F finding agents on the Pins
    /// page, a bar run past the edge of a narrow window.
    #[test]
    fn find_in_pins_finds_what_is_folded_and_fits_a_narrow_window() {
        let dir = host_dir("pin-find");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        // (A calendar whose days are the pin's data, a row a day.)
        let calendar = serde_json::json!({ "type": "grid", "columns": ["Day"], "rows": "{{days}}" });
        let days = serde_json::json!({ "days": (1..=45).map(|day| vec![if day == 45 { "Friday standup".to_owned() } else { format!("Day {day}") }]).collect::<Vec<_>>() });
        let pins = vec![pin("alpha", "Alpha", false, text_block("Monday"), Value::Null, 1), folded_pin("beta", "Beta", serde_json::json!([folded_section("later", "Later", text_block("Ship the Friday build"))]), 2), pin("gamma", "Gamma", false, calendar, days, 3)];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins.clone(), Vec::new(), conn));
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Gamma").is_empty());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "friday");
        until_nodes(&window, "the first of two, in Beta's folded section", |nodes| says(nodes, "1 of 2") && says(nodes, "Ship the Friday build"));
        find_next(&window);
        until_nodes(&window, "the next, at the foot of a grid taller than the window, in view", |nodes| {
            let seen = |n: &UiNode| n.name.as_deref() == Some("Friday standup") && n.y > 0.0 && n.y + n.height < 740.0;
            says(nodes, "2 of 2") && nodes.iter().any(seen)
        });
        // (At the window's least, the bar is all there: the steps fold to arrows, the field
        // gives way.)
        let least = crate::MIN_WIDTH;
        ask(&window, move |_, cx| cx.resize_window(olo_kit::size(px(least), px(800.0))));
        until_nodes(&window, "the bar in the least window", |nodes| {
            let of = |role: &str, name: &str| nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).map(|n| (n.x, n.x + n.width));
            let (Some(field), Some(back), Some(close)) = (of("TextInput", "Find in Pins"), of("Button", "Previous"), of("Button", "Close")) else { return false };
            // (The field's own 80 points: its words are set in from its frame at both ends.)
            says(nodes, "2 of 2") && field.1 - field.0 + 2.0 * m::TEXT_INSET >= 80.0 && back.0 >= field.1 && close.1 <= least
        });
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        until_nodes(&window, "the bar put away", |nodes| !nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins")));
        window.close();
    }

    /// A picture put on a pin by the key `key`, its bytes told apart by it.
    fn shot_of(key: &str) -> olo_armada_proto::PinPicture {
        olo_armada_proto::PinPicture { key: key.into(), item_id: format!("i-{key}"), name: format!("{key}.png"), size: 120_000, sha256: format!("{key:0>64}"), width: 1600, height: 1000 }
    }

    /// `pins` one under another across the board, in this order.
    fn stacked(mut pins: Vec<PinInfo>) -> Vec<PinInfo> {
        let n = pins.len() as i64;
        for (i, pin) in pins.iter_mut().enumerate() {
            (pin.wide, pin.created_at) = (true, n - i as i64);
        }
        pins
    }

    /// A pin's `n` lines, `words` and its number each.
    fn lines(words: &str, n: usize) -> Value {
        serde_json::json!({ "type": "column", "children": (1..=n).map(|i| text_block(&format!("{words} {i}"))).collect::<Vec<_>>() })
    }

    /// A changed pin is seen once it has been on screen a whole moment, as it is: one that
    /// changed again, was scrolled away, or went behind the Comments pane before the moment
    /// passed isn't. One set again as it was is the same change. Faults caught: a change nobody
    /// has read marked as seen on the host, for every app of the person's, since an earlier one
    /// was on screen (one whose news the host had not given yet among them), or since the pin
    /// was scrolled past, or while the Comments pane stood in the board's place; a pin whose
    /// agent sends its picture again every second new for good.
    #[test]
    fn a_change_is_seen_only_after_a_whole_moment_on_screen() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-moment");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let mut standup = pin("standup", "Standup", false, lines("Standup", 60), Value::Null, 1);
        standup.pictures = vec![shot_of("board")];
        let pins = stacked(vec![standup, pin("calls", "Calls", false, text_block("Ask Bo"), Value::Null, 2)]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| {
            let mut app = board_host(cx, pins, Vec::new(), conn);
            app.pins_pane.moments = Some(VecDeque::new());
            app.activity.tree_id = Some("t".into());
            app
        });
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Calls").is_empty());
        ask(&window, |_, cx| cx.headless_active(true));
        let changed = |name: &'static str, seq: u64| ask(&window, move |app, cx| app.pins_new(vec![unseen(name, false, seq).1], cx));
        let timed = |what: &str| until_nodes(&window, what, |_| ask(&window, |app, _| app.pins_pane.moments.as_ref().unwrap().len()) == 1);
        // (The moment of the first pin timed passes: whether that pin has its dot still.)
        let passes = |name: &'static str| {
            ask(&window, move |app, cx| {
                let timed = app.pins_pane.moments.as_mut().unwrap().pop_front().expect("a pin timed");
                app.message(Msg::Pins(timed), cx);
                app.pins_pane.marks.contains_key(name)
            })
        };
        changed("standup", 5);
        timed("Standup on screen");
        // (Changed again meanwhile: that is timed from its own start.)
        changed("standup", 9);
        assert!(passes("standup"), "a change is seen for the one before it");
        timed("the second change on screen");
        // (Set again as it is: the same picture comes as another item of its host's.)
        ask(&window, |app, cx| {
            let mut pins = app.pins.clone();
            pins.iter_mut().find(|p| p.name == "standup").unwrap().pictures[0].item_id = "i-again".into();
            app.pins_came(pins, cx);
        });
        assert_eq!(ask(&window, |app, _| app.pins_pane.moments.as_ref().unwrap().len()), 1, "the same picture sent again is a change");
        // (And again, its words here before the host's news of it.)
        ask(&window, |app, cx| {
            let mut pins = app.pins.clone();
            pins.iter_mut().find(|p| p.name == "standup").unwrap().view = lines("Stood", 60);
            app.pins_came(pins, cx);
            cx.invalidate();
        });
        until_nodes(&window, "the third change timed", |nodes| says(nodes, "Stood 1") && ask(&window, |app, _| app.pins_pane.moments.as_ref().unwrap().len()) == 2);
        assert!(passes("standup"), "new words are seen for the ones before them");
        assert!(!passes("standup"), "on screen a moment, and not seen");
        let marked = loop {
            if let Request::ActivityMark { seqs, .. } = asked.recv_timeout(WAIT).expect("the host is told what was seen") {
                break seqs;
            }
        };
        assert_eq!(marked, vec![9]);

        // (Calls, at the foot of the board: scrolled to and away again.)
        let to = |bottom: bool| {
            ask(&window, move |app, cx| {
                let scroll = app.pins_pane.scroll.clone();
                let (view, all) = (scroll.bounds(), px(4000.0));
                let at = point(view.origin.x + px(40.0), view.origin.y + px(40.0));
                cx.headless_wheel(at, point(px(0.0), if bottom { all } else { -all }))
            })
            .recv_timeout(WAIT)
            .expect("the display thread takes the wheel");
        };
        changed("calls", 12);
        to(true);
        timed("Calls on screen");
        to(false);
        until_nodes(&window, "the board's top", |_| ask(&window, |app, _| app.pins_pane.glimpsed.is_empty()));
        assert!(passes("calls"), "scrolled past, and seen");

        // (At the window's least, Comments has the board's place.)
        changed("standup", 15);
        timed("Standup on screen again");
        let least = crate::MIN_WIDTH;
        ask(&window, move |app, cx| {
            cx.resize_window(olo_kit::size(px(least), px(800.0)));
            app.message(Msg::Pins(PinsMsg::ShowComments(None, false)), cx);
        });
        until_nodes(&window, "Comments in the board's place", |nodes| named(nodes, "Group", "Standup").is_empty());
        assert!(passes("standup"), "behind the Comments pane, and seen");
        window.close();
    }

    /// A pin whose host couldn't be told it was seen is still new: its dot is back at once, it
    /// is told again after its host's next list, and never while nothing else has happened;
    /// with no host, it is not taken as seen. Faults caught: a change the host still counts as
    /// new shown as seen in this window till the app is opened again; a host that refuses asked
    /// without end.
    #[test]
    fn a_change_the_host_was_not_told_of_stays_new() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static REFUSES: AtomicBool = AtomicBool::new(true);
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            match request {
                Request::ActivityMark { .. } => Some(if REFUSES.load(Ordering::SeqCst) { Err("the disk is full") } else { Ok(ResponseData::Ok) }),
                _ => None,
            }
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-untold");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| {
            let mut app = board_host(cx, vec![pin("standup", "Standup", false, text_block("Shipped"), Value::Null, 1)], Vec::new(), conn);
            app.pins_pane.moments = Some(VecDeque::new());
            app.activity.tree_id = Some("t".into());
            app
        });
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Standup").is_empty());
        ask(&window, |_, cx| cx.headless_active(true));
        let news = || ask(&window, |app, cx| app.pins_new(vec![unseen("standup", false, 5).1], cx));
        let timed = || ask(&window, |app, _| app.pins_pane.moments.as_ref().unwrap().len());
        let passes = || {
            ask(&window, |app, cx| {
                let timed = app.pins_pane.moments.as_mut().unwrap().pop_front().expect("the pin timed");
                app.message(Msg::Pins(timed), cx);
            })
        };
        let dot = |nodes: &[UiNode]| says(nodes, "Changed since you last looked");
        news();
        until_nodes(&window, "Standup on screen", |_| timed() == 1);
        passes();
        until_nodes(&window, "the refusal, and the dot back", |nodes| says(nodes, "the disk is full") && dot(nodes));
        ask(&window, |app, cx| app.pins_looked(cx));
        assert_eq!(timed(), 0, "told again with nothing new from its host");
        news();
        until_nodes(&window, "timed again after the host's list", |nodes| dot(nodes) && timed() == 1);

        // (The connection lost meanwhile, and there again.)
        let conn = ask(&window, |app, _| app.conn.take());
        passes();
        until_nodes(&window, "new still, with no host to tell", dot);
        REFUSES.store(false, Ordering::SeqCst);
        ask(&window, move |app, cx| {
            app.conn = conn;
            let pins = app.pins.clone();
            app.pins_came(pins, cx);
        });
        until_nodes(&window, "timed once there is a host", |_| timed() == 1);
        passes();
        until_nodes(&window, "seen", |nodes| !dot(nodes) && ask(&window, |app, _| app.pins_pane.told_seen.is_empty()));
        window.close();
    }

    /// A pin seen is told to its host as far as its changes were drawn here, and one that comes
    /// while that is on its way, or after, has its dot: in the list on its way too, and asked
    /// for where Activity's row of the pin says nothing of its being seen, or isn't listed.
    /// Faults caught: a change nobody was shown marked seen by the mark of the one before it;
    /// a pin that changed again within the minute with no dot till something else happened.
    #[test]
    fn a_change_that_comes_after_a_pin_was_seen_has_its_dot() {
        use olo_armada_proto::activity::{ActivityItem, ActivityPage, ActivityTarget};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        static COUNTED: AtomicU64 = AtomicU64::new(7);
        static LISTS: AtomicBool = AtomicBool::new(false);
        fn new(to: u64) -> PinNew {
            PinNew { counted_to: Some(to), ..unseen("standup", false, 5).1 }
        }
        fn host(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let Request::ActivityList { .. } = request else { return None };
            let to = COUNTED.load(Ordering::SeqCst);
            let row = ActivityItem { target: ActivityTarget::Pin { name: "standup".into() }, seen: false, counted_to: Some(to), ..crate::activity_tab::tests::item(5) };
            let items = if LISTS.load(Ordering::SeqCst) { vec![row] } else { Vec::new() };
            Some(Ok(ResponseData::Activity(ActivityPage { items, marked: true, pins_new: vec![new(to)], ..Default::default() })))
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-seen-to");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host_saying(&sock, Vec::new(), 0, host);
        let conn = conn_to(&sock);
        let standup = |to: u64| PinInfo { counted_to: Some(to), ..pin("standup", "Standup", false, text_block("Shipped"), Value::Null, 1) };
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| {
            let mut app = board_host(cx, vec![standup(7)], Vec::new(), conn);
            app.status.as_mut().expect("a status").activity = true;
            app.pins_pane.moments = Some(VecDeque::new());
            app.activity.tree_id = Some("t".into());
            app
        });
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Standup").is_empty());
        ask(&window, |_, cx| cx.headless_active(true));
        // (The list on its way as the pin is seen: of what was seen, then of one change more.)
        ask(&window, |app, cx| app.pins_new(vec![new(7)], cx));
        until_nodes(&window, "Standup on screen", |_| ask(&window, |app, _| app.pins_pane.moments.as_ref().unwrap().len()) == 1);
        let dots = ask(&window, |app, cx| {
            let timed = app.pins_pane.moments.as_mut().unwrap().pop_front().expect("the pin timed");
            app.message(Msg::Pins(timed), cx);
            [7, 8].map(|to| {
                app.pins_new(vec![new(to)], cx);
                app.pins_pane.marks.contains_key("standup")
            })
        });
        assert_eq!(dots, [false, true], "a dot for what was seen, or none for what came after");
        let told = |to: u64| loop {
            if let Request::ActivityMark { seqs, counted_to, .. } = asked.recv_timeout(WAIT).expect("the host is told what was seen") {
                assert_eq!((seqs, counted_to), (vec![5], Some(vec![PinCounted { name: "standup".into(), to }])));
                break;
            }
        };
        told(7);

        // (Its news comes: under a filter Activity lists no row of the pin; then one that says
        // it is unseen, as it was before Agent Pins showed it.)
        for (to, listed) in [(9, false), (10, true)] {
            ask(&window, move |app, cx| {
                app.pins_came(vec![standup(to)], cx);
                let timed = app.pins_pane.moments.as_mut().unwrap().pop_back().expect("the pin timed");
                app.pins_pane.moments.as_mut().unwrap().clear();
                app.message(Msg::Pins(timed), cx);
                assert!(app.pins_pane.marks.is_empty(), "seen, and new still");
            });
            told(to);
            COUNTED.store(to + 1, Ordering::SeqCst);
            LISTS.store(true, Ordering::SeqCst);
            ask(&window, |app, cx| app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::PinNews { tree_id: "t".into(), name: "standup".into() })), cx));
            let what = if listed { "its dot, its row listed as unseen" } else { "its dot, its row not listed" };
            until_nodes(&window, what, |nodes| says(nodes, "Changed since you last looked"));
        }
        window.close();
    }

    /// What Activity lists as new of a pin before the pin itself has come (its host pushes it
    /// up to a second later) stays new while the pin is as it was: left on screen a moment, or
    /// opened by the person, whose host hears how far they were shown. It is timed as it comes.
    /// Fault caught: its dot gone, and the change marked seen, with nobody shown it.
    #[test]
    fn a_change_listed_before_its_pin_has_come_stays_new_till_it_has() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-behind");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let standup = |words: &str, to: u64| PinInfo { counted_to: Some(to), ..pin("standup", "Standup", false, text_block(words), Value::Null, 1) };
        let was = standup("Shipped one", 7);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| {
            let mut app = board_host(cx, vec![was], Vec::new(), conn);
            app.pins_pane.moments = Some(VecDeque::new());
            app.activity.tree_id = Some("t".into());
            app
        });
        until_nodes(&window, "the pin", |nodes| says(nodes, "Shipped one"));
        let timed = || ask(&window, |app, _| app.pins_pane.moments.as_ref().unwrap().len());
        let told = || loop {
            if let Request::ActivityMark { seqs, counted_to, .. } = asked.recv_timeout(WAIT).expect("the host is told what was seen") {
                assert_eq!(seqs, [6]);
                break counted_to.expect("how far")[0].to;
            }
        };
        ask(&window, |app, cx| {
            cx.headless_active(true);
            app.pins_new(vec![PinNew { counted_to: Some(8), ..unseen("standup", false, 6).1 }], cx);
            cx.invalidate();
        });
        let dot = |nodes: &[UiNode]| says(nodes, "Changed since you last looked");
        until_nodes(&window, "its dot", dot);
        assert_eq!(timed(), 0, "timed as it was before the change");
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Fold(vec!["standup".into()], Some(false))), cx));
        assert_eq!(told(), 7);
        assert!(ask(&window, |app, _| app.pins_pane.marks.contains_key("standup")), "opened as it was, its change is seen");
        let now = standup("Shipped two", 8);
        ask(&window, move |app, cx| {
            app.pins_came(vec![now], cx);
            cx.invalidate();
        });
        until_nodes(&window, "the change, and its dot", |nodes| says(nodes, "Shipped two") && dot(nodes) && timed() == 1);
        ask(&window, |app, cx| {
            let timed = app.pins_pane.moments.as_mut().unwrap().pop_front().expect("the pin timed");
            app.message(Msg::Pins(timed), cx);
        });
        assert_eq!(told(), 8);
        until_nodes(&window, "its dot gone", |nodes| !dot(nodes));
        window.close();
    }

    /// The host of [`build_in_activity`]: its rows, whether the person has looked at Build on
    /// Agent Pins since they kept its row unread, and whether marks wait there.
    struct BuildHost {
        rows: std::sync::Mutex<(Vec<olo_armada_proto::activity::ActivityItem>, bool)>,
        marks: crate::activity_tab::tests::Held,
    }

    impl BuildHost {
        /// Build's row as the person has it: kept unread, or seen.
        fn has(&self, kept_unread: bool) {
            let mut host = self.rows.lock().unwrap();
            let row = &mut host.0[1];
            (row.seen, row.kept_unread, row.archived) = (!kept_unread, kept_unread, false);
            host.1 = false;
        }
    }

    /// A window on Activity, whose host lists a stopped agent and pin Build's changes (1), and
    /// says what is new of its pins as the daemon does, whatever the search.
    fn build_in_activity(name: &str) -> (WindowHandle<ArmadaApp>, mpsc::Receiver<Request>, Arc<BuildHost>, crate::test_dir::TestDir) {
        use crate::activity_tab::tests::{activity_answer, item, let_go, window_on_host};
        use olo_armada_proto::activity::{ActivityItem, ActivityKind, ActivityTarget, ActivityWording};
        let changed = ActivityWording::PinChanged { title: "Build".into(), last: String::new(), multiple: false };
        let row = ActivityItem { kind: ActivityKind::Pin, target: ActivityTarget::Pin { name: "build".into() }, wording: Some(Box::new(changed)), line: "Build changed".into(), seen: true, ..item(1) };
        let stopped = ActivityItem { by: Some("b-2".into()), line: "b-2 stopped".into(), seen: true, ..item(2) };
        let host = Arc::new(BuildHost { rows: std::sync::Mutex::new((vec![stopped, row], false)), marks: Default::default() });
        let on_host = host.clone();
        let (window, asked, dir) = window_on_host(name, move |request| {
            if matches!(request, Request::ActivityMark { .. }) {
                let_go(&on_host.marks);
            }
            let mut host = on_host.rows.lock().unwrap();
            let (rows, looked) = &mut *host;
            let mut answer = activity_answer(request, rows).unwrap_or(ResponseData::Ok);
            let row = &rows[1];
            match (request, &mut answer) {
                (Request::ActivityMark { seqs, unread, .. }, _) if seqs.contains(&row.seq) => *looked = unread.is_none() && row.kept_unread,
                (_, ResponseData::Activity(page)) if !row.seen && !row.archived && !*looked => page.pins_new = vec![unseen("build", false, row.seq).1],
                _ => {}
            }
            Ok(answer)
        });
        ask(&window, |app, cx| {
            cx.headless_active(true);
            app.pins_pane.moments = Some(VecDeque::new());
            app.pins_came(vec![pin("build", "Build", false, text_block("It is done"), Value::Null, 1)], cx);
        });
        (window, asked, host, dir)
    }

    /// The person on Activity, `query` typed there, once the host's list for it has come.
    fn search_activity(window: &WindowHandle<ArmadaApp>, query: &'static str) {
        ask(window, move |app, cx| {
            app.pins_pane.moments = Some(VecDeque::new());
            app.message(Msg::SelectTab(MainTab::Activity.index()), cx);
            app.activity_search_for(query.into(), cx);
        });
        list_again(window);
    }

    /// Activity's list asked for again, as Refresh does, and here.
    fn list_again(window: &WindowHandle<ArmadaApp>) {
        ask(window, |app, cx| app.message(Msg::Activity(crate::activity_tab::ActivityMsg::Ask), cx));
        olo_kit::lint::until_drawn(window, "the list again", |app, _| !app.activity.asking && !app.activity.again);
    }

    /// Wait for both the Agent Pins badge and its explanation.
    fn sidebar_change(window: &WindowHandle<ArmadaApp>, changed: bool, when: &str) {
        let said = changed.then(|| olo_kit::words::count(1, "1 pin changed since you last looked", "{n} pins changed since you last looked"));
        olo_kit::lint::until_drawn(window, when, move |app, _| {
            let (badges, tips) = app.tab_badges();
            badges[2].as_ref().map(|(n, _)| n.as_ref()) == changed.then_some("1") && tips[2].as_ref().map(|tip| tip.as_ref()) == said.as_deref()
        });
    }

    #[test]
    fn a_pin_seen_on_activity_loses_its_dot_until_the_next_change() {
        use crate::activity_tab::tests::hold;
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, host, _dir) = build_in_activity("pin-row-seen");
        hold(&host.marks, true);
        host.rows.lock().unwrap().0[1].seen = false;
        ask(&window, |app, cx| app.message(Msg::Activity(crate::activity_tab::ActivityMsg::Ask), cx));
        olo_kit::lint::until_drawn(&window, "Build on the Activity page", |app, _| app.activity.items.iter().any(|i| i.seq == 1 && app.activity_drawn_new(i)));
        ask(&window, |app, cx| {
            assert_eq!(app.activity_unseen(), 0);
            app.message(Msg::SelectTab(MainTab::Board.index()), cx);
        });
        hold(&host.marks, false);
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            if let Request::ActivityMark { seqs, seen, unread, .. } = asked.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).unwrap() {
                assert_eq!((seqs, seen, unread), (vec![1], Some(true), None));
                break;
            }
        }
        sidebar_change(&window, false, "Activity marked the pin seen");
        {
            let mut state = host.rows.lock().unwrap();
            let build = &mut state.0[1];
            build.line = "Build changed again".into();
            build.count = 2;
            build.seen = false;
        }
        ask(&window, |app, cx| app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::PinNews { tree_id: "t".into(), name: "build".into() })), cx));
        sidebar_change(&window, true, "a later change needs its dot");
        let listed = ask(&window, |app, _| (app.activity_unseen(), app.activity.items.iter().any(|i| i.seq == 1 && i.count == 2 && !i.seen)));
        assert_eq!(listed, (1, true));
        // A later change can also arrive while the earlier mark waits.
        // Here the host has already replaced the row before it hears the mark.
        hold(&host.marks, true);
        ask(&window, |app, cx| {
            app.message(Msg::SelectTab(MainTab::Activity.index()), cx);
            assert_eq!(app.activity_unseen(), 0);
            app.message(Msg::SelectTab(MainTab::Board.index()), cx);
        });
        {
            let mut state = host.rows.lock().unwrap();
            let build = &mut state.0[1];
            build.seq = 3;
            build.seqs = vec![3];
            build.line = "A second build".into();
            build.seen = false;
        }
        hold(&host.marks, false);
        olo_kit::lint::until_drawn(&window, "the new change after the earlier mark", |app, _| app.activity_unseen() == 1 && app.activity.items.iter().any(|i| i.seq == 3 && !i.seen));
        sidebar_change(&window, true, "a later change survived the earlier mark");
        window.close();
    }

    /// Mark as Unread of a pin's row in Activity brings the pin's dot and the sidebar's count,
    /// with a search typed or none, though the person has gone to Agent Pins before the host
    /// answers. On screen there a moment, the pin is seen, once: no list brings its dot back
    /// while its row stays unread, and someone else's change does. (Faults caught: no dot and
    /// no count till Refresh or something else happened, and then for a pin the person had
    /// looked at meanwhile.)
    #[test]
    fn a_pin_marked_unread_in_activity_has_its_dot_till_it_is_looked_at() {
        use crate::activity_tab::tests::hold;
        let _lint = olo_kit::lint::Lint::new();
        let (window, asked, host, _dir) = build_in_activity("pin-row-unread");
        let dot = |nodes: &[UiNode]| says(nodes, olo_kit::words::tr("Changed since you last looked"));
        for (query, leaves) in [("", false), ("build", false), ("", true), ("build", true)] {
            let case = format!("search {query:?}, gone to Agent Pins at once: {leaves}");
            host.has(false);
            search_activity(&window, query);
            sidebar_change(&window, false, &case);
            hold(&host.marks, true);
            ask(&window, move |app, cx| {
                app.activity_select(1, cx);
                assert!(app.command("activity.read", cx));
                if leaves {
                    app.message(Msg::SelectTab(MainTab::Pins.index()), cx);
                    assert_eq!(app.tab, MainTab::Pins);
                }
            });
            hold(&host.marks, false);
            sidebar_change(&window, true, &case);
            if !leaves {
                ask(&window, |app, cx| app.message(Msg::SelectTab(MainTab::Pins.index()), cx));
            }
            until_nodes(&window, &case, |nodes| dot(nodes) && ask(&window, |app, _| app.pins_pane.moments.as_ref().unwrap().len()) == 1);
            let _ = asked.try_iter().count();
            ask(&window, |app, cx| {
                let timed = app.pins_pane.moments.as_mut().unwrap().pop_front().expect("Build timed");
                app.message(Msg::Pins(timed), cx);
            });
            let deadline = std::time::Instant::now() + WAIT;
            let looked = loop {
                if let Request::ActivityMark { seqs, seen, unread, .. } = asked.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("the host is told Build was seen") {
                    break (seqs, seen, unread);
                }
            };
            assert_eq!(looked, (vec![1], Some(true), None), "{case}");
            olo_kit::lint::until_drawn(&window, &case, |app, _| app.pins_pane.told_seen.is_empty());
            list_again(&window);
            sidebar_change(&window, false, &case);
            assert!(!dot(&olo_kit::lint::nodes(&window)), "{case}: looked at, and its dot is back");
            assert_eq!(ask(&window, |app, _| app.activity_unseen()), 1, "{case}: looked at on Agent Pins, its row is read");
            host.rows.lock().unwrap().1 = false;
            ask(&window, |app, cx| app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::PinNews { tree_id: "t".into(), name: "build".into() })), cx));
            until_nodes(&window, &case, dot);
        }
        window.close();
    }

    /// A pin kept unread in Activity loses its dot, and the sidebar its count, as its row there
    /// is read: by Mark as Read, of it alone or of all that is listed, though the person has gone
    /// to Agent Pins before the host answers, by opening the row, or by Archive; with a search
    /// typed or none. (Fault caught: "1 pin changed since you last looked" till Refresh or
    /// something else happened.)
    #[test]
    fn a_pin_read_in_activity_has_its_dot_no_longer() {
        use crate::activity_tab::{ActivityMsg, tests::hold};
        let _lint = olo_kit::lint::Lint::new();
        let (window, _asked, host, _dir) = build_in_activity("pin-row-read");
        for query in ["", "build"] {
            for way in ["Mark as Read", "Mark as Read, gone to Agent Pins at once", "Select All, Mark as Read", "opened", "Archive"] {
                let case = format!("search {query:?}, {way}");
                host.has(true);
                search_activity(&window, query);
                sidebar_change(&window, true, &case);
                hold(&host.marks, true);
                ask(&window, move |app, cx| {
                    app.activity_select(1, cx);
                    match way {
                        "Select All, Mark as Read" => {
                            app.activity_select_all(cx);
                            assert!(app.command("activity.read", cx));
                        }
                        "opened" => {
                            let row = app.activity.items.iter().position(|i| i.seq == 1).expect("Build's row");
                            app.message(Msg::Activity(ActivityMsg::Opened(row)), cx);
                        }
                        "Archive" => assert!(app.command("activity.archive", cx)),
                        _ => assert!(app.command("activity.read", cx)),
                    }
                    if way.ends_with("at once") {
                        app.message(Msg::SelectTab(MainTab::Pins.index()), cx);
                    }
                });
                hold(&host.marks, false);
                sidebar_change(&window, false, &case);
                until_nodes(&window, &case, |nodes| !says(nodes, olo_kit::words::tr("Changed since you last looked")));
            }
        }
        window.close();
    }

    /// Where a node is in the board's view, from its top: its top and its foot; and how tall
    /// the view is.
    fn in_view(window: &WindowHandle<ArmadaApp>, n: &UiNode) -> (f32, f32, f32) {
        let view = ask(window, |app, _| app.pins_pane.scroll.bounds());
        let top = n.y - f32::from(view.origin.y);
        (top, top + n.height, f32::from(view.size.height))
    }

    /// A link to a section of a folded pin, followed: the pin and the section open for the
    /// person on their host, and for nobody else, and the section is in view: in the middle
    /// where it fits, from its title where it is taller than the board's view. Opened from the
    /// keyboard, the section's latch has the keyboard, so Space folds it again. Faults caught:
    /// the link going to the pin alone, its section left folded; a fold sent for everyone; the
    /// title of a long section left above the view; the keyboard left on the link behind.
    #[test]
    fn a_link_to_a_folded_section_opens_it_for_the_person_and_shows_it() {
        let dir = host_dir("pin-link-section");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let start = serde_json::json!({ "type": "column", "children": [text_block("Read [the paper](pin:print#paper) and [the ink](pin:print#ink)."), lines("Start", 60)] });
        let print = folded_pin("print", "Print", serde_json::json!([folded_section("paper", "Paper", lines("Sheet", 4)), folded_section("ink", "Ink", lines("Drop", 80)), lines("End", 40)]), 2);
        let pins = stacked(vec![pin("start", "Start", false, start, Value::Null, 1), print]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let nodes = until_nodes(&window, "the links", |nodes| !named(nodes, "Link", "the paper").is_empty());
        click_node(&window, named(&nodes, "Link", "the paper")[0]);
        let latch = |nodes: &[UiNode], name: &str| named(nodes, "DisclosureTriangle", name).first().map(|n| (*n).clone());
        let label = |nodes: &[UiNode], words: &str| named(nodes, "Label", words).first().map(|n| (*n).clone());
        // (The section, from its title to its last line, in the middle of the view.)
        until_nodes(&window, "Paper open in the middle of the board", |nodes| {
            let (Some(title), Some(last)) = (latch(nodes, "Paper"), label(nodes, "Sheet 4")) else { return false };
            let ((top, _, view), (_, foot, _)) = (in_view(&window, &title), in_view(&window, &last));
            ((top + foot) / 2.0 - view / 2.0).abs() < 12.0
        });
        let print = vec!["print".to_owned()];
        let mut opened = [next_fold(&asked), next_fold(&asked)];
        opened.sort();
        assert_eq!(opened, [(print.clone(), Some(false), Vec::new(), true, Vec::new()), (print.clone(), Some(false), vec!["paper".to_owned()], true, Vec::new())]);

        // (By the keyboard, and to a section taller than the view.)
        let mut tabs = 0;
        while !named(&olo_kit::lint::nodes(&window), "Link", "the ink").first().is_some_and(|n| n.focused) {
            assert!(tabs < 60, "Tab never reached the link");
            ask(&window, |_, cx| cx.headless_key("tab")).recv_timeout(WAIT).expect("the display thread takes the key");
            ask(&window, |_, _| ());
            tabs += 1;
        }
        ask(&window, |_, cx| cx.headless_key("enter")).recv_timeout(WAIT).expect("the display thread takes the key");
        until_nodes(&window, "Ink from its title, its latch with the keyboard", |nodes| {
            let (Some(title), Some(_)) = (latch(nodes, "Ink"), label(nodes, "Drop 80")) else { return false };
            title.focused && (4.0..16.0).contains(&in_view(&window, &title).0)
        });
        assert_eq!(next_fold(&asked), (print.clone(), Some(false), vec!["ink".to_owned()], true, Vec::new()), "the pin, open already, left as it is");
        ask(&window, |_, cx| cx.headless_key("space")).recv_timeout(WAIT).expect("the display thread takes the key");
        assert_eq!(next_fold(&asked), (print, Some(true), vec!["ink".to_owned()], true, Vec::new()));
        window.close();
    }

    /// On a host that keeps no person's own folds, what a link or Find opens is open in this
    /// window alone, and the person's latch folds the pin for everyone as it always has. Faults
    /// caught: a pin opened for the whole project because one person followed a link, or closed
    /// Find on it; one opened so that its latch can't fold again; a section or a pin its agent
    /// took off and made again, folded, coming up open.
    #[test]
    fn a_link_and_find_open_nothing_for_everyone_on_an_older_host() {
        let dir = host_dir("pin-link-older");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let start = serde_json::json!({ "type": "column", "children": [text_block("Read [the paper](pin:print#paper).")] });
        let print = folded_pin("print", "Print", serde_json::json!([folded_section("paper", "Paper", text_block("A4"))]), 2);
        let notes = folded_pin("notes", "Notes", serde_json::json!([folded_section("calls", "Calls", text_block("Refund paid"))]), 3);
        let bare = folded_pin("print", "Print", serde_json::json!([text_block("Ask Bo")]), 4);
        let of = |print: Option<&PinInfo>| stacked([Some(&pin("start", "Start", false, start.clone(), Value::Null, 1)), print, Some(&notes)].into_iter().flatten().cloned().collect());
        let (pins, again) = (of(Some(&print)), [of(Some(&bare)), of(Some(&print)), of(None), of(Some(&print))]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| {
            let mut app = board_host(cx, Vec::new(), Vec::new(), conn);
            app.status = Some(olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_BOARD - 1, ..crate::projects::test_host::status(true) });
            app.pins_came(pins, cx);
            app
        });
        let nodes = until_nodes(&window, "the link", |nodes| !named(nodes, "Link", "the paper").is_empty());
        click_node(&window, named(&nodes, "Link", "the paper")[0]);
        until_nodes(&window, "Paper open", |nodes| says(nodes, "A4"));
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "refund");
        until_nodes(&window, "Notes held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Refund paid"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        let nodes = until_nodes(&window, "both left open", |nodes| says(nodes, "A4") && says(nodes, "Refund paid") && named(nodes, "TextInput", "Find in Pins").is_empty());
        click_node(&window, named(&nodes, "DisclosureTriangle", "Notes")[0]);
        until_nodes(&window, "Notes folded by its latch", |nodes| says(nodes, "A4") && !says(nodes, "Refund paid"));
        // (The first the host hears of: nothing was told of the link, nor of Find.)
        assert_eq!(next_fold(&asked), (vec!["notes".to_owned()], Some(true), Vec::new(), false, Vec::new()));
        // (Its section taken off and put back; then the pin.)
        let [no_paper, paper, gone, made] = again;
        let come = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            })
        };
        come(no_paper);
        until_nodes(&window, "Print open, with no section", |nodes| says(nodes, "Ask Bo") && !says(nodes, "A4"));
        come(paper);
        until_nodes(&window, "Print open, Paper folded", |nodes| !named(nodes, "DisclosureTriangle", "Paper").is_empty() && !says(nodes, "A4"));
        come(gone);
        until_nodes(&window, "no Print", |nodes| named(nodes, "Group", "Print").is_empty());
        come(made);
        until_nodes(&window, "Print folded", |nodes| !named(nodes, "Group", "Print").is_empty() && named(nodes, "DisclosureTriangle", "Paper").is_empty());

        // (A list with no name, which is kept by its place, taken off, and another put there.)
        let jobs = |last: Value| vec![pin("jobs", "Jobs", false, serde_json::json!({ "type": "column", "children": [text_block("Today"), last] }), Value::Null, 5)];
        let list = |first: &str, second: &str| serde_json::json!({ "type": "list", "show": 1, "items": [first, second] });
        come(jobs(list("Print the plan", "Fold the map")));
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar again", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "fold the");
        until_nodes(&window, "the list held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Fold the map"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        until_nodes(&window, "the list left open", |nodes| says(nodes, "Fold the map") && named(nodes, "TextInput", "Find in Pins").is_empty());
        come(jobs(text_block("Nothing to do")));
        until_nodes(&window, "no list", |nodes| says(nodes, "Nothing to do"));
        come(jobs(list("Cut the card", "Glue the box")));
        let nodes = until_nodes(&window, "the other list", |nodes| says(nodes, "Cut the card"));
        assert!(!says(&nodes, "Glue the box"), "a list came up open since another was, where it is");
        window.close();
    }

    /// An agent changes a pin while Find is on a match in it, one Find holds open. Its words
    /// gone, Find is on none: the pin stays open and the board where it was, until the person
    /// steps on, from where the match was; its words back, Find is on it again. Its words moved
    /// to another section have gone too, and that section stays folded. Closed with none, Find
    /// leaves open what it held. Faults caught: the board jumping to another pin under the
    /// person as an agent writes, the pin they read folding by itself, a section they folded
    /// opening by itself, a step that starts again from the first match, a pin left open behind
    /// Find or, closed on, folded; the words of a pin kept as found after a change in the same
    /// millisecond.
    #[test]
    fn find_waits_where_its_match_was_when_a_pin_changes_under_it() {
        let dir = host_dir("pin-find-lost");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let board = |beta: PinInfo| {
            let long = |name: &str, title: &str, words: &str| pin(name, title, false, serde_json::json!({ "type": "column", "children": [lines(title, 50), text_block(words)] }), Value::Null, 1);
            stacked(vec![long("alpha", "Alpha", "Refund April"), beta, long("gamma", "Gamma", "Refund June"), long("delta", "Delta", "Refund July")])
        };
        let beta = |words: &str, stamp: i64| folded_pin("beta", "Beta", serde_json::json!([text_block(words)]), stamp);
        let pins = board(beta("Refund May", 1));
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Beta").is_empty());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "refund");
        until_nodes(&window, "the first", |nodes| says(nodes, "1 of 4"));
        find_next(&window);
        let offset = || ask(&window, |app, _| app.pins_pane.scroll.offset().y);
        let seen = |nodes: &[UiNode], words: &str| {
            named(nodes, "Label", words).first().is_some_and(|n| {
                let (top, foot, view) = in_view(&window, n);
                top >= 0.0 && foot <= view
            })
        };
        until_nodes(&window, "Beta held open, in view", |nodes| says(nodes, "2 of 4") && seen(nodes, "Refund May"));
        let at = offset();
        assert!(at < px(0.0), "nothing to scroll, or the case tests nothing");
        let come = |beta: PinInfo| {
            let pins = board(beta);
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            });
        };
        let changes = |words: &str, stamp: i64| come(beta(words, stamp));
        // (In the millisecond it was first set.)
        changes("Paid in May", 1);
        until_nodes(&window, "no match, Beta open", |nodes| says(nodes, "3 found") && seen(nodes, "Paid in May"));
        assert_eq!(offset(), at, "the board moved as the match went");
        changes("Refund May", 3);
        until_nodes(&window, "the match again", |nodes| says(nodes, "2 of 4") && seen(nodes, "Refund May"));
        assert_eq!(offset(), at, "the board moved as the match came back");
        changes("Paid in May", 4);
        until_nodes(&window, "no match again", |nodes| says(nodes, "3 found"));
        find_next(&window);
        until_nodes(&window, "the one after it, Beta folded again", |nodes| says(nodes, "2 of 3") && seen(nodes, "Refund June") && !says(nodes, "Paid in May"));

        // (And closed on none: Beta is the person's, open. The host hears of no fold before.)
        changes("Refund May", 5);
        until_nodes(&window, "June still, the third", |nodes| says(nodes, "3 of 4"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Step(true))), cx));
        until_nodes(&window, "Beta held open again", |nodes| says(nodes, "2 of 4") && seen(nodes, "Refund May"));
        changes("Paid in May", 6);
        until_nodes(&window, "no match", |nodes| says(nodes, "3 found"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        assert_eq!(next_fold(&asked), (vec!["beta".to_owned()], Some(false), Vec::new(), true, Vec::new()));
        until_nodes(&window, "Beta left open", |nodes| seen(nodes, "Paid in May"));

        // (From a section that is open to one that is folded.)
        let sections = |open: &str, folded: &str, seq: i64| {
            let open = serde_json::json!({ "type": "section", "id": "open", "title": "To pay", "children": [text_block(open)] });
            pin("beta", "Beta", false, serde_json::json!({ "type": "column", "children": [open, folded_section("folded", "Paid", text_block(folded))] }), Value::Null, seq)
        };
        come(sections("Refund May", "Rent", 7));
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar again", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "refund");
        until_nodes(&window, "the first again", |nodes| says(nodes, "1 of 4"));
        find_next(&window);
        until_nodes(&window, "the one in its section", |nodes| says(nodes, "2 of 4") && seen(nodes, "Refund May"));
        let at = offset();
        come(sections("Rent", "Refund May", 8));
        until_nodes(&window, "on none, the other section folded", |nodes| says(nodes, "4 found") && seen(nodes, "Rent") && !says(nodes, "Refund May"));
        assert_eq!(offset(), at, "the board moved as the match changed sections");
        come(sections("Refund May", "Rent", 9));
        until_nodes(&window, "back in its section, the match again", |nodes| says(nodes, "2 of 4") && seen(nodes, "Refund May"));
        come(sections("Rent", "Refund May", 10));
        until_nodes(&window, "on none again", |nodes| says(nodes, "4 found") && !says(nodes, "Refund May"));
        find_next(&window);
        until_nodes(&window, "gone to, its section held open", |nodes| says(nodes, "2 of 4") && seen(nodes, "Refund May"));
        // Beta disappears as Delta moves above Alpha. Next should
        // continue after Alpha, the last pin before the old match.
        let mut pins = board(beta("Refund May", 11));
        pins.retain(|pin| pin.name != "beta");
        pins.iter_mut().find(|pin| pin.name == "delta").unwrap().place = Some(5.0);
        ask(&window, move |app, cx| {
            app.pins_came(pins, cx);
            cx.invalidate();
        });
        until_nodes(&window, "Beta removed", |nodes| says(nodes, "3 found"));
        find_next(&window);
        until_nodes(&window, "June after Alpha in the new order", |nodes| says(nodes, "3 of 3") && seen(nodes, "Refund June"));
        window.close();
    }

    /// What the person folds over the match Find is on stays folded as the lead puts its pin in
    /// another band and as its agent folds it too, and what only its agent folds over it is held
    /// open. Faults caught: a pin the person closed opened again by a move, and left open as
    /// Find is closed; "1 of 1" said of words an agent has just folded away; a fold the person
    /// made in another app opened here.
    #[test]
    fn find_leaves_the_persons_folds_and_holds_what_an_agent_folds() {
        use olo_armada_proto::pin_board::PinBand;
        let dir = host_dir("pin-find-folds");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let bands = vec![PinBand { name: "Reports".into(), folded: false, folded_by: Default::default() }];
        // (Its agent's folds of the pin and of its section, the person's own of the section.)
        let notes = |pin_folded: bool, section_folded: bool, mine: Option<bool>, band: Option<&str>| {
            let mut notes = folded_pin("notes", "Notes", serde_json::json!([folded_section("calls", "Calls", text_block("Refund paid"))]), 1);
            notes.view["children"][0]["collapsed"] = section_folded.into();
            notes.folds.insert(String::new(), pin_folded);
            if let Some(mine) = mine {
                notes.person_folds.insert("zoe".into(), [("calls".to_owned(), mine)].into());
            }
            notes.band = band.map(Into::into);
            vec![notes]
        };
        let pins = notes(true, true, None, None);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, bands, conn));
        let changes = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            })
        };
        let find = || {
            ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
            until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
            type_find(&window, "refund");
            until_nodes(&window, "held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Refund paid"))
        };
        let folded = |nodes: &[UiNode], name: &str| named(nodes, "DisclosureTriangle", name).first().is_some_and(|n| n.checked == Some(false));
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Notes").is_empty());
        let nodes = find();
        click_node(&window, named(&nodes, "DisclosureTriangle", "Notes")[0]);
        until_nodes(&window, "folded by its latch", |nodes| !says(nodes, "Refund paid"));
        changes(notes(true, true, None, Some("Reports")));
        let nodes = until_nodes(&window, "in its band", |nodes| !named(nodes, "DisclosureTriangle", "Reports").is_empty() && !named(nodes, "Group", "Notes").is_empty());
        assert!(says(&nodes, "1 of 1") && !says(&nodes, "Refund paid"), "a pin the person folded opened as it moved");
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        until_nodes(&window, "folded still, Find closed", |nodes| named(nodes, "TextInput", "Find in Pins").is_empty() && !says(nodes, "Refund paid"));
        assert!(asked.try_iter().all(|request| !matches!(request, Request::PinFold { .. })), "opened for the person as Find closed");

        // (Open, and folded by its agent: its section, then all of it.)
        changes(notes(false, false, None, Some("Reports")));
        find();
        changes(notes(false, true, None, Some("Reports")));
        until_nodes(&window, "its section held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Refund paid") && !folded(nodes, "Calls"));
        changes(notes(true, true, None, Some("Reports")));
        let nodes = until_nodes(&window, "its pin held open too", |nodes| says(nodes, "1 of 1") && says(nodes, "Refund paid"));
        click_node(&window, named(&nodes, "DisclosureTriangle", "Calls")[0]);
        until_nodes(&window, "its section folded by its latch", |nodes| !says(nodes, "Refund paid") && !named(nodes, "DisclosureTriangle", "Calls").is_empty());
        changes(notes(false, true, None, Some("Reports")));
        let nodes = until_nodes(&window, "changed again", |nodes| says(nodes, "1 of 1") && !named(nodes, "DisclosureTriangle", "Calls").is_empty());
        assert!(!says(&nodes, "Refund paid"), "a section the person folded opened as its agent changed the pin");

        // (Folded by the person in another app while it was drawn here.)
        changes(notes(false, false, None, Some("Reports")));
        until_nodes(&window, "open again", |nodes| says(nodes, "Refund paid"));
        changes(notes(false, true, Some(true), Some("Reports")));
        until_nodes(&window, "folded as they have it", |nodes| says(nodes, "1 of 1") && !says(nodes, "Refund paid"));

        // (Its band folded by someone else while it is drawn.)
        changes(notes(false, false, None, Some("Reports")));
        until_nodes(&window, "open once more", |nodes| says(nodes, "Refund paid"));
        let pins = notes(false, false, None, Some("Reports"));
        ask(&window, move |app, cx| {
            app.pin_bands = vec![PinBand { name: "Reports".into(), folded: true, folded_by: [("kim".to_owned(), true)].into() }];
            app.pins_came(pins, cx);
            cx.invalidate();
        });
        until_nodes(&window, "its band held open", |nodes| {
            says(nodes, "1 of 1") && says(nodes, "Refund paid") && !folded(nodes, "Reports") && !named(nodes, "DisclosureTriangle", "Reports").is_empty()
        });

        // (Its agent folds its section just after the person folds one of another pin: nothing
        // is drawn between the two.)
        let other = || {
            pin(
                "other",
                "Other",
                false,
                serde_json::json!({ "type": "column", "children": [serde_json::json!({ "type": "section", "id": "log", "title": "Log", "children": [text_block("Quiet")] })] }),
                Value::Null,
                2,
            )
        };
        let with_other = |section_folded: bool| [notes(false, section_folded, None, Some("Reports")), vec![other()]].concat();
        changes(with_other(false));
        until_nodes(&window, "both pins", |nodes| says(nodes, "Refund paid") && says(nodes, "Quiet"));
        let pins = with_other(true);
        ask(&window, move |app, cx| {
            app.message(Msg::Pins(PinsMsg::FoldSection("other".into(), "log".into(), true)), cx);
            app.pins_came(pins, cx);
            cx.invalidate();
        });
        until_nodes(&window, "its section held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Refund paid") && !folded(nodes, "Calls"));
        window.close();
    }

    /// Find finds what the app draws, and shows it: a link to a pin there isn't by its writing,
    /// till there is; a line far down a command, brought into view in it, and a word far along
    /// one; a file at the pin's foot. Faults caught: a link's words kept as they were gathered
    /// when the pin it goes to is taken away or comes, that pin named in the text or in the data;
    /// a match counted and never marked or scrolled to, or left past the well's edge.
    #[test]
    fn find_follows_what_is_drawn_of_links_commands_and_files() {
        let command = (1..=60).map(|i| if i == 30 { format!("echo {i}.{} finch", " and on".repeat(60)) } else { format!("echo {i}.") }).collect::<Vec<_>>().join("\n");
        let view = serde_json::json!({ "type": "column", "children": [text_block("See [the paper](pin:print)."), { "type": "command", "command": command }, lines("Step", 60)] });
        let mut start = pin("start", "Start", false, view, Value::Null, 1);
        start.files = vec![olo_armada_proto::PinFile {
            key: "log".into(),
            item_id: "i-log".into(),
            name: "log.txt".into(),
            size: 4,
            sha256: String::new(),
            note: "The night’s log".into(),
            at_ms: 1,
            by: "b-x".into(),
        }];
        let print = pin("print", "Print", false, text_block("A4"), Value::Null, 2);
        let bound = pin("bound", "Bound", false, text_block("Or [the flyer]({{to}})."), serde_json::json!({ "to": "pin:print" }), 3);
        let (alone, both) = (vec![start.clone(), bound.clone()], vec![start, bound, print]);
        let first = alone.clone();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| on_pins(first, None, cx));
        let find = |words: &'static str| {
            ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
            until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
            type_find(&window, words);
        };
        let come = |pins: &[PinInfo]| {
            let pins = pins.to_vec();
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            })
        };
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Start").is_empty());
        find("](pin:print)");
        until_nodes(&window, "the links as written", |nodes| says(nodes, "1 of 2"));
        come(&both);
        until_nodes(&window, "links, their writing nowhere", |nodes| says(nodes, "Not found") && !named(nodes, "Link", "the paper").is_empty() && !named(nodes, "Link", "the flyer").is_empty());
        come(&alone);
        until_nodes(&window, "as written again", |nodes| says(nodes, "1 of 2") && named(nodes, "Link", "the paper").is_empty() && named(nodes, "Link", "the flyer").is_empty());

        find("echo 50.");
        until_nodes(&window, "the command's line, in view in its well", |nodes| {
            let copy = named(nodes, "Button", "Copy").first().map(|n| n.y + n.height);
            says(nodes, "1 of 1") && named(nodes, "Label", "echo 50.").first().zip(copy).is_some_and(|(n, top)| n.y > top && n.y < top + COMMAND_ROWS as f32 * m::LABEL_ROW)
        });
        find("finch");
        until_nodes(&window, "the word at the end of a long line, in view in its well", |nodes| {
            // (The longest of its lines: the word is the last of what the well scrolls across.)
            let (at, view, end) = ask(&window, |app, _| {
                let kept = app.pins_pane.commands.values().next().expect("the command");
                (-f32::from(kept.scroll.offset().x), f32::from(kept.scroll.bounds().size.width), m::TIGHT + kept.measured.expect("measured").1)
            });
            says(nodes, "1 of 1") && end > 2.0 * view && at + view >= end && at < end - 60.0
        });
        find("night");
        until_nodes(&window, "the file at the foot, in view", |nodes| {
            says(nodes, "1 of 1")
                && named(nodes, "Label", "log.txt").first().is_some_and(|n| {
                    let (top, foot, view) = in_view(&window, n);
                    top > 0.0 && foot < view
                })
        });
        window.close();
    }

    /// The match Find is on stays in sight as an agent moves what it is in: a list's item
    /// Find holds open as its pin is put in another band, and one drawn that its list then
    /// grows past Show More; and the board stays where it was. What the person folds over it
    /// stays folded. Faults caught: the list folding under the person as the lead puts the pin
    /// in a band; "1 of 1" said of words that have gone behind Show More; a list the person
    /// folded opened again by its agent's next change; two lists open for one match.
    #[test]
    fn find_keeps_its_match_in_sight_as_its_pin_moves_and_its_list_grows() {
        use olo_armada_proto::pin_board::PinBand;
        let dir = host_dir("pin-find-list");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let bands = vec![PinBand { name: "Reports".into(), folded: true, folded_by: Default::default() }];
        let calls = |items: &[&str], band: Option<&str>| {
            let list = serde_json::json!({ "type": "list", "id": "calls", "show": 2, "items": items });
            let mut calls = pin("calls", "Calls", false, serde_json::json!({ "type": "column", "children": [lines("Call", 4), list] }), Value::Null, 1);
            calls.band = band.map(Into::into);
            vec![calls]
        };
        let pins = calls(&["Ask Ana", "Ask Bo", "Refund paid"], None);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, bands, conn));
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Calls").is_empty());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "refund");
        until_nodes(&window, "the list held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Refund paid"));
        let changes = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            })
        };
        let offset = || ask(&window, |app, _| app.pins_pane.scroll.offset().y);
        let at = offset();
        changes(calls(&["Ask Ana", "Ask Bo", "Refund paid"], Some("Reports")));
        until_nodes(&window, "in its band, held open with its list", |nodes| !named(nodes, "DisclosureTriangle", "Reports").is_empty() && says(nodes, "1 of 1") && says(nodes, "Refund paid"));

        // (Drawn with nothing over it, then past the end of what its list shows.)
        changes(calls(&["Refund paid", "Ask Ana", "Ask Bo"], Some("Reports")));
        find_next(&window);
        until_nodes(&window, "the match first in its list, which is folded", |nodes| says(nodes, "Refund paid") && !says(nodes, "Ask Bo"));
        changes(calls(&["Ask Cy", "Ask Ana", "Refund paid", "Ask Bo"], Some("Reports")));
        let nodes = until_nodes(&window, "its list held open for it", |nodes| says(nodes, "1 of 1") && says(nodes, "Refund paid") && says(nodes, "Ask Cy"));
        assert_eq!(offset(), at, "the board moved as the list grew");
        let latch = nodes.iter().find(|n| n.role == "DisclosureTriangle" && n.name.as_deref().is_some_and(|t| t.starts_with("Show "))).expect("the list's latch");
        click_node(&window, latch);
        until_nodes(&window, "folded by its latch", |nodes| !says(nodes, "Refund paid"));
        changes(calls(&["Ask Di", "Ask Cy", "Ask Ana", "Refund paid", "Ask Bo"], Some("Reports")));
        let nodes = until_nodes(&window, "the list grown again", |nodes| says(nodes, "Ask Di"));
        assert!(!says(&nodes, "Refund paid"), "a list the person folded opened by itself");

        // (Two that say the same change places: held is the one the match is in now.)
        let list = |id: &str| serde_json::json!({ "type": "list", "id": id, "show": 1, "items": [format!("Call {id}"), "Refund paid", format!("Ask {id}")] });
        let two = |first: &str, second: &str| vec![pin("calls", "Calls", false, serde_json::json!({ "type": "column", "children": [list(first), list(second)] }), Value::Null, 1)];
        changes(two("ana", "bo"));
        find_next(&window);
        until_nodes(&window, "the second of them held open", |nodes| says(nodes, "2 of 2") && says(nodes, "Ask bo") && !says(nodes, "Ask ana"));
        changes(two("bo", "ana"));
        until_nodes(&window, "the one now second, alone", |nodes| says(nodes, "2 of 2") && says(nodes, "Ask ana") && !says(nodes, "Ask bo"));

        // (Lists with no name, kept by their places: one put ahead of the one held open, and once
        // Find is closed on that, another ahead of both.)
        let unnamed = |who: &[&str]| {
            let list = |who: &&str| serde_json::json!({ "type": "list", "show": 1, "items": [format!("Call {who}"), format!("Ask {who}")] });
            vec![pin("calls", "Calls", false, serde_json::json!({ "type": "column", "children": who.iter().map(list).collect::<Vec<_>>() }), Value::Null, 1)]
        };
        changes(unnamed(&["ana"]));
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        type_find(&window, "ask ana");
        until_nodes(&window, "Ana's held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Ask ana"));
        changes(unnamed(&["bo", "ana"]));
        until_nodes(&window, "Ana's alone, after Bo's", |nodes| says(nodes, "1 of 1") && says(nodes, "Call bo") && says(nodes, "Ask ana") && !says(nodes, "Ask bo"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        until_nodes(&window, "Ana's left open", |nodes| named(nodes, "TextInput", "Find in Pins").is_empty() && says(nodes, "Ask ana"));
        changes(unnamed(&["cy", "bo", "ana"]));
        let nodes = until_nodes(&window, "Cy's ahead of them", |nodes| says(nodes, "Call cy"));
        assert!(says(&nodes, "Ask ana") && !says(&nodes, "Ask bo") && !says(&nodes, "Ask cy"), "the lists open aren't the one the person opened");
        window.close();
    }

    /// What Find counts is what the page draws, with a section folded and open: what stands after
    /// a long section shows while that is folded, and past all a pin may draw once it is open; a
    /// file only that section places is at the pin's foot, with its own note, while it is folded.
    /// Faults caught: words on the page not found, their pin's blocks spent on those in a folded
    /// section; a file found by a note that isn't drawn, and not by the one that is.
    #[test]
    fn find_counts_a_folded_section_as_the_page_does() {
        let nights = serde_json::json!({ "type": "column", "children": [folded_section("nights", "Nights", lines("Night", 397)), text_block("Finch at last")] });
        let log = pin("log", "Log", false, nights, Value::Null, 1);
        let mut maps = pin(
            "maps",
            "Maps",
            false,
            serde_json::json!({ "type": "column", "children": [folded_section("old", "Old", serde_json::json!({ "type": "file", "file": "map", "note": "Robin" }))] }),
            Value::Null,
            2,
        );
        maps.files =
            vec![serde_json::from_value(serde_json::json!({ "key": "map", "item_id": "i-map", "name": "map.pdf", "size": 4, "sha256": "", "note": "Finch map", "at_ms": 1, "by": "b-x" })).unwrap()];
        let pins = stacked(vec![log, maps]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| on_pins(pins, None, cx));
        let find = |words: &'static str| {
            ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
            until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
            type_find(&window, words);
        };
        until_nodes(&window, "the pins", |nodes| says(nodes, "Finch at last") && says(nodes, "Finch map"));
        find("finch");
        until_nodes(&window, "both", |nodes| says(nodes, "1 of 2"));
        let latch = |name: &'static str| click_node(&window, named(&until_nodes(&window, name, |nodes| !named(nodes, "DisclosureTriangle", name).is_empty()), "DisclosureTriangle", name)[0]);
        latch("Nights");
        until_nodes(&window, "what stands after it past the page's end", |nodes| says(nodes, "1 found") && says(nodes, "Night 1") && !says(nodes, "Finch at last"));
        latch("Nights");
        until_nodes(&window, "both again", |nodes| says(nodes, "1 of 2") && says(nodes, "Finch at last"));
        find("robin");
        until_nodes(&window, "its section held open, the file in it", |nodes| says(nodes, "1 of 1") && says(nodes, "Robin") && !says(nodes, "Finch map"));
        find("finch map");
        until_nodes(&window, "at the foot", |nodes| says(nodes, "1 of 1") && says(nodes, "Finch map") && !says(nodes, "Robin"));
        window.close();
    }

    /// A grid's row Find is on shows what it was found for, whatever is in its cells: a list's
    /// item past Show More, a line far down a command, a row far down a table, what a folded
    /// section hides. What the
    /// person folds of those stays folded as its agent changes the pin, and Find gone there again
    /// opens it. Closed there, it is left open, in that row alone. Faults caught: a row counted,
    /// its words nowhere on it; a command in it left at its first line; a table in it at a row
    /// with one of the words; a section in a cell that
    /// its latch couldn't fold, as its host knows none there.
    #[test]
    fn find_shows_what_a_grids_row_was_found_for() {
        let dir = host_dir("pin-find-grid");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let command = (1..=60).map(|i| format!("echo {i}.")).collect::<Vec<_>>().join("\n");
        let trays: Vec<[String; 1]> = (1..=40).map(|i| [if i == 1 { "Finch".into() } else { format!("Finch tray {i}.") }]).collect();
        let jobs = |state: &str| {
            let row = |who: &str, cell: Value| serde_json::json!({ "key": who, "cells": [who, cell] });
            let log = |said: &str| folded_section("log", "Log", text_block(said));
            let rows = serde_json::json!([
                row("Ana", serde_json::json!([{ "type": "list", "show": 1, "items": ["Print the plan", "Fold the map"] }])),
                row("Bo", serde_json::json!([{ "type": "command", "command": command }, log("Paper jam")])),
                row("Cy", serde_json::json!([text_block(state), log("No ink")])),
                row("Di", serde_json::json!([{ "type": "table", "columns": ["Tray"], "rows": trays }])),
            ]);
            vec![pin("jobs", "Jobs", false, serde_json::json!({ "type": "grid", "columns": [{ "title": "Who", "width": 60 }, { "title": "Jobs" }], "rows": rows }), Value::Null, 1)]
        };
        let pins = jobs("Quiet");
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let find = |words: &'static str| {
            ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
            until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
            type_find(&window, words);
        };
        let changes = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            })
        };
        let nodes = until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Jobs").is_empty());
        assert!(!says(&nodes, "Fold the map") && !says(&nodes, "Paper jam"), "the cells' folds are open already");
        find("ana fold");
        until_nodes(&window, "the list in Ana's row held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Fold the map"));
        find("echo 50.");
        until_nodes(&window, "the command's line, in view in its well; the list folded again", |nodes| {
            let copy = named(nodes, "Button", "Copy").first().map(|n| n.y + n.height);
            !says(nodes, "Fold the map") && named(nodes, "Label", "echo 50.").first().zip(copy).is_some_and(|(n, top)| n.y > top && n.y < top + COMMAND_ROWS as f32 * m::LABEL_ROW)
        });
        find("finch 40.");
        until_nodes(&window, "the table's row with both words, not its first with one", |nodes| says(nodes, "1 of 1") && says(nodes, "Finch tray 40."));
        find("jam");
        let nodes = until_nodes(&window, "the section in Bo's row held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Paper jam"));
        assert!(!says(&nodes, "No ink"), "the section of that name in another row opened with it");
        click_node(&window, named(&nodes, "DisclosureTriangle", "Log")[0]);
        until_nodes(&window, "folded by its latch", |nodes| !says(nodes, "Paper jam"));
        changes(jobs("Printing"));
        let nodes = until_nodes(&window, "the pin changed", |nodes| says(nodes, "Printing"));
        assert!(says(&nodes, "1 of 1") && !says(&nodes, "Paper jam"), "what the person folded opened as its agent changed the pin");
        find_next(&window);
        until_nodes(&window, "held open again", |nodes| says(nodes, "Paper jam"));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        let nodes = until_nodes(&window, "left open", |nodes| named(nodes, "TextInput", "Find in Pins").is_empty() && says(nodes, "Paper jam"));
        assert!(!says(&nodes, "No ink") && !says(&nodes, "Fold the map"), "more left open than Find was closed on");
        click_node(&window, named(&nodes, "DisclosureTriangle", "Log")[0]);
        until_nodes(&window, "folded again", |nodes| !says(nodes, "Paper jam"));
        assert!(asked.try_iter().all(|request| !matches!(request, Request::PinFold { .. })), "its host was asked to fold what it doesn't know");
        window.close();
    }

    /// A list with no name that shows `who`'s call, and past Show More what is asked of them.
    fn call(who: &str) -> Value {
        serde_json::json!({ "type": "list", "show": 1, "items": [format!("Call {who}"), format!("Ask {who}")] })
    }

    /// What folds in a grid's cell is its row's own: a section folded as it says itself, whatever
    /// is kept of another of that id elsewhere in the pin; and one opened there stays open as its
    /// agent puts a row ahead of it, or writes another word in it. Faults caught: a row's section
    /// folded with the pin's own of that name, which its host keeps; Ana's list opened, and Bo's
    /// folded, as her row came ahead of the one the person had opened.
    #[test]
    fn what_folds_in_a_grids_row_is_the_rows_own() {
        let dir = host_dir("pin-row-folds");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let jobs = |rows: &[(&str, Value)]| {
            let log = |who: &str| serde_json::json!({ "type": "section", "id": "log", "title": format!("Log of {who}"), "children": [text_block(&format!("Done by {who}"))] });
            let rows: Vec<Value> = rows.iter().map(|(who, list)| serde_json::json!({ "key": who, "cells": [[list, log(who)]] })).collect();
            let grid = serde_json::json!({ "type": "grid", "columns": [{ "title": "Jobs" }], "rows": "{{rows}}" });
            let mut jobs = pin("jobs", "Jobs", false, serde_json::json!({ "type": "column", "children": [log("all"), grid] }), serde_json::json!({ "rows": rows }), 1);
            jobs.folds.insert("log".into(), true);
            vec![jobs]
        };
        let pins = jobs(&[("bo", call("bo"))]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let changes = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            })
        };
        let nodes = until_nodes(&window, "the pin", |nodes| says(nodes, "Call bo"));
        assert!(says(&nodes, "Done by bo") && !says(&nodes, "Done by all"), "the row's section is folded as the pin's own is");
        click_node(&window, named(&nodes, "DisclosureTriangle", "Show 1 More")[0]);
        until_nodes(&window, "Bo's list opened", |nodes| says(nodes, "Ask bo"));
        changes(jobs(&[("ana", call("ana")), ("bo", call("bo"))]));
        let nodes = until_nodes(&window, "Ana's row ahead", |nodes| says(nodes, "Call ana"));
        assert!(says(&nodes, "Ask bo") && !says(&nodes, "Ask ana"), "the list open isn't the one the person opened");
        changes(jobs(&[("cy", call("cy")), ("ana", call("ana")), ("bo", serde_json::json!({ "type": "list", "show": 1, "items": ["Called bo", "Ask bo", "Thank bo"] }))]));
        let nodes = until_nodes(&window, "Cy's row ahead, Bo's list another", |nodes| says(nodes, "Call cy") && says(nodes, "Called bo"));
        assert!(says(&nodes, "Thank bo") && !says(&nodes, "Ask ana") && !says(&nodes, "Ask cy"), "the list open isn't the one the person opened");
        window.close();
    }

    /// A list opened in one grid's row is that grid's, whatever another grid of the pin has in a
    /// row of the same key: its words change, or its grid moves down with it, and it is still the
    /// one open; so it is where its host couldn't read the pins in between, and the person went
    /// to another project and came back. Faults caught: the list as it was found in the other
    /// grid, which came open, and the person's folded; the other grid's open after a failed
    /// listing, by its place alone.
    #[test]
    fn a_list_opened_in_one_grid_is_not_the_same_list_in_another() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-two-grids");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let jobs = |first: Value, above: bool| {
            let grid = |list: Value| serde_json::json!({ "type": "grid", "columns": [{ "title": "Jobs" }], "rows": [{ "key": "bo", "cells": [[list]] }] });
            let mut grids = vec![grid(first), grid(call("bo"))];
            if above {
                grids.insert(0, text_block("Two shifts"));
            }
            vec![pin("jobs", "Jobs", false, serde_json::json!({ "type": "column", "children": grids }), Value::Null, 1)]
        };
        let list = |first: &str, last: &str| serde_json::json!({ "type": "list", "show": 1, "items": [first, last] });
        let pins = jobs(call("bo"), false);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let nodes = until_nodes(&window, "both grids", |nodes| named(nodes, "DisclosureTriangle", "Show 1 More").len() == 2);
        click_node(&window, named(&nodes, "DisclosureTriangle", "Show 1 More")[0]);
        until_nodes(&window, "the first's list opened", |nodes| says(nodes, "Ask bo"));
        for (first, last, above, unread) in [("Called bo", "Asked bo", false, false), ("Calling bo", "Asking bo", true, false), ("Rang bo", "Rang off", false, true)] {
            let pins = jobs(list(first, last), above);
            ask(&window, move |app, cx| {
                if unread {
                    app.pins_replaced(Vec::new(), cx);
                    app.set_active_tree(Some("other".into()), cx);
                    app.set_active_tree(Some("t".into()), cx);
                }
                app.pins_came(pins, cx);
                cx.invalidate();
            });
            let nodes = until_nodes(&window, "the first's list changed", |nodes| says(nodes, first));
            assert!(says(&nodes, last) && !says(&nodes, "Ask bo"), "the list open isn't the one the person opened ({first})");
        }
        window.close();
    }

    /// A list opened stays open as its pin's data changes, however much the pin holds before it
    /// that isn't drawn: grids of words in a folded section. Fault caught: folded again by a new
    /// figure elsewhere, the pin given up on before the list was come to.
    #[test]
    fn a_list_opened_after_a_long_folded_section_stays_open() {
        let dir = host_dir("pin-long-before");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let calls = |day: u32| {
            let grid = serde_json::json!({ "type": "grid", "columns": [{}, {}, {}, {}, {}, {}, {}, {}], "rows": "{{rows}}" });
            let long = folded_section("a", "A", serde_json::json!({ "type": "column", "children": vec![grid; 11] }));
            let view = serde_json::json!({ "type": "column", "children": [long, call("ana"), text_block("Day {{day}}")] });
            vec![pin("calls", "Calls", false, view, serde_json::json!({ "rows": vec![vec![7; 8]; 50], "day": day }), 1)]
        };
        let pins = calls(1);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let nodes = until_nodes(&window, "the pin", |nodes| says(nodes, "Day 1"));
        click_node(&window, named(&nodes, "DisclosureTriangle", "Show 1 More")[0]);
        until_nodes(&window, "opened", |nodes| says(nodes, "Ask ana"));
        let pins = calls(2);
        ask(&window, move |app, cx| {
            app.pins_came(pins, cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "the next day", |nodes| says(nodes, "Day 2"));
        assert!(says(&nodes, "Ask ana"), "the list the person opened folded again");
        window.close();
    }

    /// A list Find held open is held no more once it is gone, though Find is then on no match:
    /// another that comes there is folded, and stays so as Find is closed. Fault caught: the
    /// new list held open by the place it came to, and left open for the person.
    #[test]
    fn a_list_that_comes_where_find_held_another_open_is_folded() {
        let dir = host_dir("pin-find-gone");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let calls = |block: Value| vec![pin("calls", "Calls", false, serde_json::json!({ "type": "column", "children": [block] }), Value::Null, 1)];
        let pins = calls(call("ana"));
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let changes = |pins: Vec<PinInfo>| {
            ask(&window, move |app, cx| {
                app.pins_came(pins, cx);
                cx.invalidate();
            })
        };
        until_nodes(&window, "the pin", |nodes| says(nodes, "Call ana"));
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "ask ana");
        until_nodes(&window, "her list held open", |nodes| says(nodes, "1 of 1") && says(nodes, "Ask ana"));
        changes(calls(text_block("Ana called back")));
        until_nodes(&window, "no list, and no match", |nodes| says(nodes, "Not found") && says(nodes, "Ana called back"));
        changes(calls(call("bo")));
        let nodes = until_nodes(&window, "Bo's list", |nodes| says(nodes, "Call bo"));
        assert!(!says(&nodes, "Ask bo"), "a list Find never went to is held open");
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        let nodes = until_nodes(&window, "Find closed", |nodes| named(nodes, "TextInput", "Find in Pins").is_empty());
        assert!(!says(&nodes, "Ask bo"), "left open for the person as Find is closed");
        window.close();
    }

    /// What the person opens of a pin and only this window keeps is its project's: another
    /// project's pin of the same name is folded as its agent has it, and the first's is open
    /// still as the person comes back. Fault caught: a list opened in one project open in the
    /// next, at the same place in a pin of that name.
    #[test]
    fn what_a_window_keeps_open_is_its_projects() {
        let dir = host_dir("pin-folds-project");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let calls = |who: &str| vec![pin("calls", "Calls", false, call(who), Value::Null, 1)];
        let pins = calls("ana");
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        let show = |tree: &'static str, who: &str| {
            let pins = calls(who);
            ask(&window, move |app, cx| {
                app.set_active_tree(Some(tree.into()), cx);
                app.pins_came(pins, cx);
                cx.invalidate();
            });
            let first = format!("Call {who}");
            until_nodes(&window, "the project's pin", |nodes| says(nodes, &first))
        };
        let nodes = until_nodes(&window, "the pin", |nodes| says(nodes, "Call ana"));
        click_node(&window, named(&nodes, "DisclosureTriangle", "Show 1 More")[0]);
        until_nodes(&window, "opened", |nodes| says(nodes, "Ask ana"));
        assert!(!says(&show("other", "bo"), "Ask bo"), "a list the person never opened is open");
        assert!(says(&show("t", "ana"), "Ask ana"), "the list the person opened folded as they came back");
        window.close();
    }

    /// The last link of a pin is one on the page where Find reads it as one, and as it is
    /// written where Find finds it so, whatever its folded sections hold: as many blocks are
    /// read of them all together, and one folded in another's cell is one block there too.
    /// Faults caught: links past what Find reads of a pin spent by the page, which then showed
    /// the last one's address in brackets; and none spent of what stands after such a cell.
    #[test]
    fn the_page_and_find_agree_on_a_pins_last_link() {
        let links = || serde_json::json!({ "type": "column", "children": (0..10).map(|_| text_block(&"[a](pin:late) ".repeat(50))).collect::<Vec<_>>() });
        let last = || text_block("See [the paper](pin:late) last");
        let grid = |rows: Value| serde_json::json!({ "type": "grid", "columns": [{}, {}, {}, {}, {}, {}, {}, {}], "rows": rows });
        let cell = vec![serde_json::json!({ "type": "divider" }); 8];
        let many = serde_json::json!({ "rows": vec![vec![cell; 8]; 50] });
        let late = serde_json::json!({ "type": "column", "children": [
            folded_section("a", "A", grid("{{rows}}".into())),
            folded_section("b", "B", grid("{{rows}}".into())),
            folded_section("c", "C", links()),
            last(),
        ] });
        let held = serde_json::json!({ "type": "column", "children": [grid(serde_json::json!([[folded_section("in", "In", lines("Night", 400))]])), links()] });
        let cells = serde_json::json!({ "type": "column", "children": [folded_section("d", "D", held), last()] });
        let pins = stacked(vec![pin("late", "Late", false, late, many, 1), pin("cells", "Cells", false, cells, Value::Null, 2)]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| on_pins(pins, None, cx));
        let whose = |nodes: &[UiNode], n: &UiNode| ["Late", "Cells"].into_iter().find(|pin| named(nodes, "Group", pin).first().is_some_and(|of| inside(n, of)));
        let nodes = until_nodes(&window, "both pins", |nodes| nodes.iter().filter(|n| n.name.as_deref().is_some_and(|t| t.contains("the paper"))).count() > 1);
        let linked: Vec<_> = named(&nodes, "Link", "the paper").into_iter().map(|n| whose(&nodes, n)).collect();
        assert_eq!(linked, [Some("Late")], "the links on the page");
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "paper](pin");
        until_nodes(&window, "the one that is as it is written", |nodes| says(nodes, "1 of 1"));
        window.close();
    }

    /// A folded section that Find holds open makes the links Find reads of it, though all of it
    /// is drawn: past the last block read of a pin's folded sections, an address is as it is
    /// written, and the link after the section is one. Opened by the person, all of it counts.
    /// Fault caught: one link more on the page than a pin has, in words Find doesn't find.
    #[test]
    fn a_section_find_holds_open_has_the_links_find_reads_of_it() {
        let grid = |rows: Value| serde_json::json!({ "type": "grid", "columns": [{}, {}, {}, {}, {}, {}, {}, {}], "rows": rows });
        let cells = |blocks: usize| {
            let blocks = vec![serde_json::json!({ "type": "divider" }); blocks];
            let cells: Vec<Value> = blocks.chunks(8).map(|cell| cell.into()).collect();
            grid(cells.chunks(8).map(|row| row.into()).collect::<Vec<Value>>().into())
        };
        // (499 links, a column and ten texts; with the grids, 3,999 blocks.)
        let links = (0..10).map(|i| text_block(&"[a](pin:late) ".repeat(50 - usize::from(i == 0)))).collect::<Vec<_>>();
        let late = serde_json::json!({ "type": "column", "children": [
            folded_section("a", "A", serde_json::json!({ "type": "column", "children": links })),
            folded_section("b", "B", cells(3200)),
            folded_section("c", "C", cells(786)),
            { "type": "section", "id": "d", "title": "D", "collapsed": true, "children": [text_block("needle"), text_block("See [the plan](pin:late) first")] },
            text_block("See [the paper](pin:late) last"),
        ] });
        let pins = vec![pin("late", "Late", false, late, Value::Null, 1)];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| on_pins(pins, None, cx));
        let linked = |nodes: &[UiNode]| ["the plan", "the paper"].map(|words| named(nodes, "Link", words).len());
        until_nodes(&window, "the pin", |nodes| linked(nodes) == [0, 1]);
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "needle");
        let nodes = until_nodes(&window, "the section held open", |nodes| says(nodes, "needle") && says(nodes, "the plan"));
        assert_eq!(linked(&nodes), [0, 1], "held open by Find");
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        until_nodes(&window, "opened, its link the pin's last", |nodes| linked(nodes) == [1, 0]);
        window.close();
    }

    /// What comes after a section that Find alone holds open is drawn, and has its links, as if
    /// that were folded, however much is in it: a folded section after it takes as many links as
    /// it would open, and the words after that are there. Faults caught: a link on the page that
    /// Find doesn't read as one, past those a pin has; the end of the pin not drawn while a
    /// match is shown.
    #[test]
    fn what_comes_after_a_section_find_holds_open_is_as_find_reads_it() {
        let dividers = |blocks: usize| serde_json::json!({ "type": "column", "children": vec![serde_json::json!({ "type": "divider" }); blocks] });
        let links = (0..10).map(|_| text_block(&"[a](pin:long) ".repeat(50)));
        let after: Vec<Value> = std::iter::once(dividers(200)).chain(links).collect();
        let long = |blocks: usize| {
            let view = serde_json::json!({ "type": "column", "children": [
                folded_section("a", "A", serde_json::json!({ "type": "column", "children": [text_block("needle"), dividers(blocks)] })),
                folded_section("b", "B", serde_json::json!({ "type": "column", "children": after })),
                text_block("See [the paper](pin:long) last"),
            ] });
            vec![pin("long", "Long", false, view, Value::Null, 1)]
        };
        for blocks in [250, 394] {
            let pins = long(blocks);
            let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| on_pins(pins, None, cx));
            until_nodes(&window, "the pin", |nodes| says(nodes, "See [the paper](pin:long) last"));
            ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
            until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
            type_find(&window, "needle");
            let nodes = until_nodes(&window, "the section held open", |nodes| says(nodes, "1 of 1") && says(nodes, "needle"));
            assert!(
                says(&nodes, "See [the paper](pin:long) last"),
                "after {blocks} blocks held open: {:?}",
                nodes.iter().filter_map(|n| n.name.clone()).filter(|n| n.contains("paper") || n.contains("rest of")).collect::<Vec<_>>()
            );
            window.close();
        }
    }

    /// The app's own words in a grid's cell that come from the pin's data are found, and copied
    /// as text, in the person's language, as they are drawn. Fault caught: found and copied in
    /// English alone, which isn't on the page.
    #[test]
    fn the_apps_words_in_a_grids_data_are_found_and_copied_as_drawn() {
        if !crate::projects::test_host::alone_in("de", "pins::tests::the_apps_words_in_a_grids_data_are_found_and_copied_as_drawn") {
            return;
        }
        let view = serde_json::json!({ "type": "grid", "columns": ["Wer", "Was"], "rows": "{{rows}}" });
        let data = serde_json::json!({ "rows": [["Ana", { "type": "text", "text": "Cancel", "words": "app" }]] });
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| on_pins(vec![pin("p", "P", false, view, data, 1)], None, cx));
        until_nodes(&window, "the pin in German", |nodes| says(nodes, "Abbrechen"));
        let find = |words: &'static str| {
            ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
            until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.focused));
            type_find(&window, words);
        };
        find("abbrechen");
        until_nodes(&window, "found as drawn", |nodes| says(nodes, &olo_kit::tr!("{} of {}", 1, 1)));
        find("cancel");
        until_nodes(&window, "not as written", |nodes| says(nodes, olo_kit::tr!("Not found")));
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::CopyText("p".into())), cx));
        let (tx, rx) = mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| {
            let _ = tx.send(item.and_then(|i| i.text()));
        });
        let copied = rx.recv_timeout(WAIT).expect("the clipboard answers").unwrap_or_default();
        assert!(copied.contains("Abbrechen") && !copied.contains("Cancel"), "{copied}");
        window.close();
    }

    /// Two parts of a pin that say the same: Find goes to each. Fault caught: the second
    /// counted, and the first marked and shown for it.
    #[test]
    fn find_goes_to_the_second_of_two_that_say_the_same() {
        let _lint = olo_kit::lint::Lint::new();
        let log = serde_json::json!({ "type": "column", "children": [text_block("Refund paid"), lines("Call", 60), text_block("Refund paid")] });
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| on_pins(vec![pin("log", "Log", false, log, Value::Null, 1)], None, cx));
        until_nodes(&window, "the pin", |nodes| !named(nodes, "Group", "Log").is_empty());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "refund");
        until_nodes(&window, "the first", |nodes| says(nodes, "1 of 2"));
        find_next(&window);
        until_nodes(&window, "the second, in view", |nodes| {
            says(nodes, "2 of 2")
                && named(nodes, "Label", "Refund paid").last().is_some_and(|n| {
                    let (top, foot, view) = in_view(&window, n);
                    top > 0.0 && foot < view
                })
        });
        window.close();
    }

    fn text_block(words: &str) -> Value {
        serde_json::json!({ "type": "text", "text": words })
    }

    fn folded_section(id: &str, title: &str, child: Value) -> Value {
        serde_json::json!({ "type": "section", "id": id, "title": title, "collapsed": true, "children": [child] })
    }

    /// Pin `name` as the person hasn't seen it, by event `seq`: pinned (`added`), else changed.
    fn unseen(name: &str, added: bool, seq: u64) -> (String, PinNew) {
        (name.to_owned(), PinNew { name: name.to_owned(), added, seqs: vec![seq], counted_to: None })
    }

    /// A pin its agent folds to its title, of the blocks `children`.
    fn folded_pin(name: &str, title: &str, children: Value, seq: i64) -> PinInfo {
        let mut folded = pin(name, title, false, serde_json::json!({ "type": "column", "children": children }), Value::Null, seq);
        folded.folds.insert(String::new(), true);
        folded
    }

    fn type_find(window: &WindowHandle<ArmadaApp>, words: &'static str) {
        ask(window, move |_, cx| cx.headless_text_input(olo_kit::TextInputEvent::Insert(words.into())));
    }

    fn find_next(window: &WindowHandle<ArmadaApp>) {
        ask(window, |app, cx| app.message(Msg::RunCommand("find-again".into()), cx));
    }

    /// What Find holds open for a match (its band, its pin, its section, its list) is folded
    /// again as the person had it when Find goes on, and is theirs only for the match it is
    /// closed on; the window as it was left finds the same one held open. Faults caught: each
    /// pin a typed word passed through opened for the person and told to the host, its
    /// changed dot gone though they never opened it, the first of two items that read the
    /// same opened for the second, a reload back on the first match.
    #[test]
    fn find_holds_a_match_open_and_keeps_only_the_one_it_is_closed_on() {
        use olo_armada_proto::pin_board::PinBand;
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-find-hold");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let band = |name: &str| PinBand { name: name.into(), folded: true, folded_by: Default::default() };
        let bands = vec![band("This Week"), band("Reports")];
        let list = |id: &str, first: &str| serde_json::json!({ "type": "list", "id": id, "show": 1, "items": [first, "Refund paid"] });
        let calls = serde_json::json!([
            { "type": "section", "id": "first", "title": "First", "children": [list("first-calls", "Ask Ana")] },
            folded_section("second", "Second", list("second-calls", "Ask Bo")),
        ]);
        let mut pins = vec![
            folded_pin("choices", "Choices", serde_json::json!([text_block("Ship or wait?")]), 1),
            folded_pin("plan", "Plan", serde_json::json!([folded_section("later", "Later", text_block("Refund the May order"))]), 2),
            folded_pin("calls", "Calls", calls, 3),
        ];
        (pins[1].band, pins[2].band) = (Some("This Week".into()), Some("Reports".into()));
        let open = |left: Option<crate::SavedWindowState>| {
            let (pins, bands, conn) = (pins.clone(), bands.clone(), conn_to(&sock));
            olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| {
                let mut app = board_host_as_left(cx, left, pins, bands, conn);
                app.activity.tree_id = Some("t".into());
                app.pins_pane.seen_for = Some(Duration::ZERO);
                app.pins_pane.marks.extend([unseen("choices", false, 1), unseen("plan", false, 2), unseen("calls", false, 3)]);
                app
            })
        };
        // (Which lists are open, by their latches.)
        let lists = |nodes: &[UiNode]| nodes.iter().filter(|n| n.role == "DisclosureTriangle" && n.name.as_deref().is_some_and(|t| t.starts_with("Show "))).map(|n| n.checked == Some(true)).collect::<Vec<_>>();
        let window = open(None);
        until_nodes(&window, "the board", |nodes| !named(nodes, "DisclosureTriangle", "Reports").is_empty());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "r");
        until_nodes(&window, "Choices held open", |nodes| says(nodes, "Ship or wait?"));
        type_find(&window, "efund");
        let nodes = until_nodes(&window, "Plan held open", |nodes| says(nodes, "1 of 3") && says(nodes, "Refund the May order"));
        assert!(!says(&nodes, "Ship or wait?"), "Choices left open behind Find");
        find_next(&window);
        let nodes = until_nodes(&window, "the first list held open", |nodes| says(nodes, "2 of 3") && says(nodes, "Refund paid"));
        assert!(named(&nodes, "Group", "Plan").is_empty(), "This Week left open behind Find");
        assert_eq!(lists(&nodes), [true], "the first list alone, the second in its folded section");
        find_next(&window);
        let nodes = until_nodes(&window, "the second list held open", |nodes| says(nodes, "3 of 3") && says(nodes, "Ask Bo") && says(nodes, "Refund paid"));
        assert_eq!(lists(&nodes), [false, true], "the second list, and the first folded again");
        let saved = ask(&window, |app, cx| app.save_state(cx)).expect("the window's state");
        window.close();

        let window = open(Some(serde_json::from_str(&saved).unwrap()));
        ask(&window, |_, cx| cx.headless_active(true));
        let nodes = until_nodes(&window, "the match it was left on", |nodes| says(nodes, "3 of 3") && says(nodes, "Ask Bo") && says(nodes, "Refund paid"));
        assert_eq!(lists(&nodes), [false, true], "held open as it was left");
        assert_eq!(ask(&window, |app, _| app.pins_pane.marks.len()), 3, "a pin Find held open counted as looked at");
        ask(&window, |app, cx| app.message(Msg::Pins(PinsMsg::Find(FindMsg::Close)), cx));
        // (Nothing was kept of the others: these are the first the host hears of.)
        let mut kept: Vec<_> = (0..4).map(|_| next_fold(&asked)).collect();
        kept.sort();
        let calls = vec!["calls".to_owned()];
        assert_eq!(
            kept,
            [
                (Vec::new(), Some(false), Vec::new(), true, vec!["Reports".to_owned()]),
                (calls.clone(), Some(false), Vec::new(), true, Vec::new()),
                (calls.clone(), Some(false), vec!["second".to_owned()], true, Vec::new()),
                (calls, Some(false), vec!["second-calls".to_owned()], true, Vec::new()),
            ]
        );
        let nodes = until_nodes(&window, "Calls seen, now it is open for the person", |_| ask(&window, |app, _| app.pins_pane.marks.len()) == 2);
        assert_eq!(lists(&nodes), [false, true], "what Find closed on folded behind it");
        assert_eq!(ask(&window, |app, _| ["choices", "plan"].map(|name| app.pins_pane.marks.contains_key(name))), [true, true], "a pin Find only passed through counted as looked at");
        window.close();
    }

    /// A pin Find holds open is held no more once it is taken away, though its host couldn't read
    /// the pins in between: another put there by its name is folded as it was made. (Fault: with
    /// no pins listed, the one held wasn't known to be gone, and the next came open.)
    #[test]
    fn a_pin_find_held_open_is_let_go_as_it_is_taken_away_after_a_failed_listing() {
        let dir = host_dir("pin-find-gone");
        let sock = dir.join("d.sock");
        let (_asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let plan = |words: &str| folded_pin("plan", "Plan", serde_json::json!([text_block(words)]), 1);
        let notes = || pin("notes", "Notes", false, text_block("Monday"), Value::Null, 2);
        let pins = vec![plan("Refund the May order"), notes()];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins, Vec::new(), conn));
        until_nodes(&window, "the pins", |nodes| says(nodes, "Monday"));
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "refund");
        until_nodes(&window, "Plan held open", |nodes| says(nodes, "Refund the May order"));
        let (without, again) = (vec![notes()], vec![plan("Ship on Friday"), notes()]);
        ask(&window, move |app, cx| {
            app.pins_replaced(Vec::new(), cx);
            app.pins_came(without, cx);
            app.pins_came(again, cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "Plan made again", |nodes| says(nodes, "Monday") && !named(nodes, "DisclosureTriangle", "Plan").is_empty());
        assert!(!says(&nodes, "Ship on Friday"), "the pin made again is held open for the one that was found");
        window.close();
    }

    /// A pin Find holds open: pressing its latch, or its section's, folds that and tells the
    /// host nothing, the next step holding it again; pressing a link in it opens it for the
    /// person. Faults caught: a latch that opens for good what it was pressed to fold, or
    /// does nothing; a pin folded under the person as Find goes on, after they pressed
    /// something in it.
    #[test]
    fn a_press_in_a_pin_find_holds_open_keeps_it_open_and_its_latch_folds_it() {
        let dir = host_dir("pin-find-press");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let pins = vec![folded_pin("plan", "Plan", serde_json::json!([folded_section("later", "Later", text_block("[The Friday build](pin:notes)"))]), 1), pin("notes", "Notes", false, text_block("Monday"), Value::Null, 2)];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1280.0, 800.0), move |cx| board_host(cx, pins.clone(), Vec::new(), conn));
        until_nodes(&window, "the pins", |nodes| !named(nodes, "Group", "Notes").is_empty());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        until_nodes(&window, "the find bar", |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Find in Pins") && n.focused));
        type_find(&window, "friday");
        let held = |nodes: &[UiNode]| !named(nodes, "Link", "The Friday build").is_empty();
        for (latch, left) in [("Later", true), ("Plan", false)] {
            let nodes = until_nodes(&window, "the match held open", held);
            click_node(&window, named(&nodes, "DisclosureTriangle", latch)[0]);
            let nodes = until_nodes(&window, "folded by its latch", |nodes| !held(nodes));
            assert_eq!(!named(&nodes, "DisclosureTriangle", "Later").is_empty(), left, "{latch} pressed: Plan open after it: {left}");
            find_next(&window);
        }
        let nodes = until_nodes(&window, "the match held open again", held);
        click_node(&window, named(&nodes, "Link", "The Friday build")[0]);
        // (The first the host hears of: nothing was told of the latches.)
        let mut kept = [next_fold(&asked), next_fold(&asked)];
        kept.sort();
        let plan = vec!["plan".to_owned()];
        assert_eq!(kept, [(plan.clone(), Some(false), Vec::new(), true, Vec::new()), (plan, Some(false), vec!["later".to_owned()], true, Vec::new())]);
        window.close();
    }
}
