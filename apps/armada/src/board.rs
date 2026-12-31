//! Status (the Status Board until ARMADA-HOST-8 B): what a tree is doing, five ways (Ben,
//! 2026-12-04: "we should support list view, board view (aka kanban), and factory view";
//! the app was Agent Factory then, and the third is the fleet at sea, `fleet.rs`; the
//! fourth, its jobs, is ARMADA-HOST-8 B's, `jobs_view.rs`).
//!
//! - **List**: every entry of the board in one table, in the sections' own order (what
//!   waits on the person first, then what is blocked, what is being done, what is next).
//! - **Board**: a column a section. An entry is moved by dragging it to another column,
//!   or from its menu.
//! - **Fleet**: the agents, terminals and screens as ships, and what passes between them.
//! - **Jobs**: the project's jobs, one of them and its output, and the host's slots and
//!   locks.
//! - **Ports**: where this computer listens for the project's forwards.
//!
//! Under the List and the Board, a pane the person sizes and puts away (the kit's
//! [`olo_kit::widgets::Split`]) has what is selected whole, to read and copy (Ben,
//! 2026-12-08: "the bottom part is the full view of the selected item"); several entries
//! are selected in the List, or in one of the Board's columns, and dismissed together, once
//! the person has said so. At the tab's foot is a message bar (Ben, the same day: "if i
//! select an item … and then type something in the bottom message bar it should provide
//! the context of what i had selected to the agent"): to the selected item's owner, else
//! the project's lead, its message said to be about what is selected there (`SentAbout`:
//! the daemon writes what that is from its own records); in a short tab it gives way to
//! Fleet and Jobs. Items are the agents' to add (`oa board add`); the person's row to add
//! one went, the bar in its place.
//!
//! Everything here is the kit's own: tables in sunken wells, headings on the panel. (It
//! was white rounded cards with pills in them. Ben: "what even are these white cards?")

use olo_kit::{
    MouseMoveEvent, MouseUpEvent, Point,
    widgets::{Segment, SegmentedControl, segmented_width},
};

use olo_armada_proto::{BoardViewShown, SentAbout};

use super::*;
use crate::message_row::{MessageFrom, MessageTo};
use crate::messages::Over;

/// The tab's views, in the order the saved state keeps them by.
pub(super) const VIEWS: [&str; 5] = ["List", "Board", "Fleet", "Jobs", "Ports"];
const WITH_REFRESH: f32 = 244.0;

/// The selected items' pane: as tall as it opens, and the least it is dragged to.
pub(crate) const READER_HEIGHT: f32 = 150.0;
pub(crate) const READER_LEAST: f32 = 64.0;

/// What the selected items' pane holds: each entry's id, when it changed and its line, and
/// whether it was drawn dark. Read again where it is otherwise.
pub(crate) type ReaderHolds = (Vec<(String, i64, String)>, bool);

/// How tall a bottom split pane shows (`pane_h`) and how tall the view above it is
/// (`body_h`) inside `middle_h` points, where the upper view needs at least `rest`.
/// Shared by Status's reader and Activity's preview pane: one pattern, two users.
pub(crate) fn split_heights(split: &olo_kit::widgets::Split, middle_h: f32, rest: f32) -> (f32, f32) {
    let room = (middle_h - m::SPACING).max(0.0);
    let pane_h = split.shown(room, rest);
    let body_h = if !split.gave_way() { room - pane_h } else { middle_h };
    (pane_h, body_h)
}

/// Lay out `upper` over `split`'s resizable lower pane (`pane_h` tall), with the kit's
/// `split_divider` in the gap between them (or at `upper`'s foot when collapsed, to drag it
/// back open). When `split.gave_way()` is true, neither divider nor lower pane is added.
pub(crate) fn split_under(
    split: &olo_kit::widgets::Split,
    pane_h: f32,
    name: &'static str,
    on_change: impl Fn(&(), &mut olo_kit::WindowCx) + 'static,
    upper: Element,
    lower: impl FnOnce(f32) -> Element,
) -> Element {
    let mut middle = div().flex_1().min_h_0().w_full().flex().flex_col().child(div().flex_1().min_h_0().w_full().child(upper));
    if !split.gave_way() {
        // Leave space below the grip for the preview heading. When the pane
        // is closed, keep the grip at the bottom so it can be dragged open.
        let grip_end = if pane_h > 0.0 { m::STACK } else { m::SPACING };
        let divider = olo_kit::widgets::split_divider(split, grip_end, name, on_change);
        let mut under = div().relative().w_full().flex_shrink_0().h(px(m::SPACING + pane_h)).pt(px(m::SPACING)).child(divider);
        if pane_h > 0.0 {
            under = under.child(lower(pane_h));
        }
        middle = middle.child(under);
    }
    middle.into_element()
}

/// How many of the Board's columns go across a page `page_w` wide (the width it is told less
/// [`ArmadaApp::page_insets`]): four, two (two rows of two) where it is narrow, one where it
/// is narrower still.
fn board_across(page_w: f32) -> usize {
    match page_w {
        w if w >= 620.0 => 4,
        w if w >= 300.0 => 2,
        _ => 1,
    }
}

/// Dismiss's words, for `n` selected: a question follows for more than one.
pub(crate) fn dismiss_label(n: usize) -> String {
    // The confirmation depends on how many entries were selected.
    // Russian uses the same grammatical form for 1 and 21.
    if n <= 1 { olo_kit::words::tr("Dismiss Item").to_owned() } else { olo_kit::words::count(n as u64, "Dismiss 1 Item…", "Dismiss {n} Items…") }
}

/// The board's sections in the order they are always shown: what waits on the person,
/// what is blocked, what is being done, what comes next.
pub(crate) const SECTIONS: [BoardSection; 4] = [BoardSection::DecisionsForOwner, BoardSection::BlockedOn, BoardSection::Doing, BoardSection::Next];

/// A section's name where there is little room (a column's heading, a table's cell), in the
/// person's language. (What comes next is "Up Next": "Next" alone is the catalogs' button,
/// "Weiter" in German, and the column read so.)
pub(crate) fn short_label(section: BoardSection) -> &'static str {
    match section {
        BoardSection::DecisionsForOwner => olo_kit::words::tr("Decisions"),
        BoardSection::BlockedOn => olo_kit::words::tr("Blocked"),
        BoardSection::Doing => olo_kit::words::tr("Doing"),
        BoardSection::Next => olo_kit::words::tr("Up Next"),
    }
}

/// The item's menu's words for moving it to `section`: a whole sentence for each, as a
/// section's name in another language may not follow "Move to" unchanged.
pub(super) fn move_label(section: BoardSection) -> &'static str {
    match section {
        BoardSection::DecisionsForOwner => olo_kit::words::tr("Move to Decisions"),
        BoardSection::BlockedOn => olo_kit::words::tr("Move to Blocked"),
        BoardSection::Doing => olo_kit::words::tr("Move to Doing"),
        BoardSection::Next => olo_kit::words::tr("Move to Up Next"),
    }
}

/// Between the parts of the board's line in the tab's head.
const BOARD_LINE_GAP: f32 = 4.0;
/// The amber mark before what waits on the person ([`status_mark_el`]).
const BOARD_MARK: f32 = 8.0;
/// Leave the warning dot's space on every row so the section names line up.
const SECTION_LEFT: f32 = m::CELL_INSET + 12.0;
const SECTION_RIGHT: f32 = 4.0;
/// The most the List's Owner column takes for its longest handle: past it a handle is cut
/// (whole in the reader under the list, and to agents).
const OWNER_MOST: f32 = 180.0;
/// The least the List leaves its items beside a wide Owner.
const ITEM_KEEPS: f32 = 200.0;

/// A part of the board's line in the tab's head.
enum BoardLineWord {
    /// Small and dim: how many items, how many blocked.
    Quiet(String),
    /// What waits on the person: the amber mark, then its words in ink.
    Waits(String),
}

/// Whether `view` shows the board's items (the List and the Board): the tab's head says
/// their count, and the message bar is kept for them.
pub(crate) fn reading_view(view: BoardView) -> bool {
    matches!(view, BoardView::List | BoardView::Board)
}

fn board_items(rows: usize) -> String {
    olo_kit::words::count_keyed("{n} board items", rows as u64, "1 item", "{n} items")
}

/// The board's line of the parts given, each parted from the next by a dot.
fn board_line_words(items: Option<String>, waits: Option<String>, stuck: Option<String>) -> Vec<BoardLineWord> {
    let mut words = Vec::new();
    let after_waits = waits.is_some();
    if let Some(items) = items {
        words.push(BoardLineWord::Quiet(if after_waits || stuck.is_some() { format!("{items} ·") } else { items }));
    }
    if let Some(waits) = waits {
        words.push(BoardLineWord::Waits(waits));
    }
    if let Some(stuck) = stuck {
        words.push(BoardLineWord::Quiet(if after_waits { format!("· {stuck}") } else { stuck }));
    }
    words
}

/// How wide the board's line of `words` is drawn.
fn board_line_width(words: &[BoardLineWord]) -> f32 {
    let text = |t: &str| f32::from(style::text_width(t.to_owned(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
    // (Each child of the line and the gaps between them: what waits is two, the mark and its words.)
    let children: Vec<f32> = words
        .iter()
        .flat_map(|word| match word {
            BoardLineWord::Quiet(t) => vec![text(t)],
            BoardLineWord::Waits(t) => vec![BOARD_MARK, text(t)],
        })
        .collect();
    children.iter().sum::<f32>() + BOARD_LINE_GAP * children.len().saturating_sub(1) as f32
}

/// Which view the Status tab shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BoardView {
    #[default]
    List,
    Board,
    Fleet,
    /// The project's jobs, and one of them ([`crate::jobs_view`]).
    Jobs,
    Ports,
}

impl BoardView {
    pub fn index(self) -> usize {
        self as usize
    }

    pub fn from_index(i: usize) -> BoardView {
        [BoardView::List, BoardView::Board, BoardView::Fleet, BoardView::Jobs, BoardView::Ports].get(i).copied().unwrap_or_default()
    }
}

/// Whom Status's bar writes to ([`ArmadaApp::status_addressed`]).
pub(crate) struct StatusTo {
    pub to: Option<MessageTo>,
    /// The selected item's owner, where it isn't an agent of the project that takes
    /// messages: said, and the message goes to the lead.
    pub not_here: Option<String>,
    /// That owner is the project's, a command (a program the host runs): it takes no
    /// messages.
    pub command: bool,
    /// How many things are selected (entries, a job, slots).
    pub selected: usize,
}

/// What the tab keeps between two drawings of it.
pub struct BoardPane {
    pub view: BoardView,
    /// The list view's table of every entry.
    list: ListModel,
    /// The board view's columns, as [`SECTIONS`] has them.
    columns: [ListModel; 4],
    /// Cached sorted indices into `ArmadaApp::board` for O(1) cell painting without per-cell sorting.
    list_order: Vec<usize>,
    col_orders: [Vec<usize>; 4],
    /// Signature of `ArmadaApp::board`'s `(id, section, updated_at)` used to skip re-sorting.
    order_sig: Option<(usize, u64)>,
    /// The entry being dragged to another column (its id), and where the pointer is.
    drag: Option<(String, Point<Pixels>)>,
    /// The fleet view's own ([`crate::fleet`]).
    pub fleet: crate::fleet::Fleet,
}

impl BoardPane {
    /// The tab's main control, where it has one: the List view's table.
    pub(crate) fn main_list(&self) -> Option<&ListModel> {
        (self.view == BoardView::List).then_some(&self.list)
    }
}

impl Default for BoardPane {
    fn default() -> Self {
        BoardPane {
            view: BoardView::default(),
            list: ListModel::new(true),
            columns: std::array::from_fn(|_| ListModel::new(true)),
            list_order: Vec::new(),
            col_orders: std::array::from_fn(|_| Vec::new()),
            order_sig: None,
            drag: None,
            fleet: Default::default(),
        }
    }
}

#[derive(Clone)]
pub enum BoardMsg {
    View(usize),
    /// The list view's selection changed.
    Selected,
    /// A column's selection changed (the board view).
    SelectedIn(usize),
    /// An entry's menu, at the pointer: a row of the list view (`None`) or of a column.
    Context(Option<usize>, usize, Point<Pixels>),
    /// The selected entry to another section.
    MoveTo(BoardSection),
    /// A row of a column is being dragged.
    Drag(usize, usize),
    DragMoved(Point<Pixels>),
    Dropped(Point<Pixels>),
    Fleet(crate::fleet::FleetMsg),
    /// The selected items' pane sized, put away or brought back.
    Reader,
}

impl ArmadaApp {
    /// Recompute cached sorted row indices for the List view and all 4 Board columns
    /// only when `self.board`'s ordering key `(id, section, updated_at)` changed.
    pub(crate) fn sync_board_orders(&mut self) {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for e in &self.board {
            e.id.hash(&mut h);
            e.section.hash(&mut h);
            e.updated_at.hash(&mut h);
        }
        let sig = (self.board.len(), h.finish());
        if self.board_pane.order_sig == Some(sig) {
            return;
        }
        self.board_pane.order_sig = Some(sig);
        let mut list_order: Vec<usize> = (0..self.board.len()).collect();
        list_order.sort_by_key(|&i| {
            let e = &self.board[i];
            (SECTIONS.iter().position(|s| *s == e.section).unwrap_or(SECTIONS.len()), std::cmp::Reverse(e.updated_at))
        });
        let mut col_orders: [Vec<usize>; 4] = std::array::from_fn(|_| Vec::new());
        for &i in &list_order {
            if let Some(col) = SECTIONS.iter().position(|s| *s == self.board[i].section) {
                col_orders[col].push(i);
            }
        }
        self.board_pane.list_order = list_order;
        self.board_pane.col_orders = col_orders;
    }

    /// The board's entries as the list view has them: by section, the latest first in each.
    fn board_rows(&self, include: impl Fn(&BoardEntry) -> bool) -> Vec<&BoardEntry> {
        let mut rows: Vec<&BoardEntry> = self.board.iter().filter(|entry| include(entry)).collect();
        rows.sort_by_key(|e| (SECTIONS.iter().position(|s| *s == e.section).unwrap_or(SECTIONS.len()), std::cmp::Reverse(e.updated_at)));
        rows
    }

    /// A section's entries as its column has them.
    #[cfg(test)]
    fn board_column(&self, section: BoardSection) -> Vec<&BoardEntry> {
        let mut rows: Vec<&BoardEntry> = self.board.iter().filter(|e| e.section == section).collect();
        rows.sort_by_key(|e| std::cmp::Reverse(e.updated_at));
        rows
    }

    /// The selected entries, in the List's order (the Board's too, within a column).
    pub(crate) fn selected_board_items(&self) -> Vec<&BoardEntry> {
        if self.selected_board_entries.is_empty() {
            return Vec::new();
        }
        let selected: std::collections::HashSet<_> = self.selected_board_entries.iter().collect();
        self.board_rows(|entry| selected.contains(&entry.id))
    }

    /// Whether the window shows the selected entries: Status has its List or its Board up,
    /// and the Helm, the sidebar alone in a narrow window or the notice that the host is
    /// gone isn't in the page's place. Dismiss, the Moves and Show Selected Items act only
    /// then. The selection itself is kept while something covers it: Back comes to it.
    pub(crate) fn board_selection_shown(&self) -> bool {
        let covered = self.helm.active || self.is_disconnected() || (self.side_pane.alone() && self.side_pane.showing());
        self.tab == MainTab::Board && reading_view(self.board_pane.view) && !covered
    }

    /// What is selected becomes `ids`. Where that changes it, an open question about
    /// dismissing the entries selected before is put away: its card names them by count,
    /// and would dismiss entries no longer highlighted.
    pub(crate) fn select_board_entries(&mut self, ids: Vec<String>) {
        if ids != self.selected_board_entries && matches!(self.pending_confirm, Some(ConfirmAction::DismissBoardEntries { .. })) {
            self.pending_confirm = None;
        }
        self.selected_board_entries = ids;
    }

    /// An entry gone from the board is selected no more, once the board has changed: by a
    /// refresh, or by the host's news of it. Nothing is selected for the person: what is
    /// selected is what a message from Status's bar is said to be about.
    pub(crate) fn keep_board_selection(&mut self) {
        self.sync_board_orders();
        if self.selected_board_entries.is_empty() {
            return;
        }
        let present: std::collections::HashSet<_> = self.board.iter().map(|e| &e.id).collect();
        let still = self.selected_board_entries.iter().filter(|id| present.contains(*id)).cloned().collect();
        self.select_board_entries(still);
    }

    /// Whom Status's bar writes to, and what its message is said to be about: the owner
    /// of what is selected (one owner of all of it), where that is an agent of the project;
    /// else its lead (`not_here` naming the owner that isn't an agent of it, or is a
    /// command); none where there is no lead either.
    pub(crate) fn status_addressed(&self) -> StatusTo {
        let host = self.host_key();
        let tree = self.active_tree.clone().unwrap_or_default();
        let agent = |handle: &str| self.agents.iter().find(|a| a.tree_id == tree && a.handle == handle && a.cli != CliKind::Command && !a.lineage.read_only_fork);
        let view = self.board_pane.view;
        let shown = match view {
            BoardView::List => BoardViewShown::List,
            BoardView::Board => BoardViewShown::Board,
            BoardView::Fleet => BoardViewShown::Fleet,
            BoardView::Jobs => BoardViewShown::Jobs,
            BoardView::Ports => BoardViewShown::Ports,
        };
        let (entries, jobs, slots, owners): (Vec<String>, Vec<String>, Vec<String>, Vec<Option<String>>) = match view {
            BoardView::List | BoardView::Board => {
                let items = self.selected_board_items();
                (items.iter().map(|e| e.id.clone()).collect(), Vec::new(), Vec::new(), items.iter().map(|e| e.owner.clone()).collect())
            }
            BoardView::Jobs => {
                let job = self.jobs_pane.chosen.as_deref().and_then(|id| self.jobs.iter().find(|j| j.job_id == id));
                let slots = self.jobs_pane.selected_slots().into_iter().filter_map(|i| self.slots.get(i)).map(|s| s.name.clone()).collect();
                // (A person's job, `@name`, is no agent's to be told of.)
                (Vec::new(), job.map(|j| vec![j.job_id.clone()]).unwrap_or_default(), slots, job.map(|j| j.requested_by.clone().filter(|by| !by.starts_with('@'))).into_iter().collect())
            }
            BoardView::Fleet | BoardView::Ports => (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
        };
        let selected = entries.len() + jobs.len() + slots.len();
        let about = SentAbout::Board { view: shown, entries, jobs, slots };
        let owner = owners.first().cloned().flatten().filter(|o| !o.is_empty() && owners.iter().all(|other| other.as_deref() == Some(o.as_str())));
        let to = |a: &AgentView| MessageTo { host: host.clone(), tree_id: a.tree_id.clone(), handle: a.handle.clone(), agent_id: a.agent_id.clone(), cli: a.cli, about: Some(about.clone()) };
        match owner.as_deref().and_then(agent) {
            Some(a) => StatusTo { to: Some(to(a)), not_here: None, command: false, selected },
            None => {
                let command = owner.as_deref().is_some_and(|o| self.agents.iter().any(|a| a.tree_id == tree && a.handle == o && a.cli == CliKind::Command));
                StatusTo { to: self.project_lead().map(to), not_here: owner, command, selected }
            }
        }
    }

    /// The tables' selections are made to say what is selected (the entries, by id), as
    /// each is ordered now: a table's own selection that says so already is left as it is,
    /// where ⇧ extends from. Refreshes cached board orders first so callers cannot read
    /// stale indices after `self.board` mutates.
    fn sync_board_selection(&mut self) {
        self.sync_board_orders();
        let selected: std::collections::HashSet<_> = self.selected_board_entries.iter().collect();
        let at_order = |model: &ListModel, order: &[usize]| {
            if selected.is_empty() {
                return std::collections::BTreeSet::new();
            }
            // Walk the sorted rows once. Looking up the shown row of each
            // selected item scans the sort order again for every item.
            (0..order.len()).filter(|&row| order.get(model.app_row(row)).is_some_and(|&i| selected.contains(&self.board[i].id))).collect::<std::collections::BTreeSet<usize>>()
        };
        let set = |model: &ListModel, rows: std::collections::BTreeSet<usize>| {
            let mut state = model.state_mut();
            if state.selected != rows {
                state.anchor = state.anchor.filter(|a| rows.contains(a)).or_else(|| rows.first().copied());
                state.cursor = state.cursor.filter(|c| rows.contains(c)).or_else(|| rows.last().copied());
                state.selected = rows;
            }
        };
        set(&self.board_pane.list, at_order(&self.board_pane.list, &self.board_pane.list_order));
        for i in 0..SECTIONS.len() {
            set(&self.board_pane.columns[i], at_order(&self.board_pane.columns[i], &self.board_pane.col_orders[i]));
        }
    }

    pub(crate) fn board_message(&mut self, msg: BoardMsg, cx: &mut Cx<Self>) {
        match msg {
            BoardMsg::View(i) => {
                // (Another view chosen puts the page's question away, as another page
                // chosen does: the List's stood over Jobs, and Jobs' over the List.)
                let view = BoardView::from_index(i);
                if view != self.board_pane.view {
                    self.pending_confirm = None;
                }
                self.board_pane.view = view;
                self.board_pane.drag = None;
                self.flush_jobs_dirty(cx);
                self.give_tab_keyboard(cx);
                cx.invalidate();
            }
            BoardMsg::Selected => {
                self.sync_board_orders();
                let ids: Vec<String> = self
                    .board_pane
                    .list
                    .selected_rows()
                    .into_iter()
                    .filter_map(|r| self.board_pane.list_order.get(r).and_then(|&i| self.board.get(i)))
                    .map(|e| e.id.clone())
                    .collect();
                self.select_board_entries(ids);
                cx.invalidate();
            }
            BoardMsg::SelectedIn(col) => {
                // (Within one column: a column's selection is all that is selected, and the
                // others' go.)
                self.sync_board_orders();
                let ids: Vec<String> = self.board_pane.columns[col]
                    .selected_rows()
                    .into_iter()
                    .filter_map(|r| self.board_pane.col_orders[col].get(r).and_then(|&i| self.board.get(i)))
                    .map(|e| e.id.clone())
                    .collect();
                self.select_board_entries(ids);
                cx.invalidate();
            }
            BoardMsg::Context(col, row, at) => {
                self.sync_board_orders();
                let entry = match col {
                    Some(col) => self.board_pane.col_orders[col].get(row).and_then(|&i| self.board.get(i)).map(|e| (e.id.clone(), e.section)),
                    None => self.board_pane.list_order.get(self.board_pane.list.app_row(row)).and_then(|&i| self.board.get(i)).map(|e| (e.id.clone(), e.section)),
                };
                let Some((id, section)) = entry else { return };
                // (Its menu is of what is selected where the row is among it; else of the row
                // alone, selected.)
                if !self.selected_board_entries.contains(&id) {
                    self.select_board_entries(vec![id]);
                }
                let mut menu = Menu::new("Entry");
                for to in SECTIONS.iter().filter(|s| **s != section) {
                    menu = menu.item(move_label(*to), format!("move:{}", to.as_str()));
                }
                // (Dismiss as the footer's button has it: with the host there, and no
                // question open.)
                menu = menu.separator().item(dismiss_label(self.selected_board_entries.len()), "dismiss").enabled(self.conn.is_some() && self.pending_confirm.is_none());
                let view = cx.view_ref();
                olo_kit::menu::context_menu(cx, menu, at, move |command, wcx| match command.strip_prefix("move:").and_then(BoardSection::parse) {
                    Some(to) => view.send(wcx, Msg::Board(BoardMsg::MoveTo(to))),
                    None if command == "dismiss" => view.send(wcx, Msg::DismissSelectedBoardEntries),
                    None => {}
                });
                cx.invalidate();
            }
            BoardMsg::MoveTo(section) => {
                // (A menu left open over a page since left sends this too.)
                if !self.board_selection_shown() {
                    return;
                }
                let Some(tree_id) = self.active_tree.clone() else { return };
                let moves: Vec<Request> = self
                    .selected_board_items()
                    .into_iter()
                    .filter(|e| e.section != section)
                    .map(|e| Request::BoardMove { tree_id: tree_id.clone(), entry_id: e.id.clone(), section, owner: None })
                    .collect();
                if !moves.is_empty() {
                    self.run_daemon_actions(moves, "", cx);
                }
            }
            BoardMsg::Reader => cx.invalidate(),
            BoardMsg::Drag(col, row) => {
                self.sync_board_orders();
                if let Some(id) = self.board_pane.col_orders[col].get(row).and_then(|&i| self.board.get(i)).map(|e| e.id.clone()) {
                    self.select_board_entries(vec![id.clone()]);
                    self.board_pane.drag = Some((id, cx.mouse_position()));
                    cx.invalidate();
                }
            }
            BoardMsg::DragMoved(at) => {
                if let Some((_, was)) = &mut self.board_pane.drag {
                    *was = at;
                    cx.invalidate();
                }
            }
            BoardMsg::Dropped(at) => {
                let Some((id, _)) = self.board_pane.drag.take() else { return };
                for model in &self.board_pane.columns {
                    model.mark_drop(None);
                }
                let over = (0..SECTIONS.len()).find(|col| self.board_pane.columns[*col].row_under(at).is_some());
                if let Some(section) = over.map(|col| SECTIONS[col])
                    && self.board.iter().any(|e| e.id == id && e.section != section)
                    && let Some(tree_id) = self.active_tree.clone()
                {
                    self.run_daemon_action(Request::BoardMove { tree_id, entry_id: id, section, owner: None }, "", cx);
                }
                cx.invalidate();
            }
            BoardMsg::Fleet(msg) => self.fleet_message(msg, cx),
        }
    }

    pub(crate) fn build_board_tab(&mut self, cx: &mut Cx<Self>, avail_w: f32, avail_h: f32) -> Element {
        self.sync_board_orders();
        let view = self.board_pane.view;
        if view != BoardView::List {
            self.sync_board_selection();
        }
        let blocked = self.board.iter().filter(|e| e.section == BoardSection::BlockedOn).count();
        let waiting = self.board.iter().filter(|e| e.section == BoardSection::DecisionsForOwner).count();
        // (The page's own width, what each of its parts is laid out by: by the width it is
        // told, the one-row head, the footer's parts and the message bar's hint came 16
        // points of page later folded than unfolded, found-6.)
        let page_w = avail_w - self.page_insets();

        // The tab's head: which view, and the board in a line.
        // (In a tile a third of the screen high the foot's controls are in the head, after
        // the views: a row more for what the board holds. The board in a line gives way to
        // them: each table's heading has its count.)
        let views_width = segmented_width(&VIEWS.map(Segment::new));
        let mut head = div().flex().flex_row().items_center().gap(px(m::SPACING)).w_full().flex_shrink_0();
        if self.back_in_page() {
            head = head.child(ArrowButton::back("Show Agents").on_click(cx.msg(Msg::ShowSidebar)));
        }
        let back = if self.back_in_page() { m::CONTROL_HEIGHT + m::SPACING } else { 0.0 };
        let choose = cx.msg_with(|i: &usize| Msg::Board(BoardMsg::View(*i)));
        head = if page_w < views_width + back {
            head.child(MenuField::new("board-view", VIEWS.map(|name| olo_kit::words::tr(name).into()).to_vec(), view.index()).name("Status").on_change(choose))
        } else {
            head.child(SegmentedControl::new("board-view", VIEWS, view.index()).on_choose(choose))
        };
        // Leave the spacer and both gaps between the views and the footer.
        // Refresh still fits beside all five views in Russian at 684 points.
        let footer_width = page_w - views_width - back - 3.0 * m::SPACING;
        let one_row = avail_h < 200.0 && page_w >= 684.0 && footer_width >= WITH_REFRESH && reading_view(view);

        // The message bar at the foot (a fifth of the tab at most); over it the footer of the
        // List and the Board; and between the head and them, the view, with the selected
        // items' pane under the List and the Board. Where the tab is short (the bar a line),
        // Fleet and Jobs keep the room their views need and the bar gives way: under it a
        // horizontal half's chosen job and a third's jobs ran over it. The List and the Board
        // keep it, their pane giving way first.
        let reading = reading_view(view);
        let short = avail_h < 280.0;
        self.status_bar_drawn = reading || !short;
        let bar = self.status_bar_drawn.then(|| self.build_message_row(cx, MessageFrom::Status, page_w, (avail_h * 0.2).max(m::CONTROL_HEIGHT), short));
        let footer = (reading && !one_row).then(|| self.build_board_footer(cx, page_w));
        // (The messages of the agent the bar writes to, over it: the view gives up height to
        // them, and its place where there isn't enough for both.)
        let footer_h = |gap| if footer.is_some() { m::CONTROL_HEIGHT + gap } else { 0.0 };
        let over = match &bar {
            Some((_, h)) => self.messages_over(MessageFrom::Status, avail_h - m::CONTROL_HEIGHT - m::STACK - h, crate::messages::PAGE_KEEPS + footer_h(m::STACK)),
            None => Over::Bare,
        };
        let over_bar = |gap| if over == Over::Bare { gap } else { over.height() };
        let room = |gap| avail_h - m::CONTROL_HEIGHT - gap - bar.as_ref().map_or(0.0, |(_, h)| h + over_bar(gap)) - footer_h(gap);
        // Tighten both gaps only if two rows would still not fit without either heading.
        let gap = if view == BoardView::List && one_row && room(m::STACK) < olo_kit::widgets::list_height(2, m::LIST_ROW, false) { m::TIGHT } else { m::STACK };
        let middle_h = room(gap).max(0.0);
        // (What the view needs at least over the pane: the List's heading and three rows,
        // the Board's headings and a card a column; under it, the pane gives way first.)
        let rest = match view {
            BoardView::Board if board_across(page_w) == 2 => 2.0 * (m::LABEL_ROW + m::TIGHT + 62.0) + m::SPACING,
            BoardView::Board => m::LABEL_ROW + m::TIGHT + 62.0,
            _ => m::LABEL_ROW + m::TIGHT + olo_kit::widgets::list_height(3, m::LIST_ROW, true),
        };
        let (pane_h, body_h) = if reading { split_heights(&self.status_split, middle_h, rest) } else { (0.0, middle_h) };

        if one_row {
            head = head.child(div().w(px(m::SPACING)).flex_shrink_0()).child(div().flex_1().min_w_0().child(self.build_board_footer(cx, footer_width)));
        } else {
            head = head.child(div().flex_1().min_w_0());
            // The Items heading carries the count when it fits. Leave
            // room for pending decisions and blocked items beside the views.
            let room = page_w - views_width - 2.0 * m::SPACING - back;
            let counted = view == BoardView::List && over != Over::Instead && Self::table_headings(body_h, false).0;
            let items = (reading && !counted).then(|| board_items(self.board.len()));
            let waits = (waiting > 0).then(|| olo_kit::words::count(waiting as u64, "1 decision for you", "{n} decisions for you"));
            let stuck = (blocked > 0).then(|| olo_kit::words::count(blocked as u64, "1 blocked", "{n} blocked"));
            let mut tries = vec![(items.clone(), waits.clone(), stuck.clone())];
            if items.is_some() && (waits.is_some() || stuck.is_some()) {
                tries.push((None, waits.clone(), stuck.clone()));
            }
            if waits.is_some() && stuck.is_some() {
                tries.push((None, waits, None));
            }
            let fits = tries.into_iter().map(|(items, waits, stuck)| board_line_words(items, waits, stuck)).find(|words| board_line_width(words) <= room);
            if let Some(words) = fits {
                // (What waits on the person, in ink and with the amber mark: the most
                // important words in the tab were small grey ones in its corner.)
                let quiet = |text: String| div().flex_shrink_0().child(StringView::new(text).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
                let mut line = div().flex().flex_row().items_center().gap(px(BOARD_LINE_GAP)).flex_shrink_0();
                for word in words {
                    line = match word {
                        BoardLineWord::Quiet(text) => line.child(quiet(text)),
                        BoardLineWord::Waits(text) => line
                            .child(status_mark_el(StatusMark::Warning, theme::palette().panel_background))
                            .child(div().flex_shrink_0().child(StringView::new(text).small(true).beside(style::PLAIN_SIZE).height(m::LABEL_ROW))),
                    };
                }
                head = head.child(line);
            }
        }

        let body = match view {
            BoardView::List => self.build_board_list(cx, avail_w, body_h),
            BoardView::Board => self.build_board_columns(cx, avail_w),
            BoardView::Fleet => self.build_fleet_view(cx, avail_w, body_h),
            BoardView::Ports => self.build_ports(cx, page_w, body_h),
            BoardView::Jobs => self.build_jobs_view(cx, avail_w, body_h),
        };
        if view != BoardView::Jobs {
            self.jobs_pane.let_go();
        }

        let middle = if reading {
            let split = self.status_split.clone();
            let on_change = cx.msg(Msg::Board(BoardMsg::Reader));
            split_under(&split, pane_h, "Selected Items", on_change, body, |h| self.build_status_reader(cx, h))
        } else {
            div().flex_1().min_h_0().w_full().flex().flex_col().child(div().flex_1().min_h_0().w_full().child(body)).into_element()
        };
        let mut rest = div().flex_1().min_h_0().w_full().flex().flex_col();
        if over != Over::Instead {
            rest = rest.child(middle).children(footer.map(|footer| div().flex_shrink_0().w_full().pt(px(gap)).child(footer)));
        }
        let bar = bar.map(|(bar, _)| self.messages_and_bar(MessageFrom::Status, over, bar, gap, page_w, cx));
        let mut page = div().relative().size_full().flex().flex_col().gap(px(gap)).child(head).child(rest.children(bar));
        if let Some(confirm) = self.build_confirm_alert_for_tab(MainTab::Board, cx) {
            page = page.child(confirm);
        }

        // While an entry is dragged: its words follow the pointer, the column under it is
        // outlined, and letting go there moves it.
        if let Some((id, at)) = self.board_pane.drag.clone() {
            let from = self.board.iter().find(|e| e.id == id).map(|e| e.section);
            for (col, model) in self.board_pane.columns.iter().enumerate() {
                let here = model.row_under(at).is_some() && from != Some(SECTIONS[col]);
                model.mark_drop(here.then_some(None));
            }
            let text: SharedString = self.board.iter().find(|e| e.id == id).map(|e| e.text.clone()).unwrap_or_default().into();
            let chip_key = style::key(("board-drag-chip", text.as_ref(), f32::from(at.x).to_bits(), f32::from(at.y).to_bits()));
            let chip = canvas(move |g, _| {
                let p = theme::palette();
                let font = style::ui_font(FontWeight::NORMAL);
                let w = f32::from(style::text_width(text.clone(), style::PLAIN_SIZE, font.clone())).min(260.0) + 16.0;
                let r = style::snap(g, Bounds { origin: point(at.x + px(12.0), at.y + px(6.0)), size: size(px(w), px(m::LIST_ROW)) });
                g.paint_quad(fill(r, style::c(p.list_selected_background).opacity(0.92)));
                style::label_fit(g, r.left() + px(8.0), r.center().y, style::Align::Left, text.clone(), style::PLAIN_SIZE, font, style::c(p.list_selected_item_text), r.size.width - px(16.0));
            })
            .paint_key(chip_key)
            .absolute()
            .left(px(0.0))
            .top(px(0.0))
            .size_full();
            page = page
                .child(chip)
                .on_drag_move(cx.listener(|this: &mut Self, e: &MouseMoveEvent, cx| this.message(Msg::Board(BoardMsg::DragMoved(e.position)), cx)))
                .on_window_mouse_up(cx.listener(|this: &mut Self, e: &MouseUpEvent, cx| this.message(Msg::Board(BoardMsg::Dropped(e.position)), cx)));
        }
        page.into_element()
    }

    /// The footer the list and the board share, `width` its own: what is selected done
    /// with; when the board was last heard, and Refresh.
    fn build_board_footer(&mut self, cx: &mut Cx<Self>, width: f32) -> Element {
        let n = self.selected_board_entries.len();
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .w_full()
            .flex_shrink_0()
            .child(Button::new(dismiss_label(n)).enabled(n > 0 && self.conn.is_some() && self.pending_confirm.is_none()).on_click(cx.msg(Msg::DismissSelectedBoardEntries)))
            .child(div().flex_1().min_w_0());
        // (When it was heard gives way before Refresh, and both before Dismiss.)
        if width >= 364.0 && let Some(at) = self.last_updated {
            row = row.child(StringView::new(olo_kit::tr!("Updated {}", crate::hhmm(at))).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
        }
        if width >= WITH_REFRESH {
            row = row.child(Button::new("Refresh").on_click(cx.listener(|this, _, cx| this.refresh_live(cx))));
        }
        row.into_element()
    }

    /// The selected items, whole, `h` tall: one under a line of where it is, whose and
    /// since when; several each under its own such line, in the List's order; none, a word
    /// of what goes there. Read and copied as any text; agents read it as a `Document`.
    fn build_status_reader(&mut self, cx: &mut Cx<Self>, h: f32) -> Element {
        let items: Vec<BoardEntry> = self.selected_board_items().into_iter().cloned().collect();
        let p = theme::palette();
        let dark = p.mode == ThemeMode::Dark;
        let h24 = olo_kit::when::twenty_four_hour();
        let now = olo_kit::when::now();
        let head = |e: &BoardEntry| {
            let when = olo_kit::when::day_at(e.updated_at / 1000, now, h24);
            let mut parts = vec![short_label(e.section).to_owned()];
            if let Some(owner) = e.owner.as_deref().filter(|o| !o.is_empty()) {
                parts.push(owner.to_owned());
            }
            parts.push(olo_kit::tr!("changed by {} {}", e.updated_by, when).to_owned());
            parts.join(" · ")
        };
        // (Each item's line in the key too: "today at 4:21 AM" is "yesterday" after midnight,
        // and 04:21 on the 24-hour clock, with the item the same.)
        let key = (items.iter().map(|e| (e.id.clone(), e.updated_at, head(e))).collect::<Vec<_>>(), dark);
        if self.status_read.as_ref() != Some(&key) {
            self.status_read = Some(key);
            // (Several: each item's line in the quiet ink, its words under it, a blank line
            // between items.)
            let (text, runs) = if items.len() > 1 {
                let font = self.status_reader.read(cx).font();
                let run = |len: usize, color: olo_kit::Hsla| olo_kit::TextRun { len, font: font.clone(), color, background_color: None, underline: None, strikethrough: None, size: None };
                let (quiet, ink) = (style::secondary_text(&p), style::c(p.document_text));
                let mut text = String::new();
                let mut runs = Vec::new();
                for (i, e) in items.iter().enumerate() {
                    let line = format!("{}{}\n", if i > 0 { "\n\n" } else { "" }, head(e));
                    runs.push(run(line.len(), quiet));
                    text.push_str(&line);
                    runs.push(run(e.text.len(), ink));
                    text.push_str(&e.text);
                }
                (text, Some(runs))
            } else {
                (items.first().map(|e| e.text.clone()).unwrap_or_default(), None)
            };
            self.status_reader.update(cx, move |v, cx| v.set_text(text, runs, cx));
        }
        let line = match items.as_slice() {
            [] => None,
            [one] => Some(head(one)),
            several => Some(olo_kit::words::count(several.len() as u64, "1 selected", "{n} selected")),
        };
        let mut pane = div().flex().flex_col().gap(px(m::TIGHT)).w_full().h(px(h));
        if let Some(line) = line {
            pane = pane.child(div().w_full().flex_shrink_0().child(StringView::new(line).small(true).dim(true).cut_words(true).height(m::LABEL_ROW)));
        }
        pane.child(div().flex_1().min_h_0().w_full().child(&self.status_reader)).into_element()
    }

    /// A heading over a table, with what there is of it at the right ("3 running"), set
    /// against the row's right edge in the room the title leaves: as wide as its words in
    /// whole points and put there, it ended past the page's edge at 1.5×, by half a device
    /// pixel less what the rounding up had spare ("0 accounts", 2026-12-09). Cut, its whole
    /// in a tip, where that room is short. (Its title as given: a literal is said in the
    /// person's language, as a copy of it wasn't.)
    pub(crate) fn table_heading(title: impl Into<SharedString>, count: String) -> Element {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::SPACING))
            .w_full()
            .flex_shrink_0()
            .child(StringView::new(title).bold(true).height(m::LABEL_ROW))
            .child(div().flex_1().min_w_0().child(StringView::new(count).small(true).beside(style::PLAIN_SIZE).dim(true).cut(true).right(true).height(m::LABEL_ROW)))
            .into_element()
    }

    /// Status and Providers drop the heading before the column titles to
    /// keep two whole rows. A heading with a back button must stay.
    pub(crate) fn table_headings(room: f32, back: bool) -> (bool, bool) {
        let two = olo_kit::widgets::list_height(2, m::LIST_ROW, true);
        let head = if back { m::CONTROL_HEIGHT } else { m::LABEL_ROW } + m::TIGHT;
        let headed = back || room >= head + two;
        let titled = room >= two + if headed { head } else { 0.0 };
        (headed, titled)
    }

    /// The list view: the board in one table, filling the view. (The project's jobs, and
    /// the host's slots and locks, are the Jobs view's.)
    fn build_board_list(&mut self, cx: &mut Cx<Self>, avail_w: f32, avail_h: f32) -> Element {
        // The board.
        let table_w = avail_w - self.page_insets() - 4.0 - olo_kit::widgets::SCROLL_BAR;
        let wide = table_w >= 460.0;
        // (Owner as wide as its longest handle, from its least to OWNER_MOST, and never so
        // wide the item is left less than ITEM_KEEPS: cut only past that. A fixed 84 points
        // cut "deploy-watch" with half the window to spare.)
        let owner_w = |least: f32, others: f32| {
            let font = style::ui_font(FontWeight::NORMAL);
            let mut owners: Vec<&str> = self.board.iter().filter_map(|e| e.owner.as_deref()).collect();
            owners.sort_unstable();
            owners.dedup();
            let longest = owners.into_iter().map(|o| f32::from(style::text_width(o.to_owned(), style::PLAIN_SIZE, font.clone())).ceil() + 2.0 * m::CELL_INSET + 1.0).fold(least, f32::max);
            longest.min(OWNER_MOST).min((table_w - others - ITEM_KEEPS).max(least))
        };
        // Allow a pixel for the line at the column edge. In a narrow
        // tile the Item and Owner columns still need their minimums.
        let section = SECTIONS
            .iter()
            .map(|&s| f32::from(style::text_width(short_label(s), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() + SECTION_LEFT + SECTION_RIGHT + 1.0)
            .fold(0.0, f32::max);
        // The saved sort and column layout both use “Item” in every language.
        let item = |width| {
            let mut column = Column::new("Item", width);
            if let Some(title) = olo_kit::words::lookup("Board Item") {
                column.title = SharedString::new(title);
            }
            column
        };
        let cols = if wide {
            let section = section.min(table_w - 122.0 - 84.0 - 88.0).max(96.0);
            let owner = owner_w(84.0, section + 88.0);
            crate::fit_titles(vec![item((table_w - section - 88.0 - owner).max(122.0)), Column::new("Section", section), Column::new("Owner", owner), Column::new("Updated", 88.0).right()], 0, 122.0)
        } else if table_w >= 300.0 {
            let section = section.min(table_w - 120.0 - 90.0).max(90.0);
            let owner = owner_w(90.0, section);
            crate::fit_titles(vec![item((table_w - section - owner).max(120.0)), Column::new("Section", section), Column::new("Owner", owner)], 0, 120.0)
        } else {
            let section = section.min(table_w - 100.0).max(84.0);
            crate::fit_titles(vec![item((table_w - section).max(100.0)), Column::new("Section", section)], 0, 100.0)
        };
        let n_cols = cols.len();
        let rows = self.board.len();
        // (Sorted by any of its columns: a section in the board's order, what waits on the
        // person first; then the selection, kept by the entries' ids, said in that order.)
        let titles = &["Item", "Section", "Owner", "Updated"][..n_cols];
        self.sync_board_orders();
        let list_order = &self.board_pane.list_order;
        self.sorted(cx, "board-list", &self.board_pane.list, titles, rows, |row, title| {
            let entry = &self.board[list_order[row]];
            match title {
                "Item" => sort_text(&entry.text),
                "Section" => SortKey::Rank(SECTIONS.iter().position(|s| *s == entry.section).unwrap_or(SECTIONS.len()) as u32),
                "Owner" => sort_text(entry.owner.as_deref().unwrap_or_default()),
                _ => SortKey::Time(entry.updated_at),
            }
        });
        self.sync_board_selection();
        let (headed, titled) = Self::table_headings(avail_h, false);
        let now_ms = olo_armada_proto::now_ms();
        let table = ColumnListView::new(cx, "board-list", &self.board_pane.list, cols, rows, move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            let Some(entry) = this.board_pane.list_order.get(this.board_pane.list.app_row(cell.row)).and_then(|&i| this.board.get(i)) else { return };
            if !titled {
                cell.say(olo_kit::words::tr(titles[cell.column]));
            }
            let p = theme::palette();
            let row_bg = if cell.selected { p.list_selected_background } else { p.document_background };
            let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
            match cell.column {
                0 => cell.text(g, entry.text.clone()),
                1 => paint_section(cell, g, entry.section, row_bg, &p, false),
                2 if n_cols >= 3 => cell.text_with(g, entry.owner.clone().unwrap_or_else(|| "—".into()), style::ui_font(FontWeight::NORMAL), quiet),
                _ => cell.text_with(g, said_of_age(std::time::Duration::from_millis((now_ms - entry.updated_at).max(0) as u64)), style::ui_font(FontWeight::NORMAL), quiet),
            }
        })
        .row_key(move |this: &Self, row: usize| {
            let Some(entry) = this.board_pane.list_order.get(this.board_pane.list.app_row(row)).and_then(|&i| this.board.get(i)) else {
                return style::key(("board-list-missing", row));
            };
            let when = (n_cols >= 4).then(|| said_of_age(std::time::Duration::from_millis((now_ms - entry.updated_at).max(0) as u64)));
            style::key(("board-list-row", n_cols, titled, &entry.id, &entry.text, entry.section, &entry.owner, when))
        })
        .type_select(|this: &Self, row| {
            this.board_pane
                .list_order
                .get(this.board_pane.list.app_row(row))
                .and_then(|&i| this.board.get(i))
                .map(|e| SharedString::from(e.text.clone()))
                .unwrap_or_default()
        })
        .on_select(cx.msg(Msg::Board(BoardMsg::Selected)))
        .on_context(cx.msg_with(|(row, at): &(usize, Point<Pixels>)| Msg::Board(BoardMsg::Context(None, *row, *at))));
        let table = sorts(table, cx, "board-list", &self.board_pane.list, titles);

        let board: Element = if rows == 0 {
            armada_empty_well_for("armada-board", "Nothing on the Board", "Agents put what they are doing, what is next and what they wait on here.", avail_h)
        } else {
            let table = if titled { table } else { table.no_header() };
            table.into_element()
        };
        let board_col = div()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .h_full()
            .min_w_0()
            // ("Items": named "Board", it stood beside a view called Board.)
            .children(headed.then(|| Self::table_heading("Items", board_items(rows))))
            .child(div().flex_1().min_h_0().w_full().child(board));
        board_col.w_full().into_element()
    }

    /// The board view: a column a section, side by side (two rows of two where the tab is
    /// narrow), each a list of its entries: what it is, and under it whose and since when.
    fn build_board_columns(&mut self, cx: &mut Cx<Self>, avail_w: f32) -> Element {
        let inner_w = avail_w - self.page_insets();
        let across = board_across(inner_w);
        // (The window's gutter between columns, however many: 12 points between four
        // read as a tighter rhythm than every other pair of columns in the window.)
        let gap = GUTTER;
        let col_w = ((inner_w - gap * (across as f32 - 1.0)) / across as f32).floor();
        // (A card: two lines of what it is, one of whose it is, and room around them.)
        let row_h = 58.0;
        let dragging = self.board_pane.drag.is_some();

        let mut columns: Vec<Element> = Vec::with_capacity(4);
        let now_ms = olo_armada_proto::now_ms();
        for (col, section) in SECTIONS.iter().copied().enumerate() {
            let rows = self.board_pane.col_orders[col].len();
            let cols = vec![Column::new(short_label(section), col_w - 4.0 - olo_kit::widgets::SCROLL_BAR)];
            let list = ColumnListView::new(cx, format!("board-col-{}", section.as_str()), &self.board_pane.columns[col], cols, rows, move |this: &Self, cell: &mut Cell, g: &mut Painter| {
                let order = &this.board_pane.col_orders[col];
                let Some(entry) = order.get(cell.row).and_then(|&i| this.board.get(i)) else { return };
                let p = theme::palette();
                let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
                let left = cell.bounds.left() + px(m::CELL_INSET);
                let width = cell.bounds.size.width - px(2.0 * m::CELL_INSET);
                // A card: what it is on two lines where one cuts it, then whose it is and
                // since when; a hair's line under it, where another card follows.
                let font = style::ui_font(FontWeight::NORMAL);
                let (first, second) = crate::fleet::two_lines(&entry.text, f32::from(width), style::PLAIN_SIZE, &font);
                let top = cell.bounds.top() + px(4.0);
                let fits = |line: &str| f32::from(style::text_width(SharedString::from(line.to_owned()), style::PLAIN_SIZE, font.clone())) <= f32::from(width);
                let cut = !fits(&first) || second.as_deref().is_some_and(|s| !fits(s));
                // (Its tip is the item whole, as far as a tip holds: the second line's cut
                // alone noted, the tip had shown the rest of that line, never the item. The
                // pane under the board has it all.)
                let next = g.without_cut_notes(|g| {
                    style::label_fit(g, left, top + px(8.0), style::Align::Left, first, style::PLAIN_SIZE, font.clone(), cell.text_color, width);
                    let mut next = top + px(8.0 + 16.0);
                    if let Some(second) = second {
                        style::label_fit(g, left, next, style::Align::Left, second, style::PLAIN_SIZE, font.clone(), cell.text_color, width);
                        next += px(16.0);
                    }
                    next
                });
                if cut {
                    g.note_cut(SharedString::from(entry.text.clone()), Bounds::from_corners(point(left, top), point(left + width, next - px(8.0))));
                }
                // (Whose it is, then who changed it last where a person did, by their mark and
                // name, and since when: "b-api · ⓢ Sam · 14:02". The mark's tip says how the
                // host knew them. Short of room, the time goes first, then the mark (the name
                // said in words): whole parts, never a name cut while the time is shown. Read
                // whole, however narrow.)
                let when = said_of_age(std::time::Duration::from_millis((now_ms - entry.updated_at).max(0) as u64));
                let y = next - px(1.0);
                let someone = entry.updated_by_person.filter(|p| *p).map(|_| this.people.named(&entry.updated_by, entry.updated_by_known));
                let said = |t: &str| f32::from(style::text_width(t.to_owned(), style::SMALL_SIZE, font.clone()));
                let parts = |parts: &[&str]| parts.iter().filter(|p| !p.is_empty()).copied().collect::<Vec<&str>>().join(" · ");
                let owner = entry.owner.as_deref().unwrap_or_default();
                let name = someone.as_ref().map(|s| s.name.to_string()).unwrap_or_default();
                let under = parts(&[owner, &name, &when]);
                let mark = olo_kit::person::MARK_ROW;
                let whose = (!owner.is_empty()).then(|| format!("{owner} ·"));
                let beside = someone.as_ref().and_then(|_| {
                    let room = f32::from(width) - whose.as_deref().map_or(0.0, |w| said(w) + m::TIGHT) - mark - m::TIGHT;
                    let full = parts(&[&name, &when]);
                    if said(&full) <= room { Some(full) } else { (said(&name) <= room).then(|| name.clone()) }
                });
                match (&someone, beside) {
                    (Some(someone), Some(beside)) => {
                        let mut x = left;
                        if let Some(whose) = whose {
                            x = style::label(g, x, y, style::Align::Left, whose, style::SMALL_SIZE, font.clone(), quiet).right() + px(m::TIGHT);
                        }
                        let ground = if cell.selected { p.list_selected_background } else { p.document_background };
                        olo_kit::person::mark(g, point(x + px(mark / 2.0), y), mark, someone, ground);
                        let at = x + px(mark + m::TIGHT);
                        style::label_fit(g, at, y, style::Align::Left, beside, style::SMALL_SIZE, font, quiet, (left + width - at).max(px(0.0)));
                    }
                    _ => {
                        let short = parts(&[owner, &name]);
                        let line = if someone.is_none() || said(&under) <= f32::from(width) { under.clone() } else { short };
                        style::label_fit(g, left, y, style::Align::Left, line, style::SMALL_SIZE, font, quiet, width);
                    }
                }
                if cell.row + 1 < order.len() && !cell.selected {
                    let hair = style::c(olo_theme::mix(p.document_text, p.document_background, 0.88));
                    style::hline(g, cell.bounds.left() + px(m::CELL_INSET), cell.bounds.right() - px(m::CELL_INSET), cell.bounds.bottom() - px(1.0), hair);
                }
                cell.say(format!("{} ({under})", entry.text));
            })
            .row_key(move |this: &Self, row: usize| {
                let order = &this.board_pane.col_orders[col];
                let Some(entry) = order.get(row).and_then(|&i| this.board.get(i)) else {
                    return style::key(("board-col-missing", col, row));
                };
                let is_last = row + 1 >= order.len();
                let when = said_of_age(std::time::Duration::from_millis((now_ms - entry.updated_at).max(0) as u64));
                let someone = entry.updated_by_person.filter(|p| *p).map(|_| {
                    let s = this.people.named(&entry.updated_by, entry.updated_by_known);
                    (s.handle, s.name, s.tip)
                });
                style::key(("board-col-row", col, col_w.to_bits(), is_last, &entry.id, &entry.text, &entry.owner, someone, when))
            })
            .no_header()
            .row_height(row_h)
            .empty_text(if dragging { "Drop here" } else { "Nothing here" })
            .type_select(move |this: &Self, row| {
                this.board_pane.col_orders[col].get(row).and_then(|&i| this.board.get(i)).map(|e| SharedString::from(e.text.clone())).unwrap_or_default()
            })
            .on_select(cx.msg(Msg::Board(BoardMsg::SelectedIn(col))))
            .on_drag(cx.msg_with(move |row: &usize| Msg::Board(BoardMsg::Drag(col, *row))))
            .on_context(cx.msg_with(move |(row, at): &(usize, Point<Pixels>)| Msg::Board(BoardMsg::Context(Some(col), *row, *at))));

            // (A heading in one style for all four: what waits on the person and what is
            // blocked are told by a mark beside the name, where there is anything in them.)
            let mark = match section {
                BoardSection::DecisionsForOwner | BoardSection::BlockedOn if rows > 0 => Some(StatusMark::Warning),
                _ => None,
            };
            let mut title = div().flex().flex_row().items_center().gap(px(m::TIGHT)).min_w_0();
            if let Some(mark) = mark {
                title = title.child(status_mark_el(mark, theme::palette().panel_background));
            }
            title = title.child(StringView::new(short_label(section)).bold(true).height(m::LABEL_ROW));
            let heading = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::TIGHT))
                .w_full()
                .flex_shrink_0()
                .child(title)
                .child(div().flex_1().min_w_0())
                .child(StringView::new(rows.to_string()).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
            columns.push(div().flex().flex_col().gap(px(m::TIGHT)).w(px(col_w)).flex_shrink_0().h_full().min_h_0().child(heading).child(div().flex_1().min_h_0().w_full().child(list)).into_element());
        }

        match across {
            4 => div().flex().flex_row().gap(px(gap)).size_full().children(columns).into_element(),
            2 => {
                let mut columns = columns.into_iter();
                let mut rows = div().flex().flex_col().gap(px(m::SPACING)).size_full();
                for _ in 0..2 {
                    rows = rows.child(div().flex().flex_row().gap(px(gap)).w_full().flex_1().min_h_0().children(columns.by_ref().take(2)));
                }
                rows.into_element()
            }
            // (Too narrow for columns: the sections one under another, each as tall as the rest.)
            _ => div().flex().flex_col().gap(px(m::TIGHT)).size_full().children(columns.into_iter().map(|c| div().w_full().flex_1().min_h_0().child(c))).into_element(),
        }
    }
}

/// The neutral colour of a meter (what is held of a slot): slate, never a status colour.
pub(crate) fn meter_slate(p: &olo_theme::Palette) -> Rgba {
    if p.mode == ThemeMode::Dark { [0x8C, 0x9D, 0xB3, 0xFF] } else { [0x5E, 0x6E, 0x84, 0xFF] }
}

/// A cell that says a state with its mark before it.
pub(crate) fn paint_marked(cell: &mut Cell, g: &mut Painter, mark: StatusMark, said: &str, p: &olo_theme::Palette) {
    let row_bg = if cell.selected { p.list_selected_background } else { p.document_background };
    let dot_x = cell.bounds.left() + px(m::CELL_INSET + 4.0);
    paint_status_mark(g, point(dot_x, cell.bounds.center().y), 7.5, mark, row_bg);
    let ink = match mark {
        StatusMark::Warning => warning_ink_on(row_bg, p),
        StatusMark::Error if !cell.selected => style::c(olo_theme::readable(p.failure, row_bg, 4.5)),
        StatusMark::Off if !cell.selected => style::secondary_text(p),
        _ => cell.text_color,
    };
    let left = dot_x + px(8.0);
    style::label_fit(
        g,
        left,
        cell.bounds.center().y,
        style::Align::Left,
        said.to_owned(),
        style::PLAIN_SIZE,
        style::ui_font(FontWeight::NORMAL),
        ink,
        (cell.bounds.right() - left - px(4.0)).max(px(0.0)),
    );
    cell.say(said.to_owned());
}

/// A section in a table's cell: its name, marked where it is one that waits on somebody.
fn paint_section(cell: &mut Cell, g: &mut Painter, section: BoardSection, row_bg: Rgba, p: &olo_theme::Palette, long: bool) {
    // (One name a section, in every view: "Decisions for Owner" on the board and
    // "Decisions" in the list were two names for one thing.)
    let _ = long;
    let said = short_label(section);
    let ink = match section {
        // (The amber mark, and the name in ordinary ink as the board's headings have
        // it: a section is a place, not a warning's words.)
        BoardSection::DecisionsForOwner | BoardSection::BlockedOn => {
            let dot_x = cell.bounds.left() + px(m::CELL_INSET + 4.0);
            paint_status_mark(g, point(dot_x, cell.bounds.center().y), 7.5, StatusMark::Warning, row_bg);
            cell.text_color
        }
        _ if cell.selected => cell.text_color,
        _ => style::secondary_text(p),
    };
    let left = cell.bounds.left() + px(SECTION_LEFT);
    let room = (cell.bounds.right() - left - px(SECTION_RIGHT)).max(px(0.0));
    style::label_fit(g, left, cell.bounds.center().y, style::Align::Left, said, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, room);
    cell.say(said);
}

/// How long ago something was last changed, briefly, in the person's words (a job's
/// "started just now" read "gestartet just now" in German).
pub(crate) fn said_when(at_ms: i64) -> String {
    said_of_age(std::time::Duration::from_millis((olo_armada_proto::now_ms() - at_ms).max(0) as u64))
}

/// An age in [`said_when`]'s words, for `olo_kit::ago` (a pin's foot, which follows the
/// clock).
pub(crate) fn said_of_age(age: std::time::Duration) -> String {
    let ago = age.as_secs();
    if ago < 60 {
        olo_kit::words::tr("just now").to_owned()
    } else if ago < 3600 {
        olo_kit::tr!("{} min ago", ago / 60)
    } else if ago < 86_400 {
        olo_kit::tr!("{} h ago", ago / 3600)
    } else {
        olo_kit::tr!("{} d ago", ago / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use olo_armada_proto::{AgentState, AuthLevel, DeliveryStatus, SendReceipt, UserIdentity};
    use olo_kit::{WindowHandle, WindowOptions};

    use super::*;
    use crate::config::ClientConfig;
    use crate::projects::test_host::{WAIT, ask, serve, status};
    use crate::test_dir::TestDir;
    use crate::transport::ArmadaConn;

    fn agent(handle: &str) -> AgentView {
        serde_json::from_value(serde_json::json!({ "agent_id": format!("id-{handle}"), "handle": handle, "tree_id": "site", "cli": CliKind::Claude, "cwd": "/home/sam/src/site", "state": AgentState::Idle, "updated_at": 0 })).unwrap()
    }

    fn entry(id: &str, section: BoardSection, owner: &str, text: &str, at: i64) -> BoardEntry {
        serde_json::from_value(serde_json::json!({ "id": id, "tree_id": "site", "section": section, "text": text, "owner": owner, "updated_by": owner, "updated_at": at })).unwrap()
    }

    #[test]
    fn german_board_counts_entries_in_the_heading_and_the_short_view() {
        if !crate::projects::test_host::alone_in("de", "board::tests::german_board_counts_entries_in_the_heading_and_the_short_view") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::with_both_notices();
        // A short, wide window puts the footer next to the views and
        // drops the summary. In a narrow tile that space shows the count.
        for (width, height, rows, count) in [(1254.0, 680.0, 2, "2 Einträge"), (640.0, 230.0, 1, "1 Eintrag")] {
            ask(&window, move |app, cx| {
                app.active_tree = Some("site".into());
                app.tab = MainTab::Board;
                app.board_pane.view = BoardView::List;
                app.board = vec![entry("e1", BoardSection::Doing, "sam", "Check the proof", 2), entry("e2", BoardSection::Next, "sam", "Print the proof", 1)];
                app.board.truncate(rows);
                app.table_sorts.insert("board-list".into(), ("Item".into(), false));
                cx.invalidate();
            });
            let (nodes, _) = crate::projects::test_host::drawn_sized(&window, width, height, |_| true);
            let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
            if rows == 2 {
                let y = |label: &str| lines.iter().find(|(text, ..)| text == label).unwrap().1;
                assert!(y("Print the proof") < y("Check the proof"), "the saved Item sort no longer orders the board");
                assert!(nodes.iter().any(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Eintrag")), "{lines:?}");
            }
            assert_eq!(lines.iter().filter(|(text, ..)| text == count).count(), 1, "{count} at {height}: {lines:?}");
            assert_eq!(lines.iter().any(|(text, ..)| text == "Einträge"), rows == 2);
        }
        assert_eq!(olo_kit::words::count(2, "1 item", "{n} items"), "2 Objekte");
        window.close();
    }

    #[test]
    fn status_keeps_two_rows_above_the_message_under_both_notices() {
        let _lint = olo_kit::lint::Lint::new();
        let window = crate::tree_rows::with_both_notices();
        ask(&window, |app, cx| {
            app.active_tree = Some("site".into());
            app.tab = MainTab::Board;
            app.board_pane.view = BoardView::List;
            app.board = vec![entry("e1", BoardSection::Doing, "sam", "Check the proof", 2), entry("e2", BoardSection::Next, "sam", "Print the proof", 1)];
            cx.invalidate();
        });
        for (height, heading, titles) in [(crate::MIN_HEIGHT, false, true), (230.0, false, true), (250.0, true, true), (280.0, true, true)] {
            let (nodes, _) = crate::projects::test_host::drawn_sized(&window, 1254.0, height, |nodes| nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Message")));
            let rows: Vec<_> = nodes.iter().filter(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains("the proof"))).collect();
            assert_eq!(rows.len(), 2);
            for row in rows {
                assert!(!row.offscreen && row.height >= m::LIST_ROW, "{height}: {row:?}");
                if !titles {
                    for title in ["Item", "Section", "Owner", "Updated"] {
                        assert!(row.name.as_deref().unwrap().contains(title), "{title} missing from {row:?}");
                    }
                }
            }
            assert_eq!(nodes.iter().any(|n| n.name.as_deref() == Some("Items")), heading, "{height}");
            assert_eq!(nodes.iter().any(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Item")), titles, "{height}");
        }
        ask(&window, |app, cx| {
            app.board.clear();
            cx.invalidate();
        });
        crate::projects::test_host::drawn_sized(&window, 1060.0, 680.0, |_| true);
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
        let empty = olo_kit::words::count(0, "1 item", "{n} items");
        assert_eq!(lines.iter().filter(|(text, ..)| *text == empty).count(), 1, "the empty List should show its count once: {lines:?}");
        window.close();
    }

    /// The Send the host was asked for next (other asks passed over): to whom, its words,
    /// and what it was said to be about, with the place.
    fn sent(asked: &mpsc::Receiver<Request>) -> (Vec<String>, String, Option<SentAbout>, Option<String>) {
        loop {
            match asked.recv_timeout(WAIT).expect("a Send asked of the host") {
                Request::Send { selector, text, about, place, .. } => return (selector.handles, text, about, place),
                _ => continue,
            }
        }
    }

    /// The Status tab's message bar writes to the owner of what is selected, an agent of
    /// the project, and sends the List's selection by id for the daemon to say; several of
    /// two owners, or one whose owner isn't an agent of the project or is a command (that
    /// said as the person writes), go to the lead; with no lead, Send is off, and why is
    /// said as the person writes (a lead that is a command, that it takes no messages).
    /// What is selected is read whole under the list. Dismiss takes one at once; several only
    /// once the person has said so, the question saying how many. Its draft and its pane's
    /// size come back with the window. The tab's badge counts the decisions that wait.
    #[test]
    fn what_is_selected_goes_with_a_message_to_its_owner_or_the_lead() {
        use crate::projects::test_host::calls_of;
        let _lint = olo_kit::lint::Lint::new();
        let dir = TestDir::new("status-bar-test");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, |req| match req {
            Request::Send { selector, .. } => Ok(ResponseData::Receipts(vec![SendReceipt::new(&selector.handles[0], DeliveryStatus::Delivered, "m-1")])),
            Request::BoardRemove { .. } => Ok(ResponseData::Ok),
            _ => Err(("not_here".into(), "not in this test".into())),
        });
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let long = format!("Push to origin? The branch is ahead by three commits: {}", "the release notes are written and the tag is made. ".repeat(4));
        let board = vec![
            entry("e1", BoardSection::DecisionsForOwner, "a", &long, 3_000),
            entry("e2", BoardSection::Doing, "lead", "Writing the release notes", 2_000),
            entry("e3", BoardSection::Next, "gone", "Tidy the build folder", 1_000),
        ];
        let open = move |saved: Option<SavedWindowState>, conn: Arc<ArmadaConn>, board: Vec<BoardEntry>| {
            let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
            let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(saved, config, cx));
            ask(&window, move |app, cx| {
                app.conn = Some(conn);
                app.active_tree = Some("site".into());
                let mut project = crate::projects::test_host::project("site", "Site", 2);
                project.owner_role_handle = Some("lead".into());
                app.trees = vec![project];
                app.agents = vec![agent("a"), agent("lead")];
                app.board = board;
                app.status = Some(olo_armada_proto::DaemonStatus { sent_about: true, ..status(true) });
                app.tab = MainTab::Board;
                app.board_pane.view = BoardView::List;
                cx.invalidate();
            });
            window
        };
        let window = open(None, conn.clone(), board.clone());
        let nodes = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |_, _| ());
            olo_kit::lint::nodes(window)
        };
        let shows = |window: &WindowHandle<ArmadaApp>, words: &str| nodes(window).iter().any(|n| n.name.as_deref() == Some(words) || n.value.as_deref() == Some(words));
        let select = |window: &WindowHandle<ArmadaApp>, rows: &'static [usize]| {
            ask(window, move |app, cx| {
                let mut state = app.board_pane.list.state_mut();
                state.selected = rows.iter().copied().collect();
                drop(state);
                app.message(Msg::Board(BoardMsg::Selected), cx);
            });
        };
        let write = |window: &WindowHandle<ArmadaApp>, words: &'static str| {
            ask(window, move |app, cx| {
                app.status_message.field.update(cx, |f, cx| f.set_text(words, cx));
                app.status_message.field.focus(cx);
                app.message(Msg::Message(crate::message_row::MessageMsg::Typed(crate::message_row::MessageFrom::Status)), cx);
            });
        };
        let send = |window: &WindowHandle<ArmadaApp>| ask(window, |app, cx| app.message(Msg::Message(crate::message_row::MessageMsg::Send(crate::message_row::MessageFrom::Status)), cx));
        let board_of = |ids: &[&str], view: BoardViewShown| Some(SentAbout::Board { view, entries: ids.iter().map(|s| (*s).to_owned()).collect(), jobs: Vec::new(), slots: Vec::new() });

        // Nothing selected: nothing to read, and the badge counts e1.
        assert!(nodes(&window).iter().any(|n| n.role == "Document" && n.value.is_none()), "the reader isn't empty");
        assert!(
            nodes(&window).iter().any(|n| n.role == "ListItem" && n.name.as_deref() == Some("Status") && n.value.as_deref() == Some("1 decision for you")),
            "Status's badge doesn't count the decision"
        );

        // One of a's, by its row pressed: to a, about e1, read whole under the list.
        let row = nodes(&window).into_iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.starts_with("Push to origin?"))).expect("e1's row");
        let at = point(px(row.x + 12.0), px(row.y + row.height / 2.0));
        ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).expect("the move taken");
        ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(WAIT).expect("the press taken");
        ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(WAIT).expect("the release taken");
        assert_eq!(ask(&window, |app, _| app.selected_board_entries.clone()), vec!["e1".to_owned()]);
        // (Agents read a node's words trimmed.)
        assert!(nodes(&window).iter().any(|n| n.role == "Document" && n.value.as_deref() == Some(long.trim())), "e1 isn't read whole under the list");
        write(&window, "Which branch?");
        send(&window);
        let place = Some("Olo Agent Armada's Status tab".to_owned());
        assert_eq!(sent(&asked), (vec!["a".to_owned()], "Which branch?".to_owned(), board_of(&["e1"], BoardViewShown::List), place.clone()));
        assert_eq!(ask(&window, |app, _| app.selected_board_entries.clone()), vec!["e1".to_owned()], "sending let go of the selection");

        // Two of two owners: to the lead, both in the List's order, each read under its line.
        select(&window, &[0, 1]);
        assert!(shows(&window, "2 selected"), "no count over the two read");
        write(&window, "Both done?");
        send(&window);
        assert_eq!(sent(&asked), (vec!["lead".to_owned()], "Both done?".to_owned(), board_of(&["e1", "e2"], BoardViewShown::List), place.clone()));

        // One whose owner isn't an agent here: said as the person writes, and to the lead.
        select(&window, &[2]);
        write(&window, "Still wanted?");
        assert!(shows(&window, "gone isn’t an agent of this project: this goes to its lead, lead."), "the owner that isn't here isn't said");
        send(&window);
        assert_eq!(sent(&asked), (vec!["lead".to_owned()], "Still wanted?".to_owned(), board_of(&["e3"], BoardViewShown::List), place));

        // One whose owner is a command of the project: it takes no messages, said so.
        ask(&window, |app, cx| {
            app.agents = vec![agent("a"), agent("lead"), AgentView { cli: CliKind::Command, ..agent("gone") }];
            cx.invalidate();
        });
        write(&window, "Still wanted now?");
        assert!(shows(&window, "gone is a command and takes no messages: this goes to its lead, lead."), "a command owner is said not to be an agent here");

        // No lead either: Send is off, and why is said as the person writes.
        let send_off = |window: &WindowHandle<ArmadaApp>| nodes(window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Send") && !n.enabled);
        ask(&window, |app, cx| {
            app.agents = vec![agent("a")];
            app.trees[0].owner_role_handle = None;
            cx.invalidate();
        });
        write(&window, "Anyone?");
        assert!(send_off(&window), "Send is on with nobody to write to");
        let launch = olo_kit::words::menu_path(&["Project", "Launch Lead Agent…"]);
        assert!(shows(&window, &format!("No lead to message in this project: {launch} starts one.")), "why Send is off isn't said");
        // (Its lead a command (the lead's review of B2): there, and taking no messages.)
        ask(&window, |app, cx| {
            app.agents = vec![agent("a"), AgentView { cli: CliKind::Command, ..agent("lead") }];
            app.trees[0].owner_role_handle = Some("lead".into());
            cx.invalidate();
        });
        write(&window, "Anyone now?");
        assert!(send_off(&window), "Send is on to a command");
        assert!(shows(&window, "lead, the project’s lead, is a command, not an agent: it takes no messages."), "a command lead is said to be no lead to start");
        // (As the layout lint's Website has it, and the daemon: named by a tag alone, the
        // project naming none; or named by nothing, the others under it. Missed by role and
        // name alone, the bar offered to launch a lead it had.)
        for (lead, tags, under) in [("lead", vec!["lead".to_owned()], None), ("boss", Vec::new(), Some("boss".to_owned()))] {
            ask(&window, move |app, cx| {
                app.agents = vec![AgentView { parent_handle: under, ..agent("a") }, AgentView { cli: CliKind::Command, tags, ..agent(lead) }];
                app.trees[0].owner_role_handle = None;
                cx.invalidate();
            });
            write(&window, "Anyone there?");
            assert!(send_off(&window), "{lead}: Send is on to a command");
            assert!(shows(&window, &format!("{lead}, the project’s lead, is a command, not an agent: it takes no messages.")), "{lead}: a command lead is said to be no lead to start");
        }
        ask(&window, |app, cx| {
            app.agents = vec![agent("a"), agent("lead")];
            app.trees[0].owner_role_handle = Some("lead".into());
            cx.invalidate();
        });

        // Wait for every call the command started before checking which
        // entries the host was asked to remove. Typing notices can arrive too.
        let removed = || {
            asked
                .try_iter()
                .filter_map(|request| match request {
                    Request::BoardRemove { entry_id, .. } => Some(entry_id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        select(&window, &[0, 2]);
        calls_of(&window, |app, cx| app.message(Msg::DismissSelectedBoardEntries, cx));
        assert!(shows(&window, "Dismiss 2 items?"), "no question for two");
        assert!(removed().is_empty(), "dismissed before the person said so");
        calls_of(&window, |app, cx| app.message(Msg::ExecuteConfirm, cx));
        assert_eq!(removed(), ["e1", "e3"]);
        // One: at once.
        select(&window, &[1]);
        calls_of(&window, |app, cx| app.message(Msg::DismissSelectedBoardEntries, cx));
        assert_eq!(removed(), ["e2"]);

        // The draft and the pane's size come back with the window.
        write(&window, "Kept for later");
        let saved = ask(&window, |app, cx| {
            app.status_split.toggle();
            app.save_state(cx)
        })
        .expect("the window's state");
        window.close();
        let saved: SavedWindowState = serde_json::from_str(&saved).unwrap();
        let window = open(Some(saved), conn, board);
        let (draft, away) = ask(&window, |app, cx| (app.status_message.field.read(cx).text().to_owned(), app.status_split.collapsed()));
        assert_eq!((draft.as_str(), away), ("Kept for later", true));
        window.close();
    }

    /// A connection to the test daemon at `sock`, as sam's.
    fn local_conn(sock: std::path::PathBuf) -> Arc<ArmadaConn> {
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT })
    }

    /// The entries of [`status_window`], as the List orders them: e1 a decision, e2 being
    /// done, e3 next.
    fn three_entries() -> Vec<BoardEntry> {
        vec![
            entry("e1", BoardSection::DecisionsForOwner, "a", "Push to origin?", 3_000),
            entry("e2", BoardSection::Doing, "a", "Writing the release notes", 2_000),
            entry("e3", BoardSection::Next, "a", "Tidy the build folder", 1_000),
        ]
    }

    /// The host's news that the project's board now holds `entries`.
    fn board_news(app: &mut ArmadaApp, entries: Vec<BoardEntry>, cx: &mut Cx<ArmadaApp>) {
        app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::BoardUpdated { tree_id: "site".into(), entries })), cx);
    }

    /// A window `width` points wide on Status ▸ List, with [`three_entries`] and the
    /// selected items' pane shut.
    fn status_window(conn: &Arc<ArmadaConn>, width: f32) -> WindowHandle<ArmadaApp> {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", width, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let conn = conn.clone();
        ask(&window, move |app, cx| {
            app.conn = Some(conn);
            app.active_tree = Some("site".into());
            app.trees = vec![crate::projects::test_host::project("site", "Site", 1)];
            app.agents = vec![agent("a")];
            app.board = three_entries();
            app.status = Some(status(true));
            app.tab = MainTab::Board;
            app.board_pane.view = BoardView::List;
            if !app.status_split.collapsed() {
                app.status_split.toggle();
            }
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        window
    }

    #[test]
    fn the_status_list_shows_the_whole_german_section_name() {
        if !crate::projects::test_host::alone_in("de", "board::tests::the_status_list_shows_the_whole_german_section_name") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = status_window(&local_conn(crate::test_dir::nowhere()), 1060.);
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            window.with(move |cx| cx.set_headless_scale(scale));
            olo_kit::lint::until_drawn(&window, "Status at the requested scale", move |_, cx| cx.scale_factor() == scale);
            let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
            assert!(lines.iter().any(|(words, ..)| words == "Entscheidungen"), "{scale}×: {lines:?}");
        }
        window.close();
    }

    /// The List's `rows` selected, as a press on them selects.
    fn select_rows(window: &WindowHandle<ArmadaApp>, rows: &'static [usize]) {
        ask(window, move |app, cx| {
            let mut state = app.board_pane.list.state_mut();
            state.selected = rows.iter().copied().collect();
            drop(state);
            app.message(Msg::Board(BoardMsg::Selected), cx);
        });
    }

    /// The entries the open Dismiss question names, where one is open.
    fn dismiss_asked(app: &ArmadaApp) -> Option<Vec<String>> {
        match &app.pending_confirm {
            Some(ConfirmAction::DismissBoardEntries { ids }) => Some(ids.clone()),
            _ => None,
        }
    }

    #[test]
    fn the_dismiss_menu_names_all_21_items_and_promises_a_question_only_for_several() {
        let Some(language) = crate::projects::test_host::alone_in_each(&["ru", "ja"], "board::tests::the_dismiss_menu_names_all_21_items_and_promises_a_question_only_for_several") else {
            return;
        };
        let _lint = olo_kit::lint::Lint::new();
        let window = status_window(&local_conn(crate::test_dir::nowhere()), 1060.);
        ask(&window, |app, cx| {
            let items = (0..21).map(|i| entry(&format!("e{i}"), BoardSection::Doing, "a", &format!("Draft {i}"), i)).collect();
            board_news(app, items, cx);
        });
        let label = || {
            ask(&window, |app, cx| {
                let menus = app.menus(cx);
                let dismiss = menus.iter().find_map(|m| m.find_action("board.dismiss")).unwrap();
                assert!(dismiss.enabled);
                dismiss.label.to_string()
            })
        };
        select_rows(&window, &[0]);
        let single = label();
        select_rows(&window, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20]);
        let several = label();
        let asked = ask(&window, |app, cx| {
            app.message(Msg::DismissSelectedBoardEntries, cx);
            let ids = dismiss_asked(app);
            app.message(Msg::CancelConfirm, cx);
            ids
        });
        window.close();
        assert_eq!(asked.unwrap().len(), 21);
        let expected = if language == "ru" { ("Отклонить пункт", "Отклонить 21 пункт…") } else { ("項目を却下", "21件を却下…") };
        assert_eq!((single.as_str(), several.as_str()), expected);
    }

    #[test]
    fn a_board_update_that_closes_a_question_leaves_the_keyboard_in_the_sidebar() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = TestDir::new("board-focus");
        let window = status_window(&local_conn(dir.join("d.sock")), 1060.0);
        select_rows(&window, &[0, 2]);
        let kept = ask(&window, |app, cx| {
            app.message(Msg::DismissSelectedBoardEntries, cx);
            assert!(dismiss_asked(app).is_some());
            app.agent_list.focus(cx);
            assert!(app.agent_list.is_focused(cx));
            board_news(app, three_entries().split_off(1), cx);
            (dismiss_asked(app).is_none(), app.agent_list.is_focused(cx))
        });
        window.close();
        assert_eq!(kept, (true, true));
    }

    #[test]
    fn a_sidebar_covering_the_page_blocks_job_screen_and_vault_commands() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = TestDir::new("hidden-page-menus");
        let window = status_window(&local_conn(dir.join("d.sock")), 407.0);
        let offered = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |app, cx| {
                app.tab = MainTab::Board;
                app.board_pane.view = BoardView::Jobs;
                let jobs = app.menus(cx).iter().any(|m| m.find_action("page.actions").is_some_and(|a| a.enabled));
                app.tab = MainTab::Vault;
                app.vault.storage = olo_armada_proto::VaultStorage::Unavailable;
                let vault = app.menus(cx).iter().any(|m| m.find_action("vault.retry").is_some_and(|a| a.enabled));
                app.tab = MainTab::Board;
                (jobs, vault)
            })
        };
        assert_eq!(offered(&window), (true, true));
        ask(&window, |app, cx| {
            app.message(Msg::ShowSidebar, cx);
            assert!(app.side_pane.alone() && app.side_pane.showing());
        });
        let covered = offered(&window);
        let accepted = ask(&window, |app, cx| {
            // A menu opened before the sidebar covered its page.
            app.tab = MainTab::Screens;
            let accepted = app.command("screens.delete", cx);
            app.tab = MainTab::Board;
            app.message(Msg::SidePagePressed, cx);
            accepted
        });
        assert_eq!((covered, accepted), ((false, false), false));
        assert_eq!(offered(&window), (true, true));
        window.close();
    }

    /// Dismiss, the Moves and Show Selected Items act only on items the window shows: on
    /// Status's List or Board, with nothing in the page's place. The selection is kept while
    /// another page, another Status view, the Helm or the sidebar alone covers it. (Fault,
    /// QA's finding 096: Project ▸ Dismiss Item stayed on with a Status item selected, and
    /// chosen on Vault it dismissed that item unseen, with no question.)
    #[test]
    fn dismiss_and_move_act_only_on_items_the_window_shows() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = TestDir::new("status-hidden-test");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, |req| match req {
            Request::BoardRemove { .. } | Request::BoardMove { .. } => Ok(ResponseData::Ok),
            _ => Err(("not_here".into(), "not in this test".into())),
        });
        let conn = local_conn(sock);
        // (Dismiss as the menus have it, its words and whether it can be chosen; and whether
        // a Move or Show Selected Items can be.)
        let offered = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |app, cx| {
                let menus = app.menus(cx);
                let find = |command: &str| menus.iter().find_map(|m| m.find_action(command)).map(|a| (a.label.to_string(), a.enabled));
                (find("board.dismiss"), ["board.decisions", "board.blocked", "board.doing", "board.next", "board.reader"].iter().any(|c| find(c).is_some_and(|(_, on)| on)))
            })
        };
        // (Each sent as a menu left open sends it, and as the page's own controls do. Then:
        // the entries selected, whether a question opened, whether the items' pane opened.
        // A question or a pane that did open is put away, so the next case starts as this.)
        let try_all = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |app, cx| {
                for command in ["board.dismiss", "board.doing", "board.reader"] {
                    app.command(command, cx);
                }
                app.message(Msg::DismissSelectedBoardEntries, cx);
                app.message(Msg::Board(BoardMsg::MoveTo(BoardSection::BlockedOn)), cx);
                let came = (app.selected_board_entries.clone(), app.pending_confirm.is_some(), !app.status_split.collapsed());
                app.message(Msg::CancelConfirm, cx);
                if !app.status_split.collapsed() {
                    app.status_split.toggle();
                }
                came
            })
        };
        let list = |app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>| {
            app.message(Msg::SelectTab(MainTab::Board.index()), cx);
            app.message(Msg::Board(BoardMsg::View(BoardView::List.index())), cx);
        };
        let view = |view: BoardView| move |app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>| app.message(Msg::Board(BoardMsg::View(view.index())), cx);
        type Step = Arc<dyn Fn(&mut ArmadaApp, &mut Cx<ArmadaApp>) + Send + Sync>;
        let wide = status_window(&conn, 1060.0);
        let narrow = status_window(&conn, 407.0);
        let kept = conn.clone();
        let hidden: Vec<(&str, &WindowHandle<ArmadaApp>, Step, Step)> = vec![
            ("on Vault", &wide, Arc::new(|app, cx| app.message(Msg::SelectTab(MainTab::Vault.index()), cx)), Arc::new(list)),
            ("on Status ▸ Fleet", &wide, Arc::new(view(BoardView::Fleet)), Arc::new(list)),
            ("on Status ▸ Jobs", &wide, Arc::new(view(BoardView::Jobs)), Arc::new(list)),
            ("on Status ▸ Ports", &wide, Arc::new(view(BoardView::Ports)), Arc::new(list)),
            (
                "under the Helm",
                &wide,
                Arc::new(|app, cx| {
                    app.command("helm", cx);
                    assert!(app.helm.active, "the Helm didn't open");
                }),
                Arc::new(|app, cx| {
                    app.command("project", cx);
                }),
            ),
            (
                "with the host gone",
                &wide,
                Arc::new(|app, cx| {
                    app.conn = None;
                    cx.invalidate();
                }),
                Arc::new(move |app, cx| {
                    app.conn = Some(kept.clone());
                    cx.invalidate();
                }),
            ),
            (
                "behind the sidebar alone",
                &narrow,
                Arc::new(|app, cx| {
                    app.message(Msg::ShowSidebar, cx);
                    assert!(app.side_pane.alone() && app.side_pane.showing(), "at 407 points the sidebar doesn't stand alone in front");
                }),
                Arc::new(|app, cx| app.message(Msg::SidePagePressed, cx)),
            ),
        ];
        // (Every case that went wrong, said together.)
        let mut wrong = Vec::new();
        for (case, window, hide, show) in hidden {
            for (rows, ids) in [(&[0usize][..], vec!["e1"]), (&[0, 2][..], vec!["e1", "e3"])] {
                let (hide, show) = (hide.clone(), show.clone());
                // Shown and selected: Dismiss says how many, and it and the Moves can be chosen.
                select_rows(window, rows);
                assert_eq!(offered(window), (Some((dismiss_label(ids.len()), true)), true), "{case}, {} selected: before the page is left", ids.len());
                ask(window, move |app, cx| hide(app, cx));
                ask(window, |_, _| ());
                // Covered: Dismiss reads as with nothing selected and is off; the Helm's
                // menus have none. Nothing that acts on the items can be chosen.
                let (dismiss, acts) = offered(window);
                if dismiss != (case != "under the Helm").then(|| (dismiss_label(0), false)) {
                    wrong.push(format!("{case}, {} selected: Dismiss is {dismiss:?}", ids.len()));
                }
                if acts {
                    wrong.push(format!("{case}, {} selected: a Move or Show Selected Items can be chosen", ids.len()));
                }
                // Sent all the same: nothing asked, nothing opened, the selection kept.
                let came = try_all(window);
                if came != (ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>(), false, false) {
                    wrong.push(format!("{case}, {} selected: what is selected, a question, the items' pane: {came:?}", ids.len()));
                }
                ask(window, move |app, cx| show(app, cx));
                ask(window, |_, _| ());
            }
        }
        // The Board shows them too: Dismiss is on there.
        ask(&wide, view(BoardView::Board));
        assert_eq!(offered(&wide), (Some((dismiss_label(2), true)), true), "on Status ▸ Board");
        ask(&wide, view(BoardView::List));

        // Shown again, each acts: the pane opens, e2 is moved, then dismissed. Until then
        // the daemon has heard of no entry, from either window.
        select_rows(&wide, &[1]);
        let mut heard = Vec::new();
        let hear = |heard: &mut Vec<String>| loop {
            match asked.recv_timeout(WAIT).expect("the daemon is asked") {
                Request::BoardMove { entry_id, section, .. } => break heard.push(format!("move {entry_id} to {}", section.as_str())),
                Request::BoardRemove { entry_id, .. } => break heard.push(format!("remove {entry_id}")),
                _ => {}
            }
        };
        assert!(
            ask(&wide, |app, cx| {
                app.command("board.reader", cx);
                app.command("board.next", cx);
                !app.status_split.collapsed()
            }),
            "Show Selected Items didn't open the pane on the List"
        );
        hear(&mut heard);
        ask(&wide, |app, cx| {
            app.command("board.dismiss", cx);
        });
        hear(&mut heard);
        assert_eq!((wrong, heard), (Vec::new(), vec![format!("move e2 to {}", BoardSection::Next.as_str()), "remove e2".to_owned()]));
        wide.close();
        narrow.close();
    }

    /// The question about dismissing several entries goes with what it asks about. Another
    /// Status view chosen puts it away, as another selection does, and Jobs' question goes
    /// when the List is chosen. The view already shown, chosen again from the menu, leaves
    /// it. An entry it names gone from the host's board puts it away, and so does the
    /// connection lost. Behind the sidebar alone it stands unanswered until the page is
    /// back. A row's menu offers Dismiss only with the host there and nothing asked.
    /// (Faults, from the reviews of finding 096's fix: the card stood over Fleet, Jobs and
    /// Ports and dismissed entries they don't show; it dismissed entries no longer selected,
    /// or that another person had dismissed since; an answer sent while the page was
    /// covered was taken.)
    #[test]
    fn a_dismiss_question_is_answered_only_over_the_entries_it_names() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = TestDir::new("status-question-test");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, |req| match req {
            Request::BoardRemove { .. } | Request::JobCancel { .. } => Ok(ResponseData::Ok),
            _ => Err(("not_here".into(), "not in this test".into())),
        });
        let conn = local_conn(sock);
        let wide = status_window(&conn, 1060.0);
        let narrow = status_window(&conn, 407.0);
        let both = || vec!["e1".to_owned(), "e3".to_owned()];
        let last = || vec!["e2".to_owned(), "e3".to_owned()];
        // (The question about two entries, opened as Project ▸ Dismiss opens it: about e1 and
        // e3 where it must not be answered, about e2 and e3 where it is in the end.)
        let ask_of = |window: &WindowHandle<ArmadaApp>, rows: &'static [usize], ids: Vec<String>| {
            select_rows(window, rows);
            let asked = ask(window, |app, cx| {
                app.command("board.dismiss", cx);
                dismiss_asked(app)
            });
            assert_eq!(asked, Some(ids), "Dismiss asked nothing of two entries on the List");
        };
        let ask_both = |window: &WindowHandle<ArmadaApp>| ask_of(window, &[0, 2], both());
        let ask_last = |window: &WindowHandle<ArmadaApp>| ask_of(window, &[1, 2], last());
        // (A late answer sent, then the question put away, so the next case starts clean.)
        let answer_late = |app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>| {
            app.message(Msg::ExecuteConfirm, cx);
            app.message(Msg::CancelConfirm, cx);
        };
        // (Every case that went wrong, said together.)
        let mut wrong = Vec::new();

        // Another view chosen: the question goes and the selection stays. The view already
        // shown, chosen again, changes nothing.
        for to in [BoardView::Board, BoardView::Fleet, BoardView::Jobs, BoardView::Ports] {
            ask_both(&wide);
            let came = ask(&wide, move |app, cx| {
                app.message(Msg::Board(BoardMsg::View(BoardView::List.index())), cx);
                let stood = dismiss_asked(app).is_some();
                app.message(Msg::Board(BoardMsg::View(to.index())), cx);
                let came = (stood, app.pending_confirm.is_some(), app.selected_board_entries.clone());
                answer_late(app, cx);
                app.message(Msg::Board(BoardMsg::View(BoardView::List.index())), cx);
                came
            });
            if came != (true, false, both()) {
                wrong.push(format!("{to:?} chosen: the question stood over the List chosen again, stands now, what is selected: {came:?}"));
            }
        }
        // Jobs' question goes when the List is chosen.
        let stands = ask(&wide, move |app, cx| {
            app.message(Msg::Board(BoardMsg::View(BoardView::Jobs.index())), cx);
            app.pending_confirm = Some(ConfirmAction::CancelJobs { jobs: vec![("j1".into(), "build".into())] });
            app.message(Msg::Board(BoardMsg::View(BoardView::List.index())), cx);
            let stands = app.pending_confirm.is_some();
            answer_late(app, cx);
            stands
        });
        if stands {
            wrong.push("Cancel Job's question stands over the List".to_owned());
        }
        // From View's menu: the view already shown leaves the question, the List's and
        // Jobs'; another view puts it away, the selection kept.
        ask_both(&wide);
        let came = ask(&wide, move |app, cx| {
            app.command("status.list", cx);
            let list = dismiss_asked(app).is_some();
            app.command("status.fleet", cx);
            let fleet = (app.pending_confirm.is_some(), app.selected_board_entries.clone());
            answer_late(app, cx);
            app.command("status.jobs", cx);
            app.pending_confirm = Some(ConfirmAction::CancelJobs { jobs: vec![("j1".into(), "build".into())] });
            app.command("status.jobs", cx);
            let jobs = app.pending_confirm.is_some();
            app.message(Msg::CancelConfirm, cx);
            app.command("status.list", cx);
            (list, fleet, jobs)
        });
        if came != (true, (false, both()), true) {
            wrong.push(format!("View's menu: the question stands over the List chosen again; over Fleet, and what is selected; Jobs' over Jobs chosen again: {came:?}"));
        }

        // The host's news of the board. With every entry asked about still there, the
        // question stands. With e1 gone, e3 alone is selected and the question goes.
        ask_both(&wide);
        let came = ask(&wide, move |app, cx| {
            board_news(app, three_entries(), cx);
            let stood = dismiss_asked(app).is_some();
            board_news(app, three_entries().split_off(1), cx);
            let came = (stood, app.pending_confirm.is_some(), app.selected_board_entries.clone());
            answer_late(app, cx);
            board_news(app, three_entries(), cx);
            came
        });
        if came != (true, false, vec!["e3".to_owned()]) {
            wrong.push(format!("the board's news: the question stood with every entry there, stands with e1 gone, what is selected: {came:?}"));
        }
        // The one entry selected gone, with nothing asked: Dismiss is off.
        select_rows(&wide, &[0]);
        let dismiss = ask(&wide, move |app, cx| {
            board_news(app, three_entries().split_off(1), cx);
            let dismiss = app.menus(cx).iter().find_map(|m| m.find_action("board.dismiss")).map(|a| (a.label.to_string(), a.enabled));
            board_news(app, three_entries(), cx);
            dismiss
        });
        if dismiss != Some((dismiss_label(0), false)) {
            wrong.push(format!("the selected entry gone from the board: Dismiss is {dismiss:?}"));
        }

        // Another selection puts the question away. The same one said again doesn't.
        ask_both(&wide);
        select_rows(&wide, &[0, 2]);
        let stood = ask(&wide, |app, _| dismiss_asked(app).is_some());
        select_rows(&wide, &[1]);
        let stands = ask(&wide, move |app, cx| {
            let stands = app.pending_confirm.is_some();
            answer_late(app, cx);
            stands
        });
        if (stood, stands) != (true, false) {
            wrong.push(format!("the question stood over the same selection, stands over another: {:?}", (stood, stands)));
        }

        // A row's menu offers Dismiss with the host there and nothing asked: not while a
        // question is open, and not while the host is away.
        let row_menu = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |app, cx| {
                app.message(Msg::Board(BoardMsg::Context(None, 0, point(px(300.0), px(200.0)))), cx);
                let dismiss = olo_kit::menu::shown(cx).and_then(|menu| menu.find_action("dismiss").map(|a| a.enabled));
                olo_kit::menu::put_away(cx);
                dismiss
            })
        };
        select_rows(&wide, &[0]);
        assert_eq!(row_menu(&wide), Some(true), "a row's menu doesn't offer Dismiss");
        ask_both(&wide);
        let offered = row_menu(&wide);
        let stood = ask(&wide, move |app, cx| {
            let stood = dismiss_asked(app).is_some();
            app.message(Msg::CancelConfirm, cx);
            stood
        });
        if (offered, stood) != (Some(false), true) {
            wrong.push(format!("a question open: a row's menu offers Dismiss, the question stood: {:?}", (offered, stood)));
        }
        let kept = conn.clone();
        ask(&wide, |app, cx| {
            app.conn = None;
            app.connecting = true;
            cx.invalidate();
        });
        let offered = row_menu(&wide);
        let opened = ask(&wide, move |app, cx| {
            app.command("board.dismiss", cx);
            app.message(Msg::DismissSelectedBoardEntries, cx);
            let opened = app.pending_confirm.is_some();
            app.message(Msg::CancelConfirm, cx);
            app.conn = Some(kept);
            app.connecting = false;
            cx.invalidate();
            opened
        });
        if (offered, opened) != (Some(false), false) {
            wrong.push(format!("the host away: a row's menu offers Dismiss, Dismiss opened a question: {:?}", (offered, opened)));
        }

        // What the daemon hears next of a removal or a cancelled job.
        let hear = || loop {
            match asked.recv_timeout(WAIT).expect("the daemon is asked") {
                Request::BoardRemove { entry_id, .. } => break format!("remove {entry_id}"),
                Request::JobCancel { job_id } => break format!("cancel {job_id}"),
                _ => {}
            }
        };
        let mut heard = Vec::new();

        // Behind the sidebar alone: Return answers nothing, and an answer sent is not taken.
        // The question stands, and with the page back it is answered.
        ask_both(&narrow);
        ask(&narrow, |app, cx| {
            app.message(Msg::ShowSidebar, cx);
            assert!(app.side_pane.alone() && app.side_pane.showing(), "at 407 points the sidebar doesn't stand alone in front");
        });
        crate::projects::test_host::press_key(&narrow, "enter");
        ask(&narrow, |app, cx| {
            app.message(Msg::CancelConfirm, cx);
            app.message(Msg::SidePagePressed, cx);
        });
        ask_last(&narrow);
        let stands = ask(&narrow, |app, cx| {
            app.message(Msg::ShowSidebar, cx);
            app.message(Msg::ExecuteConfirm, cx);
            let stands = dismiss_asked(app);
            app.message(Msg::SidePagePressed, cx);
            stands
        });
        if stands != Some(last()) {
            wrong.push(format!("behind the sidebar alone, an answer sent: the question is {stands:?}"));
        }
        ask(&narrow, |app, cx| app.message(Msg::ExecuteConfirm, cx));
        heard.extend([hear(), hear()]);

        // The connection lost, as the app loses it: the question goes, the selection stays,
        // and an answer sent is not taken. (The stand-in daemon takes no second connection:
        // the first is put back by hand, and the question asked again to be answered.)
        ask_both(&wide);
        let kept = conn.clone();
        let came = ask(&wide, move |app, cx| {
            let which = Arc::downgrade(app.conn.as_ref().expect("connected"));
            app.message(Msg::PushEnded(which), cx);
            let came = (app.conn.is_none(), app.pending_confirm.is_some(), app.selected_board_entries.clone());
            answer_late(app, cx);
            app.conn = Some(kept);
            cx.invalidate();
            came
        });
        if came != (true, false, both()) {
            wrong.push(format!("the connection lost: it is gone, the question stands, what is selected: {came:?}"));
        }
        ask_last(&wide);
        ask(&wide, |app, cx| app.message(Msg::ExecuteConfirm, cx));
        heard.extend([hear(), hear()]);

        // Until those two answers the daemon heard of no entry and no job, from either
        // window: e1 was asked about only where no answer may be taken.
        let twice: Vec<String> = ["remove e2", "remove e3", "remove e2", "remove e3"].map(str::to_owned).into();
        assert_eq!((wrong, heard), (Vec::new(), twice));
        wide.close();
        narrow.close();
    }

    /// Status's List and Board are laid out for the page's own width, its tabs folded into
    /// their pop-up or not: in a page as wide either way, the List has the same columns,
    /// each as wide, and the Board's cards are as wide. (Fault: folded, no panel is round
    /// the page and it is told its own width, but the panel's 16 points were taken off it
    /// all the same: the Board's columns ended 16 points short of the page, and the List's
    /// last column drew 16 points wider than given, or its Owner was dropped where it
    /// fitted, at 346 × 230: builder-6, folded-width.)
    #[test]
    fn the_list_and_the_board_have_the_pages_width_folded_or_not() {
        use crate::projects::test_host::{columns, folded_and_not};
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 640.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let board = vec![entry("e1", BoardSection::Doing, "a", "Writing the release notes", 2_000), entry("e2", BoardSection::Next, "a", "Tidy the build folder", 1_000)];
        ask(&window, move |app, cx| {
            app.connecting = true;
            app.active_tree = Some("site".into());
            app.board = board;
            app.tab = MainTab::Board;
            app.board_pane.view = BoardView::List;
            cx.invalidate();
        });
        let (folded, unfolded) = folded_and_not(&window, |nodes| columns(nodes).iter().any(|(title, _)| title == "Item"));
        assert_eq!(columns(&folded), columns(&unfolded), "the List's columns folded, and unfolded in a page as wide");

        ask(&window, |app, cx| {
            app.board_pane.view = BoardView::Board;
            cx.invalidate();
        });
        // (Its two cards, each in its column: as wide, whole points.)
        let cards = |nodes: &[olo_kit_base::commands::UiNode]| nodes.iter().filter(|n| n.role == "Row").map(|n| n.width.round() as i32).collect::<Vec<i32>>();
        let (folded, unfolded) = folded_and_not(&window, move |nodes| columns(nodes).is_empty() && cards(nodes).len() == 2);
        assert_eq!(cards(&folded), cards(&unfolded), "the Board's cards folded, and unfolded in a page as wide");
        window.close();
    }

    /// Status's parts come by the page's own width, its tabs folded into their pop-up or
    /// not: each at the width of page it comes at unfolded, folded too. The footer says when
    /// the board was heard from 364; in a tile a third of the screen high, the footer is in
    /// the head beside the views from 684; Fleet says in full that nothing has passed from
    /// 604. In Russian, whose tabs fold in a page as wide as the last of them: run alone, in
    /// a process of its own. (Fault: folded, the page was told its own width and each came by
    /// that less the panel's 16 points it hasn't, 16 points of page later than unfolded:
    /// found-6.)
    #[test]
    fn status_parts_come_at_the_pages_width_folded_or_not() {
        use crate::projects::test_host::{alone_in, folded_shows};
        if !alone_in("ru", "board::tests::status_parts_come_at_the_pages_width_folded_or_not") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 640.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let board = vec![entry("e1", BoardSection::DecisionsForOwner, "a", "Which payment provider", 3_000), entry("e2", BoardSection::Doing, "a", "Writing the release notes", 2_000)];
        ask(&window, move |app, cx| {
            app.connecting = true;
            app.active_tree = Some("site".into());
            app.agents = vec![agent("a")];
            app.board = board;
            app.last_updated = chrono::NaiveTime::from_hms_opt(16, 36, 0);
            // (Counts on two other tabs, 999 pins and 999 items not seen: the tabs fold in a
            // page as wide as the footer comes into the head at only with them, in Russian too.)
            app.unseen_pins(999);
            app.activity.unseen = 999;
            app.tab = MainTab::Board;
            app.board_pane.view = BoardView::List;
            cx.invalidate();
        });
        // (Each in the footer: level with its Refresh. The status line says when too.)
        let middle =
            |nodes: &[olo_kit_base::commands::UiNode], role: &str, name: &str| nodes.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).map(|n| (n.y + n.height / 2.0).round());
        let heard = |nodes: &[olo_kit_base::commands::UiNode]| {
            let updated = olo_kit::tr!("Updated {}", crate::hhmm(chrono::NaiveTime::from_hms_opt(16, 36, 0).unwrap()));
            middle(nodes, "Label", &updated).is_some() && middle(nodes, "Label", &updated) == middle(nodes, "Button", olo_kit::words::tr("Refresh"))
        };
        folded_shows(&window, 680.0, &[(368.0, "when the board was heard", &heard)]);
        // (The footer in the head: Refresh level with the views.)
        let one_row = |nodes: &[olo_kit_base::commands::UiNode]| {
            let refresh = middle(nodes, "Button", olo_kit::words::tr("Refresh"));
            refresh.is_some() && refresh == middle(nodes, "Segment", olo_kit::words::tr("List"))
        };
        folded_shows(&window, 230.0, &[(684.0, "the footer in the head", &one_row)]);

        ask(&window, |app, cx| {
            app.board_pane.view = BoardView::Fleet;
            cx.invalidate();
        });
        let said = |nodes: &[olo_kit_base::commands::UiNode]| {
            nodes.iter().any(|n| n.name.as_deref() == Some(olo_kit::words::tr("Nothing has passed since this project was shown. Messages, jobs and questions show here as they happen.")))
        };
        folded_shows(&window, 680.0, &[(608.0, "Fleet's words in full", &said)]);
        window.close();
    }

    #[test]
    fn sync_board_orders_matches_sorted_list_and_columns() {
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("Board order test", 960.0, 640.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, _| {
            app.board = vec![
                entry("n1", BoardSection::Next, "a", "Next old", 100),
                entry("d1", BoardSection::Doing, "a", "Doing new", 500),
                entry("b1", BoardSection::BlockedOn, "a", "Blocked", 300),
                entry("q1", BoardSection::DecisionsForOwner, "a", "Decide old", 200),
                entry("q2", BoardSection::DecisionsForOwner, "a", "Decide new", 600),
                entry("d2", BoardSection::Doing, "a", "Doing old", 400),
            ];
            app.sync_board_orders();
            let cached_list: Vec<&str> = app.board_pane.list_order.iter().map(|&i| app.board[i].id.as_str()).collect();
            let direct_list: Vec<&str> = app.board_rows(|_| true).into_iter().map(|e| e.id.as_str()).collect();
            assert_eq!(cached_list, direct_list);
            for (col, section) in SECTIONS.iter().copied().enumerate() {
                let cached_col: Vec<&str> = app.board_pane.col_orders[col].iter().map(|&i| app.board[i].id.as_str()).collect();
                let direct_col: Vec<&str> = app.board_column(section).into_iter().map(|e| e.id.as_str()).collect();
                assert_eq!(cached_col, direct_col, "column {col} ({section:?}) order mismatch");
            }
            // Mutate board (move n1 into Decisions with newest timestamp) and verify cache invalidates.
            app.board[0].section = BoardSection::DecisionsForOwner;
            app.board[0].updated_at = 999;
            app.sync_board_orders();
            let cached_first = app.board[app.board_pane.list_order[0]].id.as_str();
            assert_eq!(cached_first, "n1");
            assert_eq!(app.board[app.board_pane.col_orders[0][0]].id.as_str(), "n1");
        });
        window.close();
    }

    #[test]
    fn keep_board_selection_refreshes_cached_orders_before_sync_selection() {
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("Board stale order test", 960.0, 640.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, _| {
            app.board = vec![
                entry("a", BoardSection::Doing, "w", "A", 100),
                entry("b", BoardSection::Doing, "w", "B", 200),
                entry("c", BoardSection::Doing, "w", "C", 300),
            ];
            app.sync_board_orders();
            app.select_board_entries(vec!["a".into()]);
            app.sync_board_selection();

            // Replace board (remove "c", insert newer "d" at index 0) and call keep_board_selection
            // + sync_board_selection directly without running build_board_tab.
            app.board = vec![
                entry("d", BoardSection::DecisionsForOwner, "w", "D", 500),
                entry("a", BoardSection::Doing, "w", "A", 100),
            ];
            app.keep_board_selection();
            app.sync_board_selection();

            let ordered_ids: Vec<&str> = app.board_pane.list_order.iter().map(|&i| app.board[i].id.as_str()).collect();
            assert_eq!(ordered_ids, vec!["d", "a"], "keep_board_selection must refresh stale cached orders");
            assert_eq!(app.board_pane.list.selected_rows(), vec![1], "selection must track entry 'a' at its new row index");
        });
        window.close();
    }
}
