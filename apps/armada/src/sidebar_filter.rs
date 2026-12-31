//! Project sidebar search, filters, stopped-row hiding, and tree folding (requests
//! 104, 110, 120, and 136).
//!
//! - Filtering, stopped-row hiding, ancestor keeping, and fold summaries operate over
//!   [`RowKind`] and [`TreeRowInput`] rather than `AgentView` alone, so later row kinds
//!   (such as an agent's Agent Screens in request 143) join the same filter and Show
//!   Stopped choice without a second code path.
//! - [`agent_matches_words`] and [`agent_matches_query`] are public within the crate so
//!   request 105's command palette can reuse the exact same matching rules.
//! - [`filter_row`] is the one shared compact search + Filter menu control used in both
//!   the project sidebar and the Agent Screens tab.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use olo_armada_proto::{AgentState, AgentView, CliKind, TERMINAL_ROLE};
use olo_kit::search::{Facet, FacetValue, Needle, Query, SearchField, keys as facet_keys, set_filter};
use olo_kit::widgets::control;
use olo_kit::{
    Bounds, Child, ClickEvent, Corner, Element, InteractiveElement as _, IntoElement, KeyDownEvent, Menu, ParentElement as _, PathBuilder, Pixels, SharedString, Styled as _, WindowCx, div, menu,
    metrics as m, point, px, style, theme,
};
use olo_rex_link::screen_wire::{HostScreen, HostScreenState};

use crate::{agent_line_in, agent_state_word, cli_short, program_word, state_word};

/// Filter keys recognised by the sidebar's query language.
pub(crate) const SIDEBAR_KEYS: &[&str] = &["state", "harness", "tag"];

/// Where a tree row's first column starts from the list's left edge: a
/// latch or a state mark there is centred where a page's icon is in the
/// kit's sidebar rows over the tree (a 16 point icon from the window's
/// inset), and the name beside a mark starts where a page's name does.
pub(crate) const TREE_INSET: f32 = m::WINDOW_INSET + 3.0;
/// From a column's start to the centre of the latch or mark in it.
pub(crate) const TREE_MARK: f32 = 5.0;
/// From a column's start to the words beside its mark.
pub(crate) const TREE_TEXT: f32 = 19.0;
/// How far each level of the tree stands in from the one above: its own step, whatever a
/// row holds.
pub(crate) const TREE_INDENT: f32 = 16.0;
/// From a row's latch's centre to its mark's. Every row keeps the latch's slot, a leaf's
/// empty, so rows of one depth line up whether or not they hold others.
pub(crate) const LATCH_SLOT: f32 = 12.0;

/// Where the column of a row at `depth` starts, from the list's left: its mark is
/// [`TREE_MARK`] in, its words [`TREE_TEXT`] in. A depth-0 row's mark and words stand where
/// a page's icon and name do above the tree; its latch is in the gutter before them.
pub(crate) fn tree_column(depth: usize) -> f32 {
    TREE_INSET + depth as f32 * TREE_INDENT
}

/// The centre of the latch of a row at `depth`, from the list's left: where the guide of
/// what is under that row runs too.
pub(crate) fn latch_centre(depth: usize) -> f32 {
    tree_column(depth) + TREE_MARK - LATCH_SLOT
}

/// The least width a row's words keep, however deep it is.
const WORDS_LEAST: f32 = 80.0;

/// The deepest level a sidebar `width` points wide draws at its own indent: one deeper and
/// a row's words would have less than [`WORDS_LEAST`]. (The scroll bar's room is counted
/// whether or not it shows, so no row moves as it comes and goes.)
pub(crate) fn deepest_level(width: f32) -> usize {
    const EDGE: f32 = 1.0;
    let words = width - tree_column(0) - TREE_TEXT - m::WINDOW_INSET - olo_kit::widgets::SCROLL_BAR - EDGE;
    ((words - WORDS_LEAST) / TREE_INDENT).floor().max(0.0) as usize
}

/// Width of the compact Filter menu button beside the search field.
const FILTER_BTN_W: f32 = 32.0;

/// What kind of item a sidebar tree row represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RowKind {
    Agent,
    Terminal,
    Screen,
    FileManager,
}

/// Stable identity for any row in the project tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum RowKey {
    Agent(String),
    Screen(String),
    Files(u64),
}

impl RowKey {
    pub(crate) fn as_agent(&self) -> Option<&str> {
        match self {
            RowKey::Agent(h) => Some(h.as_str()),
            RowKey::Files(_) | RowKey::Screen(_) => None,
        }
    }
}

/// Attention severity hoisted onto folded parent rows so nothing needing the person
/// goes unseen inside a collapsed subtree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AttentionSeverity {
    #[default]
    None,
    Warning,
    Error,
}

/// Canonical stopped definition for agents and terminals (request 120; shared with
/// Fleet and later row kinds): `Stopped`, `Exited { .. }` (including failure exits),
/// and `Done` are not running; `Idle`, `Working`, `Starting`, `Draining`, `Paused`,
/// `Unknown`, and all attention/quota/auth states count as running.
pub(crate) fn agent_is_stopped(agent: &AgentView) -> bool {
    !agent.state.is_live()
}

/// Canonical stopped definition for Agent Screens (request 136): any screen that is not
/// `Running` and not being controlled by a person counts as stopped.
pub(crate) fn screen_is_stopped(screen: &HostScreen) -> bool {
    screen.state != HostScreenState::Running && !screen.controlled
}

/// Whether a live agent is cut off from the daemon: what it does now goes nowhere, so this
/// is said before anything else it shows.
pub(crate) fn cut_off_live(agent: &AgentView) -> bool {
    agent.cut_off.is_some() && agent.state.is_live()
}

/// Whether Auto Approve counts down over the box or the question `agent` shows. Until the
/// count stops it waits for nobody, as [`AgentView::needs_someone`] has it.
pub(crate) fn auto_approving(agent: &AgentView) -> bool {
    agent.auto_answer.is_some() && matches!(agent.state, AgentState::WaitingApproval(_) | AgentState::WaitingQuestion(_))
}

/// What an agent's row says of it: the one judgement its place among its siblings, its
/// mark's colour, its second line's ink and a folded branch's mark all take. Error: what
/// stopped it, or what it does goes nowhere. Warning: what waits for someone to move it.
/// (Paused is a person's own doing: it neither floats nor turns its line amber.)
pub(crate) fn row_attention(agent: &AgentView) -> AttentionSeverity {
    if agent.account_hold.is_some()
        || matches!(agent.state, AgentState::AuthExpired { .. } | AgentState::ResumeMismatch { .. })
        || cut_off_live(agent)
        || matches!(agent.state, AgentState::Exited { code } if code != 0)
    {
        return AttentionSeverity::Error;
    }
    if auto_approving(agent) {
        return AttentionSeverity::None;
    }
    if matches!(
        agent.state,
        AgentState::WaitingApproval(_)
            | AgentState::WaitingQuestion(_)
            | AgentState::QueuedQuestion(_)
            | AgentState::SlowResponseMenu { .. }
            | AgentState::ProviderCapacity { .. }
            | AgentState::QuotaExhausted { .. }
            | AgentState::ContentFiltered { .. }
    ) {
        return AttentionSeverity::Warning;
    }
    AttentionSeverity::None
}

/// Where an agent or a terminal stands among its siblings, before its name: agents, then
/// terminals; among them the project's lead first, then what needs someone. Nothing else
/// moves a row, so a row keeps its place while it works, rests, folds or opens.
pub(crate) fn sibling_rank(agent: &AgentView, lead: Option<&str>) -> (u8, u8) {
    let group = u8::from(agent.role.as_deref() == Some(TERMINAL_ROLE));
    let priority = if lead == Some(agent.handle.as_str()) {
        0
    } else if row_attention(agent) != AttentionSeverity::None {
        1
    } else {
        2
    };
    (group, priority)
}

/// Whether `query` positively asks for stopped/exited states (e.g. `state:stopped` or
/// `state:exited`), so typing that filter reveals matching stopped rows without mutating
/// the persisted `Show Stopped` preference.
pub(crate) fn query_wants_stopped(query: &Query) -> bool {
    query.values("state").iter().any(|n| n.is("stopped") || n.is("exited") || n.is("done"))
}

// ---- Matching (reusable by request 105) ------------------------------------

/// Whether `agent`'s text fields match a single `needle`.
fn agent_text_has(agent: &AgentView, needle: &Needle) -> bool {
    if needle.in_text(&agent.handle) {
        return true;
    }
    if needle.in_text(program_word(agent)) || needle.in_text(cli_short(agent.cli)) || needle.in_text(agent.cli.display_name()) {
        return true;
    }
    if needle.in_text(agent.state.short_label()) || needle.in_text(state_word(&agent.state)) || needle.in_text(agent_state_word(agent)) {
        return true;
    }
    let (line, _) = agent_line_in(agent, None);
    if needle.in_text(&line) {
        return true;
    }
    if agent.status_note.as_deref().is_some_and(|n| needle.in_text(n)) {
        return true;
    }
    if agent.tags.iter().any(|t| needle.in_text(t)) {
        return true;
    }
    false
}

/// Whether `agent` matches a `state:` facet value.
pub(crate) fn agent_matches_state(agent: &AgentView, value: &Needle) -> bool {
    if value.is("working") {
        matches!(agent.state, AgentState::Working | AgentState::Starting)
    } else if value.is("waiting") {
        agent.needs_someone()
    } else if value.is("idle") {
        matches!(agent.state, AgentState::Idle | AgentState::Paused { .. } | AgentState::Draining { .. })
    } else if value.is("quota") {
        matches!(agent.state, AgentState::QuotaExhausted { .. } | AgentState::ProviderCapacity { .. })
    } else if value.is("stopped") {
        matches!(agent.state, AgentState::Stopped | AgentState::Done)
    } else if value.is("exited") {
        matches!(agent.state, AgentState::Exited { .. })
    } else {
        value.is(agent.state.short_label()) || value.is(state_word(&agent.state)) || value.is(agent_state_word(agent))
    }
}

/// Whether `agent` matches a `harness:` facet value.
pub(crate) fn agent_matches_harness(agent: &AgentView, value: &Needle) -> bool {
    value.is(program_word(agent)) || value.is(cli_short(agent.cli)) || value.is(agent.cli.display_name())
}

/// Match one agent against plain search words (all words must match).
/// Public within the crate for request 105's command palette.
#[allow(dead_code)]
pub(crate) fn agent_matches_words(agent: &AgentView, words: &[Needle]) -> bool {
    words.iter().all(|w| agent_text_has(agent, w))
}

/// Match one agent against a full parsed [`Query`] (free words, `-exclusions`,
/// `"quoted phrases"`, and `state:`, `harness:`, `tag:` facets).
/// Public within the crate for request 105's command palette.
pub(crate) fn agent_matches_query(agent: &AgentView, query: &Query) -> bool {
    query.matches(|key, needle| match key {
        None => agent_text_has(agent, needle),
        Some("state") => agent_matches_state(agent, needle),
        Some("harness") => agent_matches_harness(agent, needle),
        Some("tag") => agent.tags.iter().any(|t| needle.is(t)),
        Some(_) => false,
    })
}

/// Match one file manager row against a sidebar [`Query`].
/// Free words match folder name, path, or "files"/"file manager"; agent-only facets do not match.
pub(crate) fn file_manager_matches_query(name: &str, place: &str, query: &Query) -> bool {
    let label = olo_kit::words::tr("File manager");
    query.matches(|key, needle| match key {
        None => needle.in_text(name) || needle.in_text(place) || needle.in_text("files") || needle.in_text(label),
        Some(_) => false,
    })
}

fn screen_matches_state(screen: &HostScreen, needle: &Needle) -> bool {
    let state = if screen_is_stopped(screen) { "stopped" } else { "running" };
    needle.is(state) || needle.is(olo_kit::words::tr(state))
}

/// Match an Agent Screen's name, title, owner, or state.
pub(crate) fn screen_matches_query(screen: &HostScreen, assigned_agent: Option<&str>, query: &Query) -> bool {
    query.matches(|key, needle| match key {
        None => needle.in_text(&screen.name) || screen.title.as_deref().is_some_and(|t| needle.in_text(t)) || assigned_agent.is_some_and(|a| needle.in_text(a)) || screen_matches_state(screen, needle),
        Some("state") => screen_matches_state(screen, needle),
        Some(_) => false,
    })
}

// ---- Facets ----------------------------------------------------------------

/// Build sidebar filter facets (`state`, `harness`, and `tag` if any agent has tags)
/// with live counts over the project's agents.
pub(crate) fn sidebar_facets(agents: &[AgentView], screens: &[&HostScreen]) -> Rc<Vec<Facet>> {
    let count_state = |v: &str| {
        let n = Needle::new(v);
        agents.iter().filter(|a| agent_matches_state(a, &n)).count() + screens.iter().filter(|s| screen_matches_state(s, &n)).count()
    };
    let mut state_values = vec![
        ("working", olo_kit::words::tr("Working")),
        ("waiting", olo_kit::words::tr("Waiting on you")),
        ("idle", olo_kit::words::tr("Idle")),
        ("quota", olo_kit::words::tr("Out of quota")),
        ("stopped", olo_kit::words::tr("Stopped")),
        ("exited", olo_kit::words::tr("Exited")),
    ];
    if !screens.is_empty() {
        state_values.insert(0, ("running", olo_kit::words::tr("Running")));
    }
    let state_values = state_values.into_iter().map(|(value, label)| FacetValue { value: value.to_owned(), label: label.to_owned(), count: Some(count_state(value)) }).collect();
    let mut facets =
        vec![Facet { key: "state".into(), label: olo_kit::words::tr("State").into(), any: olo_kit::words::tr("Any").into(), values: state_values, multiple: true, bar: true, ..Default::default() }];

    // Harness facet: every program present in the project, in stable order.
    let mut harness_counts: BTreeMap<&'static str, (&'static str, usize)> = BTreeMap::new();
    for a in agents {
        let key = program_word(a);
        let label = if a.role.as_deref() == Some(TERMINAL_ROLE) {
            olo_kit::words::tr("Terminal")
        } else {
            match a.cli {
                CliKind::Claude => "Claude Code",
                CliKind::Codex => "Codex",
                CliKind::Antigravity => "Antigravity",
                CliKind::Pi => "Pi",
                CliKind::Command => olo_kit::words::tr("Command"),
            }
        };
        harness_counts.entry(key).and_modify(|(_, c)| *c += 1).or_insert((label, 1));
    }
    if !harness_counts.is_empty() {
        let values = harness_counts.into_iter().map(|(k, (label, c))| FacetValue { value: k.to_owned(), label: label.to_owned(), count: Some(c) }).collect();
        facets.push(Facet { key: "harness".into(), label: olo_kit::words::tr("Harness").into(), any: olo_kit::words::tr("Any").into(), values, multiple: true, bar: true, ..Default::default() });
    }

    // Tag facet: offered only when the tree has agents with tags.
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    for a in agents {
        for tag in &a.tags {
            if !tag.is_empty() {
                *tag_counts.entry(tag.clone()).or_insert(0) += 1;
            }
        }
    }
    if !tag_counts.is_empty() {
        let values = tag_counts.into_iter().map(|(t, c)| FacetValue { value: t.clone(), label: t, count: Some(c) }).collect();
        facets.push(Facet { key: "tag".into(), label: olo_kit::words::tr("Tag").into(), any: olo_kit::words::tr("Any").into(), values, multiple: true, bar: true, ..Default::default() });
    }

    Rc::new(facets)
}

// ---- Unified Row-Kind Tree Engine ------------------------------------------

/// One input node in the project tree (agent, terminal, file manager, or future screen).
#[derive(Clone, Debug)]
pub(crate) struct TreeRowInput {
    pub key: RowKey,
    pub parent: Option<RowKey>,
    pub kind: RowKind,
    pub is_stopped: bool,
    pub is_working: bool,
    pub needs_attention: bool,
    pub attention_severity: AttentionSeverity,
    pub matches_query: bool,
    pub group: u8,
    pub priority: u8,
    pub sort_name: String,
}

/// Summary of descendants hidden inside a folded node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FoldSummary {
    pub total: usize,
    pub agents: usize,
    pub terminals: usize,
    pub screens: usize,
    pub working: usize,
    pub needing: usize,
    pub attention: AttentionSeverity,
    pub stopped_hidden: usize,
}

/// One row laid out for the sidebar list after stopped-hiding, filtering, and folding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VisibleRow {
    pub key: RowKey,
    pub parent: Option<RowKey>,
    pub kind: RowKind,
    pub depth: usize,
    pub has_children: bool,
    pub folded: bool,
    pub fold_summary: Option<FoldSummary>,
}

/// Row `at` of `rows` named by the way to it, "lead › b-api › b-api-tests", `name` its own:
/// what a row deeper than [`deepest_level`] has in a tip, its indent no longer saying it.
pub(crate) fn way_to(rows: &[VisibleRow], at: usize, name: &str) -> String {
    let mut names = vec![name];
    let mut depth = rows[at].depth;
    // (Each parent is the nearest row above it that stands less deep.)
    for row in rows[..at].iter().rev() {
        if depth == 0 {
            break;
        }
        if row.depth < depth {
            depth = row.depth;
            names.extend(row.key.as_agent());
        }
    }
    names.reverse();
    names.join(" › ")
}

/// Result of projecting the project's tree through stopped-hiding, search, and folding.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeView {
    pub rows: Vec<VisibleRow>,
    /// Total stopped items hidden across the project because `Show Stopped` is off.
    pub hidden_stopped: usize,
    /// Stopped items hidden by `Show Stopped` that would match the current search query.
    pub hidden_stopped_matching: usize,
    /// Number of foldable rows currently open (for `View ▸ Collapse All`).
    pub foldable_open: usize,
    /// Number of foldable rows currently folded (for `View ▸ Expand All`).
    pub foldable_closed: usize,
}

/// Parent links for the sidebar, Fleet and the terminal previews. When a
/// project contains a loop, promote the smallest key in that loop. A child
/// seen before its parents stays under them, even if a push arrives first.
pub(super) struct TreeLinks {
    parent: Vec<Option<usize>>,
    pub(super) children: Vec<Vec<usize>>,
    pub(super) roots: Vec<usize>,
}

impl TreeLinks {
    fn parent_indices<T, K: Ord + std::hash::Hash>(rows: &[T], keys: impl Fn(&T) -> (&K, Option<&K>)) -> Vec<Option<usize>> {
        let index: HashMap<_, _> = rows.iter().enumerate().map(|(i, r)| (keys(r).0, i)).collect();
        let mut parent: Vec<_> = rows.iter().map(|r| keys(r).1.and_then(|p| index.get(p).copied())).collect();
        let mut visited = vec![None; rows.len()];
        for start in 0..rows.len() {
            let mut next = Some(start);
            while let Some(i) = next {
                if visited[i] == Some(start) {
                    // Only the repeated part of this path belongs to the loop.
                    let mut root = i;
                    let mut member = parent[i];
                    while let Some(j) = member.filter(|&j| j != i) {
                        if keys(&rows[j]).0 < keys(&rows[root]).0 {
                            root = j;
                        }
                        member = parent[j];
                    }
                    parent[root] = None;
                    break;
                }
                if visited[i].is_some() {
                    break;
                }
                visited[i] = Some(start);
                next = parent[i];
            }
        }
        parent
    }

    pub(super) fn new<T, K: Ord + std::hash::Hash>(rows: &[T], keys: impl Fn(&T) -> (&K, Option<&K>), compare: impl Fn(&T, &T) -> std::cmp::Ordering) -> Self {
        let parent = Self::parent_indices(rows, keys);
        let mut roots = Vec::new();
        let mut children = vec![Vec::new(); rows.len()];
        for (i, above) in parent.iter().enumerate() {
            match above {
                Some(p) => children[*p].push(i),
                None => roots.push(i),
            }
        }
        for group in std::iter::once(&mut roots).chain(&mut children) {
            group.sort_by(|&a, &b| compare(&rows[a], &rows[b]));
        }
        Self { parent, children, roots }
    }

    pub(super) fn ordered(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut stack: Vec<_> = self.roots.iter().rev().map(|&r| (r, 0)).collect();
        std::iter::from_fn(move || {
            let (i, depth) = stack.pop()?;
            stack.extend(self.children[i].iter().rev().map(|&child| (child, depth + 1)));
            Some((i, depth))
        })
    }

    /// Each sibling group stays in the same order when children come first.
    pub(super) fn post_order(&self) -> Vec<(usize, usize)> {
        let mut stack: Vec<_> = self.roots.iter().map(|&r| (r, 0)).collect();
        let mut order = Vec::with_capacity(self.parent.len());
        while let Some((i, depth)) = stack.pop() {
            order.push((i, depth));
            stack.extend(self.children[i].iter().map(|&child| (child, depth + 1)));
        }
        order.reverse();
        order
    }
}

/// Build the visible sidebar rows from unified [`TreeRowInput`]s.
pub(crate) fn build_tree_view(inputs: &mut [TreeRowInput], query_active: bool, show_stopped: bool, query_wants_stopped: bool, kept_stopped: Option<&RowKey>, folded: &BTreeSet<RowKey>) -> TreeView {
    let n = inputs.len();
    if n == 0 {
        return TreeView::default();
    }
    let tree = TreeLinks::new(
        inputs,
        |r| (&r.key, r.parent.as_ref()),
        |a, b| a.group.cmp(&b.group).then_with(|| a.priority.cmp(&b.priority)).then_with(|| olo_kit_base::files::natural_cmp(&a.sort_name, &b.sort_name)),
    );
    let post_order = tree.post_order();
    let TreeLinks { parent: parent_of, children: children_of, roots } = tree;
    // Selection and recursive folding follow the same links as the rows on screen.
    for &i in &roots {
        inputs[i].parent = None;
    }

    let include_stopped = show_stopped || query_wants_stopped;

    // 1. Stopped-row hiding: keep live rows, kept_stopped, and ancestors of kept live rows.
    let mut survives_stopped = vec![false; n];
    for &(u, _) in &post_order {
        let r = &inputs[u];
        let direct = !r.is_stopped || include_stopped || kept_stopped == Some(&r.key);
        let child_live = children_of[u].iter().any(|&c| survives_stopped[c]);
        survives_stopped[u] = direct || child_live;
    }

    let mut hidden_stopped = 0;
    let mut hidden_stopped_matching = 0;
    for (i, r) in inputs.iter().enumerate() {
        if r.is_stopped && !survives_stopped[i] {
            hidden_stopped += 1;
            if query_active && r.matches_query {
                hidden_stopped_matching += 1;
            }
        }
    }

    // 2. Search filtering: keep matching rows and all ancestors above them.
    let mut has_matching_desc = vec![false; n];
    let mut survives_query = vec![false; n];
    for &(u, _) in &post_order {
        if !survives_stopped[u] {
            continue;
        }
        if query_active {
            let child_matches = children_of[u].iter().any(|&c| survives_query[c]);
            has_matching_desc[u] = child_matches;
            survives_query[u] = inputs[u].matches_query || child_matches;
        } else {
            survives_query[u] = true;
        }
    }

    // 3. Pre-order DFS emitting visible rows and computing fold summaries.
    #[allow(clippy::too_many_arguments)]
    fn collect_summary(
        u: usize,
        inputs: &[TreeRowInput],
        children_of: &[Vec<usize>],
        survives_stopped: &[bool],
        survives_query: &[bool],
        out: &mut FoldSummary,
    ) {
        for &c in &children_of[u] {
            let r = &inputs[c];
            if survives_query[c] {
                out.total += 1;
                match r.kind {
                    RowKind::Agent => out.agents += 1,
                    RowKind::Terminal => out.terminals += 1,
                    RowKind::Screen => out.screens += 1,
                    RowKind::FileManager => {}
                }
                if r.is_working {
                    out.working += 1;
                }
                if r.needs_attention {
                    out.needing += 1;
                }
                if r.attention_severity > out.attention {
                    out.attention = r.attention_severity;
                }
            } else if r.is_stopped && !survives_stopped[c] {
                out.stopped_hidden += 1;
            }
            collect_summary(c, inputs, children_of, survives_stopped, survives_query, out);
        }
    }

    let mut view = TreeView { rows: Vec::with_capacity(n), hidden_stopped, hidden_stopped_matching, foldable_open: 0, foldable_closed: 0 };

    #[allow(clippy::too_many_arguments)]
    fn emit(
        u: usize,
        depth: usize,
        inputs: &[TreeRowInput],
        parent_of: &[Option<usize>],
        children_of: &[Vec<usize>],
        survives_stopped: &[bool],
        survives_query: &[bool],
        has_matching_desc: &[bool],
        query_active: bool,
        folded: &BTreeSet<RowKey>,
        view: &mut TreeView,
    ) {
        if !survives_query[u] {
            return;
        }
        let visible_children: Vec<usize> = children_of[u].iter().copied().filter(|&c| survives_query[c]).collect();
        let has_children = !visible_children.is_empty();
        // While a search is active, any folded node containing a matching descendant opens
        // temporarily without mutating the person's stored `folded` set.
        let is_folded = if !has_children || (query_active && has_matching_desc[u]) { false } else { folded.contains(&inputs[u].key) };
        if has_children {
            if is_folded {
                view.foldable_closed += 1;
            } else {
                view.foldable_open += 1;
            }
        }
        let fold_summary = is_folded.then(|| {
            let mut s = FoldSummary::default();
            collect_summary(u, inputs, children_of, survives_stopped, survives_query, &mut s);
            s
        });
        view.rows.push(VisibleRow { key: inputs[u].key.clone(), parent: parent_of[u].map(|p| inputs[p].key.clone()), kind: inputs[u].kind, depth, has_children, folded: is_folded, fold_summary });
        if !is_folded {
            for c in visible_children {
                emit(c, depth + 1, inputs, parent_of, children_of, survives_stopped, survives_query, has_matching_desc, query_active, folded, view);
            }
        }
    }

    for &r in &roots {
        emit(r, 0, inputs, &parent_of, &children_of, &survives_stopped, &survives_query, &has_matching_desc, query_active, folded, &mut view);
    }

    view
}

/// Resolve which visible row should be lit for `selected`:
/// - Direct match if `selected` is visible;
/// - Nearest visible folded ancestor if `selected` was hidden by a fold (not by a search);
/// - `None` if a search filter hid `selected`.
pub(crate) fn resolve_selected_row(view: &TreeView, inputs: &[TreeRowInput], selected: Option<&RowKey>, query_active: bool) -> Option<usize> {
    let sel = selected?;
    if let Some(pos) = view.rows.iter().position(|r| &r.key == sel) {
        return Some(pos);
    }
    if query_active {
        return None;
    }
    let parent_by_key: HashMap<&RowKey, Option<&RowKey>> = inputs.iter().map(|r| (&r.key, r.parent.as_ref())).collect();
    let mut cur = parent_by_key.get(sel).copied().flatten();
    let mut hops = 0;
    while let Some(p) = cur {
        if hops > inputs.len() {
            break;
        }
        if let Some(pos) = view.rows.iter().position(|r| &r.key == p && r.folded) {
            return Some(pos);
        }
        cur = parent_by_key.get(p).copied().flatten();
        hops += 1;
    }
    None
}

/// All ancestors of `key` in the input tree (nearest parent first), for unfolding when an
/// agent inside a folded branch is jumped to from Activity, Fleet, Show Lead, or palette.
pub(crate) fn ancestors_of(inputs: &[TreeRowInput], key: &RowKey) -> Vec<RowKey> {
    let parent = TreeLinks::parent_indices(inputs, |r| (&r.key, r.parent.as_ref()));
    let mut out = Vec::new();
    let mut cur = inputs.iter().position(|r| &r.key == key).and_then(|i| parent[i]);
    while let Some(i) = cur {
        out.push(inputs[i].key.clone());
        cur = parent[i];
    }
    out
}

/// `root` plus every descendant of `root` that itself has children (for Option-click
/// recursive fold/expand).
pub(crate) fn foldable_subtree(inputs: &[TreeRowInput], root: &RowKey) -> Vec<RowKey> {
    let mut children: HashMap<&RowKey, Vec<&RowKey>> = HashMap::new();
    for r in inputs {
        if let Some(p) = &r.parent
            && p != &r.key
        {
            children.entry(p).or_default().push(&r.key);
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    let mut seen: BTreeSet<&RowKey> = BTreeSet::new();
    while let Some(k) = stack.pop() {
        if !seen.insert(k) {
            continue;
        }
        if let Some(kids) = children.get(k)
            && !kids.is_empty()
        {
            out.push(k.clone());
            for &kid in kids {
                stack.push(kid);
            }
        }
    }
    out
}

/// Every key in `inputs` that has at least one child (for `View ▸ Collapse All`).
pub(crate) fn all_foldable_keys(inputs: &[TreeRowInput]) -> Vec<RowKey> {
    let present: BTreeSet<&RowKey> = inputs.iter().map(|r| &r.key).collect();
    let mut parents: BTreeSet<RowKey> = BTreeSet::new();
    for r in inputs {
        if let Some(p) = &r.parent
            && p != &r.key
            && present.contains(p)
        {
            parents.insert(p.clone());
        }
    }
    parents.into_iter().collect()
}

fn fold_summary_head(summary: &FoldSummary) -> String {
    if summary.screens == summary.total && summary.screens > 0 {
        olo_kit::words::count(summary.screens as u64, "1 screen", "{n} screens")
    } else if summary.agents == summary.total && summary.agents > 0 {
        olo_kit::words::count(summary.agents as u64, "1 agent", "{n} agents")
    } else if summary.terminals == summary.total && summary.terminals > 0 {
        olo_kit::words::count(summary.terminals as u64, "1 terminal", "{n} terminals")
    } else {
        olo_kit::words::count(summary.total as u64, "1 item", "{n} items")
    }
}

/// Human-readable summary line for a folded parent row (localized via `olo_kit::words`).
pub(crate) fn fold_summary_line(summary: &FoldSummary) -> String {
    let mut parts = vec![fold_summary_head(summary)];
    if summary.screens > 0 && summary.screens != summary.total {
        parts.push(olo_kit::words::count(summary.screens as u64, "1 screen", "{n} screens"));
    }
    if summary.working > 0 {
        parts.push(olo_kit::words::count(summary.working as u64, "1 working", "{n} working"));
    }
    if summary.needing > 0 {
        parts.push(olo_kit::words::count(summary.needing as u64, "1 needs you", "{n} need you"));
    }
    let mut out = parts.join(", ");
    if summary.stopped_hidden > 0 {
        let hidden = olo_kit::words::count(summary.stopped_hidden as u64, "1 stopped, hidden", "{n} stopped, hidden");
        out = format!("{out} · {hidden}");
    }
    out
}

// ---- Shared Filter Control (used by Sidebar and Agent Screens) -------------

/// Build the Filter popup menu for both Sidebar (with facets) and Agent Screens (no facets).
pub(crate) fn build_filter_menu(query_text: &str, facets: &[Facet], show_stopped: bool, stopped_count: usize) -> Menu {
    let mut popup = Menu::new("Filter").item("Show Stopped", "toggle:stopped").checked(show_stopped);
    if stopped_count > 0 {
        popup = popup.detail(style::thousands(stopped_count));
    }

    if !facets.is_empty() {
        let keys = facet_keys(facets);
        let q = Query::parse(query_text, &keys);

        // Put State items directly in the menu for one-click access.
        if let Some(state_facet) = facets.iter().find(|f| f.key == "state") {
            let chosen = state_facet.selection(&q);
            popup = popup.separator();
            for v in &state_facet.values {
                popup = popup.item(v.label.clone(), format!("facet:state:{}", v.value)).checked(chosen.checked(&v.value));
                if let Some(n) = v.count
                    && n > 0
                {
                    popup = popup.detail(style::thousands(n));
                }
            }
        }

        // Remaining facets (Harness, Tag) sit cleanly in submenus right below.
        let rest: Vec<&Facet> = facets.iter().filter(|f| f.key != "state").collect();
        if !rest.is_empty() {
            popup = popup.separator();
            for f in rest {
                let chosen = f.selection(&q);
                let mut sub = Menu::new(f.label.clone()).item(f.any.clone(), format!("any:{}", f.key)).checked(chosen.is_empty()).separator();
                for v in &f.values {
                    sub = sub.item(v.label.clone(), format!("facet:{}:{}", f.key, v.value)).checked(chosen.checked(&v.value));
                    if let Some(n) = v.count
                        && n > 0
                    {
                        sub = sub.detail(style::thousands(n));
                    }
                }
                popup = popup.submenu(sub);
            }
        }
    }

    if !query_text.trim().is_empty() {
        popup = popup.separator().item("Clear Filter", "clear");
    }
    popup
}

/// Apply a command chosen from [`build_filter_menu`], returning either a toggle of
/// `show_stopped` or a new query string for the `SearchField`.
pub(crate) enum FilterChoice {
    ToggleStopped,
    SetQuery(String),
}

pub(crate) fn apply_filter_menu_command(cmd: &str, query_text: &str, facets: &[Facet]) -> Option<FilterChoice> {
    if cmd == "toggle:stopped" {
        return Some(FilterChoice::ToggleStopped);
    }
    if cmd == "clear" {
        return Some(FilterChoice::SetQuery(String::new()));
    }
    let keys = facet_keys(facets);
    if let Some(key) = cmd.strip_prefix("any:") {
        let mut next = query_text.to_owned();
        set_filter(&mut next, &keys, key, &[]);
        return Some(FilterChoice::SetQuery(next));
    }
    if let Some(rest) = cmd.strip_prefix("facet:")
        && let Some((key, val)) = rest.split_once(':')
        && let Some(facet) = facets.iter().find(|f| f.key == key)
    {
        let q = Query::parse(query_text, &keys);
        let refs = facet.selection(&q).toggled(val);
        let mut next = query_text.to_owned();
        set_filter(&mut next, &keys, key, &refs);
        return Some(FilterChoice::SetQuery(next));
    }
    None
}

/// Shared compact `[SearchField] [Filter ▾]` row used in both the project sidebar and
/// Agent Screens.
///
/// - Fits in a single `CONTROL_HEIGHT` (24 pt) row down to `SIDEBAR_MIN` (204 pt) in all
///   13 languages.
/// - `Down` in the `SearchField` (when suggestions are not open) calls `on_down` to move
///   focus into the list below.
/// - Clicking the Filter button opens [`build_filter_menu`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_row(
    id: &'static str,
    search: &Child<SearchField>,
    query_text: String,
    facets: Rc<Vec<Facet>>,
    show_stopped: bool,
    stopped_count: usize,
    on_toggle_stopped: impl Fn(&mut WindowCx) + 'static,
    on_set_query: impl Fn(String, &mut WindowCx) + 'static,
    on_down: impl Fn(&mut WindowCx) + 'static,
) -> Element {
    let keys = facet_keys(&facets);
    let q = Query::parse(&query_text, &keys);
    let has_facet_filter = facets.iter().any(|f| !q.values(&f.key).is_empty() || !q.left_out(&f.key).is_empty());
    let active = show_stopped || has_facet_filter;

    let mut summary_parts: Vec<String> = Vec::new();
    if show_stopped {
        summary_parts.push(olo_kit::words::tr("Show Stopped").to_owned());
    }
    for f in facets.iter() {
        let vals = f.selection(&q).labels();
        if !vals.is_empty() {
            let joined = vals.join(", ");
            summary_parts.push(format!("{}: {}", f.label, joined));
        }
    }
    let summary: SharedString = if summary_parts.is_empty() { olo_kit::words::tr("Running only").into() } else { summary_parts.join(" · ").into() };
    let tip: SharedString = if summary_parts.is_empty() {
        olo_kit::words::tr("Filter").into()
    } else {
        format!("{}: {}", olo_kit::words::tr("Filter"), summary).into()
    };

    let on_toggle_stopped = Rc::new(on_toggle_stopped);
    let on_set_query = Rc::new(on_set_query);
    let btn = control(SharedString::from(format!("{id}-filter")), FILTER_BTN_W, m::CONTROL_HEIGHT, move |g, r, s| {
        let p = theme::palette();
        let base = if active { olo_theme::mix(p.keyboard_navigation, p.menu_background, 0.82) } else { p.menu_background };
        let inner = style::inset(g, r, 1.0);
        style::vgradient(g, inner, style::tint(base, 0.82), style::shade(&p, base, 1.05));
        style::frame_rect(g, r, style::shade(&p, p.panel_background, 1.55));
        style::bevel(g, inner, style::c(p.shine), style::shade(&p, base, 1.2));

        let ink = style::c(p.control_text);
        let cy = style::snap_coord(g, r.center().y);
        // Pixel-snapped BeOS funnel glyph at the left of the button.
        let fx = style::snap_coord(g, r.left() + px(11.0));
        let top = style::snap_coord(g, cy - px(4.0));
        let neck = style::snap_coord(g, cy + px(0.5));
        let bot = style::snap_coord(g, cy + px(4.5));
        let mut funnel = PathBuilder::fill();
        funnel.move_to(point(fx - px(5.0), top));
        funnel.line_to(point(fx + px(5.0), top));
        funnel.line_to(point(fx + px(1.5), neck));
        funnel.line_to(point(fx + px(1.5), bot));
        funnel.line_to(point(fx - px(1.5), bot - px(1.0)));
        funnel.line_to(point(fx - px(1.5), neck));
        funnel.close();
        if let Ok(path) = funnel.build() {
            g.paint_path(path, ink);
        }

        // Standard dropdown triangle on the right of the button.
        let ax = style::snap_coord(g, r.right() - px(7.5));
        let ay = style::snap_coord(g, r.center().y);
        let mut arrow = PathBuilder::fill();
        arrow.move_to(point(ax - px(3.0), ay - px(1.5)));
        arrow.line_to(point(ax + px(3.0), ay - px(1.5)));
        arrow.line_to(point(ax, ay + px(2.0)));
        arrow.close();
        if let Ok(path) = arrow.build() {
            g.paint_path(path, ink);
        }

        if s.focused {
            let line = Bounds::new(point(r.left() + px(4.0), r.bottom() - px(4.0)), olo_kit::size(r.size.width - px(8.0), px(1.0)));
            style::fill_rect(g, line, style::c(p.keyboard_navigation));
        }
    })
    .look((active, summary.clone()))
    .focusable()
    .pointing()
    .tip(tip)
    .agent_value("ComboBox", "Filter", summary)
    .on_click(move |_, cx| {
        let anchor = cx.listener_bounds();
        let on_toggle = on_toggle_stopped.clone();
        let on_query = on_set_query.clone();
        open_filter(cx, anchor, false, query_text.clone(), facets.clone(), show_stopped, stopped_count, move |choice, cx| match choice {
            FilterChoice::ToggleStopped => on_toggle(cx),
            FilterChoice::SetQuery(next) => on_query(next, cx),
        });
    })
    .into_element()
    .on_bounds_changed(move |bounds, cx| {
        cx.window_state::<Anchors>().0[usize::from(id == "screens")] = Some(*bounds);
    });

    // `SearchField` intercepts `down` in `capture_key_down` while its suggestion list is open;
    // any `down` that bubbles here means no suggestions are showing, so move focus into the list.
    let field_wrap = div()
        .flex_1()
        .min_w(px(60.0))
        .on_key_down(move |e: &KeyDownEvent, wcx| {
            if e.keystroke.key == "down" && !e.keystroke.modifiers.modified() {
                on_down(wcx);
                wcx.stop_propagation();
            }
        })
        .child(search);

    div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().flex_shrink_0().child(field_wrap).child(btn).into_element()
}

#[derive(Default)]
struct Anchors([Option<Bounds<Pixels>>; 2]);

#[allow(clippy::too_many_arguments)]
fn open_filter(cx: &mut WindowCx, anchor: Bounds<Pixels>, keyboard: bool, text: String, facets: Rc<Vec<Facet>>, stopped: bool, count: usize, choose: impl Fn(FilterChoice, &mut WindowCx) + 'static) {
    let popup = build_filter_menu(&text, &facets, stopped, count);
    let window = menu::popup(cx, popup, anchor, Corner::BottomLeft, move |cmd, cx| {
        if let Some(choice) = apply_filter_menu_command(cmd, &text, &facets) {
            choose(choice, cx);
        }
    });
    if keyboard && let Some(window) = window {
        window.update(cx, |menu, cx| menu.select_first(cx));
    }
}

impl crate::ArmadaApp {
    pub(super) fn open_filter_options(&self, screens: bool, cx: &mut olo_kit::Cx<Self>) {
        use crate::{Msg, screens_tab::ScreensMsg};
        let Some(anchor) = cx.window_state::<Anchors>().0[usize::from(screens)] else { return };
        let (text, facets, stopped, total) = if screens {
            let pane = &self.screens_pane;
            (pane.query().to_owned(), Rc::default(), pane.show_stopped(), pane.stopped_total)
        } else {
            let ids = self
                .side_inputs
                .iter()
                .filter_map(|row| match &row.key {
                    RowKey::Screen(id) => self.screens_pane.project_screen(id),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (self.sidebar_query.clone(), sidebar_facets(&self.agents, &ids), self.sidebar_show_stopped, self.side_inputs.iter().filter(|row| row.is_stopped).count())
        };
        let view = cx.view_ref();
        open_filter(cx, anchor, true, text, facets, stopped, total, move |choice, cx| {
            let msg = match (screens, choice) {
                (true, FilterChoice::ToggleStopped) => Msg::Screens(ScreensMsg::ShowStopped(!stopped)),
                (true, FilterChoice::SetQuery(next)) => Msg::Screens(ScreensMsg::Filtered(next)),
                (false, FilterChoice::ToggleStopped) => Msg::SidebarShowStopped(!stopped),
                (false, FilterChoice::SetQuery(next)) => Msg::SidebarFiltered(next),
            };
            view.send(cx, msg);
        });
    }
}

/// The footer under the agent list. Keep both boxes as tall as Dismiss Item.
/// At 1.25× the top of a small button rounds half a pixel away when centred.
pub(crate) fn stopped_hidden_strip(hidden_stopped: usize, on_show: impl Fn(&ClickEvent, &mut WindowCx) + 'static) -> Element {
    let text = olo_kit::words::count(hidden_stopped as u64, "1 stopped, hidden", "{n} stopped, hidden");
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(m::TIGHT))
        .w_full()
        .flex_shrink_0()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pl(px(m::WINDOW_INSET - m::SPACING))
                .child(olo_kit::widgets::StringView::new(text).small(true).dim(true).cut(true).beside(style::PLAIN_SIZE).height(m::CONTROL_HEIGHT)),
        )
        .child(olo_kit::widgets::Button::new("Show").min_width(0.0).id("sidebar-show-stopped").on_click(on_show))
        .into_element()
}

/// The guides down a tree row (`b`) drawn at `depth`: one at the latch of every level it is
/// under, the row's whole height, so each branch's line runs unbroken to its last row.
pub(crate) fn paint_tree_guides(g: &mut olo_kit::Painter, b: Bounds<Pixels>, depth: usize, p: &olo_theme::Palette) {
    let ink = crate::shell::tree_guide(p);
    for level in 0..depth {
        style::vline(g, b.left() + px(latch_centre(level)), b.top(), b.bottom(), ink);
    }
}

/// A tree row's name from `x`, cut at its end for `room`. Its whole is in a tip where it is
/// cut; in its place, where the row stands deeper than it is drawn, the `way` to it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_tree_name(g: &mut olo_kit::Painter, x: Pixels, y: Pixels, name: &str, weight: olo_kit::FontWeight, ink: olo_kit::Hsla, room: Pixels, way: Option<String>) {
    let font = style::ui_font(weight);
    let room = room.max(px(0.0));
    let Some(way) = way else {
        style::label_fit(g, x, y, style::Align::Left, name.to_owned(), style::PLAIN_SIZE, font, ink, room);
        return;
    };
    let shown = style::fit(g, name.to_owned().into(), style::PLAIN_SIZE, &font, room);
    let at = style::label(g, x, y, style::Align::Left, shown, style::PLAIN_SIZE, font, ink);
    g.note_cut(way.into(), at);
}

/// Whether `click_x` (relative to the list's left edge) falls in the disclosure latch hit
/// zone for a row drawn at `depth`.
pub(crate) fn in_latch_hit_zone(row_left: Pixels, click_x: Pixels, depth: usize) -> bool {
    // (Round its latch, and ending a point before its mark.)
    let centre = f32::from(row_left) + latch_centre(depth);
    let cx = f32::from(click_x);
    cx >= centre - 9.0 && cx <= centre + 7.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use olo_kit::{MouseButton, WindowHandle};
    use std::{sync::mpsc, time::Duration};

    const WAIT: Duration = Duration::from_secs(60);

    fn ask<V: View, R: Send + 'static>(window: &WindowHandle<V>, f: impl FnOnce(&mut V, &mut Cx<V>) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        window.update(move |app, cx| {
            let answer = f(app, cx);
            cx.after_flush(move |_| {
                let _ = tx.send(answer);
            });
        });
        rx.recv_timeout(WAIT).expect("window looper answers")
    }

    fn make_agent(handle: &str, parent: Option<&str>, cli: CliKind, state: AgentState) -> AgentView {
        serde_json::from_value(serde_json::json!({
            "agent_id": handle,
            "handle": handle,
            "tree_id": "t",
            "parent_handle": parent,
            "cli": cli,
            "cwd": "/var/tmp",
            "state": state,
            "updated_at": 0
        }))
        .unwrap()
    }

    fn make_terminal(handle: &str, state: AgentState) -> AgentView {
        let mut a = make_agent(handle, None, CliKind::Command, state);
        a.role = Some(TERMINAL_ROLE.into());
        a
    }

    fn open_with_agents(agents: Vec<AgentView>, saved: Option<SavedWindowState>) -> WindowHandle<ArmadaApp> {
        olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| app_with_agents(agents, saved, cx))
    }

    fn app_with_agents(agents: Vec<AgentView>, saved: Option<SavedWindowState>, cx: &mut Cx<ArmadaApp>) -> ArmadaApp {
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let mut app = ArmadaApp::with_config(saved, config, cx);
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        app.conn = Some(Arc::new(ArmadaConn::LocalUnix { sock_path: crate::test_dir::nowhere(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT }));
        app.status = Some(crate::projects::test_host::status(true));
        app.ever_connected = true;
        app.active_tree = Some("t".into());
        app.trees = vec![
            TreeSummary {
                tree_id: "t".into(),
                name: "Website".into(),
                root_cwd: "/var/tmp".into(),
                owner_role_handle: None,
                lead: Some("lead".into()),
                total_agents: agents.len(),
                live_agents: agents.iter().filter(|a| a.state.is_live()).count(),
                attention_count: 0,
                pins_wanting: 0,
                accent: None,
            },
            TreeSummary {
                tree_id: "p2".into(),
                name: "Billing".into(),
                root_cwd: "/var/tmp".into(),
                owner_role_handle: None,
                lead: Some("billing-lead".into()),
                total_agents: 2,
                live_agents: 1,
                attention_count: 0,
                pins_wanting: 0,
                accent: None,
            },
        ];
        app.agents = agents;
        app
    }

    /// The tree's row of `handle`, as agents read it.
    fn row_of(window: &WindowHandle<ArmadaApp>, handle: &str) -> olo_kit_base::commands::UiNode {
        ask(window, |_, _| ());
        let named = format!("{handle} ");
        olo_kit::lint::nodes(window).into_iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with(&named))).unwrap_or_else(|| panic!("{handle}'s row isn't drawn"))
    }

    /// Presses the latch of `handle`'s row, drawn at `depth`.
    fn press_latch(window: &WindowHandle<ArmadaApp>, handle: &str, depth: usize) {
        let row = row_of(window, handle);
        let at = point(px(row.x + latch_centre(depth)), px(row.y + 13.0));
        ask(window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        ask(window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(WAIT).unwrap();
        ask(window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(WAIT).unwrap();
    }

    fn tree_row_handles(window: &WindowHandle<ArmadaApp>) -> Vec<String> {
        ask(window, |_, _| ());
        ask(window, |app, _| {
            app.side_rows
                .iter()
                .map(|r| match &r.key {
                    RowKey::Agent(h) => h.clone(),
                    RowKey::Files(id) => format!("files:{id}"),
                    RowKey::Screen(id) => format!("screen:{id}"),
                })
                .collect()
        })
    }

    #[test]
    fn parent_cycles_keep_each_agent_in_the_project_and_fleet_once() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open_with_agents(Vec::new(), None);
        let (selected, destinations) = ask(&window, |app, cx| {
            // A child may arrive before the loop its parent belongs to.
            let mut agents = vec![
                make_agent("leaf", Some("beta"), CliKind::Claude, AgentState::Idle),
                make_agent("alpha", Some("beta"), CliKind::Claude, AgentState::Idle),
                make_agent("beta", Some("alpha"), CliKind::Claude, AgentState::Idle),
                make_agent("solo", Some("solo"), CliKind::Claude, AgentState::Idle),
            ];
            for a in &mut agents {
                a.status_note = Some("Reading".into());
            }
            agents.push(make_agent("old", None, CliKind::Claude, AgentState::Stopped));
            app.sidebar_show_stopped = false;
            app.apply_snapshot(FullSnapshot { active_tree: Some("t".into()), agents, project_only: true, ..Default::default() }, false, cx);
            (app.selected_agent.clone(), crate::projects::test_host::read_menu(&app.fleet_destinations()))
        });
        let rows = tree_row_handles(&window);
        ask(&window, |app, cx| app.message(Msg::ToggleFold(RowKey::Agent("alpha".into()), false), cx));
        let folded = tree_row_handles(&window);
        ask(&window, |app, cx| app.message(Msg::ShowAgent("alpha".into()), cx));
        let shown = tree_row_handles(&window);
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered("leaf".into()), cx));
        let filtered = tree_row_handles(&window);
        ask(&window, |app, cx| {
            app.message(Msg::SidebarFiltered(String::new()), cx);
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Fleet;
            cx.invalidate();
        });
        let nodes = olo_kit::lint::nodes(&window);
        window.close();
        let handles = ["alpha", "beta", "leaf", "solo"];
        let ships: Vec<_> = nodes.iter().filter(|n| n.role == "Button").filter_map(|n| n.name.as_deref()?.strip_suffix(": Reading")).collect();
        assert_eq!(selected.as_deref(), Some("alpha"), "rows {rows:?}, destinations {destinations:?}, Fleet {ships:?}");
        assert_eq!(rows, handles);
        assert_eq!(folded, ["alpha", "solo"]);
        assert_eq!(shown, folded);
        assert_eq!(filtered, ["alpha", "beta", "leaf"]);
        for handle in handles {
            assert_eq!(destinations.iter().filter(|d| *d == handle).count(), 1, "{destinations:?}");
            assert_eq!(ships.iter().filter(|s| **s == handle).count(), 1, "{ships:?}");
        }
    }

    #[test]
    fn the_filter_menu_lines_up_single_and_double_digit_counts() {
        let _lint = olo_kit::lint::Lint::new();
        let mut agents: Vec<_> = (0..12).map(|i| make_agent(&format!("agent-{i}"), None, CliKind::Command, AgentState::Working)).collect();
        agents.push(make_agent("idle", None, CliKind::Command, AgentState::Idle));
        let window = open_with_agents(agents, None);
        olo_kit::lint::settle(&window);
        let lines = ask(&window, |app, cx| {
            let popup = build_filter_menu("", &sidebar_facets(&app.agents, &[]), false, 0);
            let anchor = Bounds::new(point(px(20.), px(60.)), olo_kit::size(px(100.), px(m::CONTROL_HEIGHT)));
            let menu = menu::popup(cx, popup, anchor, Corner::BottomLeft, |_, _| {}).expect("the filter menu opens");
            menu.with(cx, olo_kit::review::drawn_text).expect("the open menu draws")
        });
        window.close();
        let right = |value: &str| lines.iter().find(|line| line.label == value).unwrap_or_else(|| panic!("missing {value} in {lines:?}")).rect.max.x;
        assert!((right("1") - right("12")).abs() < 1., "the counts end at {} and {}", right("1"), right("12"));
    }

    /// Fault-first test: typing in the sidebar's filter field narrows the tree's rows and
    /// keeps matching rows' ancestors. Failed on e57f5b58f before the field existed.
    #[test]
    fn sidebar_search_field_types_and_narrows_tree_rows() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open_with_agents(
            vec![
                make_agent("lead", None, CliKind::Claude, AgentState::Idle),
                make_agent("b-api", Some("lead"), CliKind::Codex, AgentState::Working),
                make_agent("b-web", Some("lead"), CliKind::Claude, AgentState::Idle),
            ],
            None,
        );
        ask(&window, |app, cx| {
            app.selected_agent = Some("lead".into());
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        let nodes = olo_kit::lint::nodes(&window);
        let field = nodes
            .iter()
            .find(|n| n.role == "TextInput" && n.name.as_deref().is_some_and(|name| name.contains("Filter")))
            .expect("sidebar must draw a Filter search TextInput above the tree");
        let at = point(px(field.x + 20.0), px(field.y + field.height / 2.0));
        ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(WAIT).unwrap();
        ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(WAIT).unwrap();
        assert!(ask(&window, |app, cx| app.sidebar_search.read(cx).is_focused(cx)), "clicking Filter search field focuses it");
        for ch in ["a->a", "p->p", "i->i"] {
            ask(&window, move |_, cx| cx.headless_key(ch)).recv_timeout(WAIT).unwrap();
        }
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-api"], "typing api must keep matching row and its ancestor");

        // Escape clears the query and restores all running rows.
        ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(WAIT).unwrap();
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-api", "b-web"]);
        // Second Escape blurs the empty search field.
        ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(WAIT).unwrap();
        assert!(!ask(&window, |app, cx| app.sidebar_search.read(cx).is_focused(cx)), "second Escape blurs empty search field");
        window.close();
    }

    #[test]
    fn stopped_hidden_by_default_idle_shown_parent_and_shown_kept_and_persisted() {
        let _lint = olo_kit::lint::Lint::new();
        let mut a_stopped_parent = make_agent("b-parent", Some("lead"), CliKind::Claude, AgentState::Stopped);
        a_stopped_parent.status_note = Some("paused parent".into());
        let window = open_with_agents(
            vec![
                make_agent("lead", None, CliKind::Claude, AgentState::Idle),
                make_agent("b-work", Some("lead"), CliKind::Codex, AgentState::Working),
                make_agent("b-idle", Some("lead"), CliKind::Pi, AgentState::Idle),
                make_agent("b-stopped", Some("lead"), CliKind::Claude, AgentState::Stopped),
                make_agent("b-exited", Some("lead"), CliKind::Claude, AgentState::Exited { code: 1 }),
                make_agent("b-done", Some("lead"), CliKind::Claude, AgentState::Done),
                make_terminal("term-live", AgentState::Idle),
                make_terminal("term-dead", AgentState::Exited { code: 0 }),
                a_stopped_parent,
                make_agent("b-child-live", Some("b-parent"), CliKind::Antigravity, AgentState::Working),
            ],
            None,
        );
        ask(&window, |app, cx| {
            app.selected_agent = Some("b-work".into());
            cx.invalidate();
        });
        let rows = tree_row_handles(&window);
        // Running + idle + stopped parent of a running child are shown; stopped/exited/done leaves hidden.
        assert!(rows.contains(&"lead".into()));
        assert!(rows.contains(&"b-work".into()));
        assert!(rows.contains(&"b-idle".into()), "idle must be shown by default");
        assert!(rows.contains(&"term-live".into()), "running terminal must be shown");
        assert!(rows.contains(&"b-parent".into()), "stopped parent of running child must be kept");
        assert!(rows.contains(&"b-child-live".into()));
        assert!(!rows.contains(&"b-stopped".into()), "stopped agent must be hidden by default");
        assert!(!rows.contains(&"b-exited".into()), "failed/exited agent must be hidden by default");
        assert!(!rows.contains(&"b-done".into()), "done agent must be hidden by default");
        assert!(!rows.contains(&"term-dead".into()), "ended terminal must be hidden by default");

        // Hidden count strip names the 4 hidden stopped items.
        let nodes = olo_kit::lint::nodes(&window);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("4 stopped, hidden")), "must show hidden stopped count strip");

        // Stopping the currently shown agent keeps its row visible until another is chosen.
        ask(&window, |app, cx| {
            if let Some(a) = app.agents.iter_mut().find(|a| a.handle == "b-work") {
                a.state = AgentState::Stopped;
            }
            cx.invalidate();
        });
        assert!(tree_row_handles(&window).contains(&"b-work".into()), "shown agent stays visible when it stops");
        assert_eq!(ask(&window, |app, _| app.selected_agent.clone()), Some("b-work".into()));

        // Selecting another agent hides the stopped b-work.
        ask(&window, |app, cx| {
            app.choose_agent("b-idle".into());
            cx.invalidate();
        });
        assert!(!tree_row_handles(&window).contains(&"b-work".into()), "stopped agent hides once another is selected");

        // Turning on Show Stopped brings all stopped rows back and survives project switch + save_state.
        ask(&window, |app, cx| app.message(Msg::SidebarShowStopped(true), cx));
        let all = tree_row_handles(&window);
        for expected in ["b-stopped", "b-exited", "b-done", "b-work", "term-dead"] {
            assert!(all.contains(&expected.into()), "{expected} must appear when Show Stopped is on");
        }
        // Selecting a shown stopped agent offers Start / Resume in its menu.
        ask(&window, |app, cx| {
            app.choose_agent("b-stopped".into());
            cx.invalidate();
        });
        let can_start = ask(&window, |app, _| {
            let menu = app.agent_menu();
            menu.items.iter().any(|item| matches!(item, olo_kit::MenuItem::Action(a) if a.command == "agent.start" && a.enabled))
        });
        assert!(can_start, "shown stopped row must offer Start / Resume in its menu");
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered("b-stopped".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-stopped"]);

        // Switching project resets search query to empty, keeps Show Stopped on.
        ask(&window, |app, cx| app.set_active_tree(Some("p2".into()), cx));
        assert!(ask(&window, |app, _| app.sidebar_show_stopped), "Show Stopped survives project switch");
        assert_eq!(ask(&window, |app, _| app.sidebar_query.clone()), "", "search query starts empty on project switch");

        // SavedWindowState preserves Show Stopped across restart.
        let saved: SavedWindowState = ask(&window, |app, cx| serde_json::from_str(&app.save_state(cx).unwrap()).unwrap());
        assert!(saved.sidebar_show_stopped);
        window.close();

        let restored = open_with_agents(vec![make_agent("lead", None, CliKind::Claude, AgentState::Stopped)], Some(saved));
        assert!(ask(&restored, |app, _| app.sidebar_show_stopped), "Show Stopped survives restart");
        assert_eq!(tree_row_handles(&restored), vec!["lead"]);
        restored.close();
    }

    #[test]
    fn filters_keep_ancestors_keep_shown_agent_and_keep_tab_badges_whole() {
        let _lint = olo_kit::lint::Lint::new();
        let mut b_api = make_agent("b-api", Some("lead"), CliKind::Codex, AgentState::Working);
        b_api.tags = vec!["backend".into()];
        b_api.status_note = Some("migrating billing".into());
        let b_ask = make_agent(
            "b-ask",
            Some("lead"),
            CliKind::Claude,
            AgentState::WaitingQuestion(olo_armada_proto::QuestionBox {
                question_id: "q1".into(),
                prompt: "Proceed?".into(),
                options: vec!["Yes".into()],
                queued: false,
                raised_at: 0,
                dialog: None,
            }),
        );
        let b_stopped = make_agent("b-old", Some("lead"), CliKind::Pi, AgentState::Stopped);
        let window = open_with_agents(
            vec![make_agent("lead", None, CliKind::Claude, AgentState::Idle), b_api, b_ask, b_stopped],
            None,
        );
        ask(&window, |app, cx| {
            app.choose_agent("b-ask".into());
            cx.invalidate();
        });
        assert_eq!(ask(&window, |app, _| app.tab_badges().0[0].as_ref().map(|(c, _)| c.to_string())), Some("1".into()));

        // Filter by tag + harness + status note: hides b-ask from sidebar, keeps b-ask shown in Agent tab and keeps badge at 1.
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered("harness:codex tag:backend billing".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-api"]);
        assert_eq!(ask(&window, |app, _| app.selected_agent.clone()), Some("b-ask".into()), "shown agent stays shown when filtered out");
        assert_eq!(
            ask(&window, |app, _| app.tab_badges().0[0].as_ref().map(|(c, _)| c.to_string())),
            Some("1".into()),
            "tab badge must count whole project, never filtered rows"
        );

        // Positive state:stopped query reveals stopped rows even while Show Stopped is off.
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered("state:stopped".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-old"]);
        assert!(!ask(&window, |app, _| app.sidebar_show_stopped), "state:stopped query must not mutate Show Stopped");

        // Clearing filter restores b-ask lit in the tree.
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered(String::new()), cx));
        let sel_row = ask(&window, |app, _| app.agent_list.state().single().and_then(|i| app.side_rows.get(i)).and_then(|r| r.key.as_agent().map(str::to_owned)));
        assert_eq!(sel_row, Some("b-ask".into()), "shown agent's row comes back lit when filter clears");

        // SavedWindowState keeps active sidebar query across reload.
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered("state:waiting".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-ask"]);
        let saved: SavedWindowState = ask(&window, |app, cx| serde_json::from_str(&app.save_state(cx).unwrap()).unwrap());
        assert_eq!(saved.sidebar_query, "state:waiting");
        window.close();
    }

    #[test]
    fn tree_folding_keys_summaries_hoisted_attention_search_restore_and_persistence() {
        let _lint = olo_kit::lint::Lint::new();
        let deep_ask = make_agent(
            "b-leaf",
            Some("b-mid"),
            CliKind::Claude,
            AgentState::WaitingApproval(serde_json::from_value(serde_json::json!({
                "approval_id": "ap1",
                "tool": "bash",
                "summary": "Run tests?",
                "choices": [],
                "raw_box": "",
                "raised_at": 0
            }))
            .unwrap()),
        );
        let window = open_with_agents(
            vec![
                make_agent("lead", None, CliKind::Claude, AgentState::Idle),
                make_agent("b-mid", Some("lead"), CliKind::Codex, AgentState::Idle),
                make_agent("b-work", Some("b-mid"), CliKind::Antigravity, AgentState::Working),
                deep_ask,
                make_agent("b-old", Some("b-mid"), CliKind::Pi, AgentState::Stopped),
            ],
            None,
        );
        ask(&window, |app, cx| {
            app.choose_agent("b-leaf".into());
            cx.invalidate();
        });
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid", "b-leaf", "b-work"]);

        // Fold b-mid: hides b-leaf and b-work, shows summary + hoisted attention, and lights b-mid while keeping b-leaf shown.
        ask(&window, |app, cx| app.message(Msg::ToggleFold(RowKey::Agent("b-mid".into()), false), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid"]);
        assert_eq!(ask(&window, |app, _| app.selected_agent.clone()), Some("b-leaf".into()));
        let lit = ask(&window, |app, _| app.agent_list.state().single().and_then(|i| app.side_rows.get(i)).and_then(|r| r.key.as_agent().map(str::to_owned)));
        assert_eq!(lit, Some("b-mid".into()), "folded parent must be lit in place of selected descendant");
        let summary = ask(&window, |app, _| app.side_rows.iter().find(|r| r.key.as_agent() == Some("b-mid")).and_then(|r| r.fold_summary.clone())).unwrap();
        assert_eq!(summary.total, 2);
        assert_eq!(summary.working, 1);
        assert_eq!(summary.needing, 1);
        assert_eq!(summary.stopped_hidden, 1);
        assert_eq!(summary.attention, AttentionSeverity::Warning);
        assert_eq!(fold_summary_line(&summary), "2 agents, 1 working, 1 needs you · 1 stopped, hidden");

        // Search opens folded b-mid to show matching b-work, then clearing restores the fold.
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered("b-work".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid", "b-work"]);
        let waiting = || olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "ListItem" && n.name.as_deref() == Some("Waiting on you"));
        let shortcut = waiting().expect("the filter hid a pending approval");
        assert_eq!(shortcut.value.as_deref(), Some("1"));
        let at = point(px(shortcut.x + 12.), px(shortcut.y + shortcut.height / 2.));
        let sent = ask(&window, move |_, cx| {
            cx.headless_click(at);
            cx.headless_move(at, None, Default::default())
        });
        sent.recv_timeout(WAIT).expect("the display thread sent the click");
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid", "b-leaf"]);
        assert!(waiting().is_none(), "the waiting child already shows");
        let saved = ask(&window, |app, cx| {
            let leaf = app.agents.iter_mut().find(|a| a.handle == "b-leaf").unwrap();
            let old = std::mem::replace(&mut leaf.state, AgentState::Idle);
            cx.invalidate();
            old
        });
        assert!(tree_row_handles(&window).is_empty());
        assert!(waiting().is_none());
        ask(&window, move |app, cx| {
            app.agents.iter_mut().find(|a| a.handle == "b-leaf").unwrap().state = saved;
            cx.invalidate();
        });
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid", "b-leaf"]);
        ask(&window, |app, cx| app.message(Msg::SidebarFiltered(String::new()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid"], "clearing search restores saved fold");

        // Option-click recursive fold on lead folds both lead and b-mid; View Expand All opens all.
        ask(&window, |app, cx| app.message(Msg::ToggleFold(RowKey::Agent("lead".into()), true), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead"]);
        ask(&window, |app, cx| app.message(Msg::RunCommand("tree.open-all".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid", "b-leaf", "b-work"]);

        // View Collapse All folds lead and b-mid; choosing b-leaf via ShowAgent unfolds ancestors.
        ask(&window, |app, cx| app.message(Msg::RunCommand("tree.fold-all".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead"]);
        ask(&window, |app, cx| app.message(Msg::ShowAgent("b-leaf".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid", "b-leaf", "b-work"]);

        // Keyboard Left folds open parent, Left on folded child moves to parent, Right opens.
        ask(&window, |app, cx| {
            app.choose_agent("b-mid".into());
            app.agent_list.focus(cx);
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        ask(&window, |_, cx| cx.headless_key("left")).recv_timeout(WAIT).unwrap();
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid"], "Left folds open parent");
        ask(&window, |_, cx| cx.headless_key("left")).recv_timeout(WAIT).unwrap();
        assert_eq!(ask(&window, |app, _| app.selected_agent.clone()), Some("lead".into()), "Left on folded child moves to parent");
        ask(&window, |_, cx| cx.headless_key("down")).recv_timeout(WAIT).unwrap();
        ask(&window, |_, cx| cx.headless_key("right")).recv_timeout(WAIT).unwrap();
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid", "b-leaf", "b-work"], "Right opens folded parent");

        // Clicking a parent's disclosure latch toggles folding without moving selection or stealing terminal focus.
        ask(&window, |app, cx| {
            app.choose_agent("b-leaf".into());
            app.tab = MainTab::Agent;
            app.terminal.update(cx, |t, cx| t.take_keyboard(cx));
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        let b_mid_row = olo_kit::lint::nodes(&window)
            .into_iter()
            .find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with("b-mid")))
            .expect("b-mid row must be drawn");
        let latch_x = b_mid_row.x + latch_centre(1);
        let latch_y = b_mid_row.y + 13.0;
        let at = point(px(latch_x), px(latch_y));
        ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(WAIT).unwrap();
        ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)).recv_timeout(WAIT).unwrap();
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid"], "clicking b-mid latch must fold it");
        assert_eq!(ask(&window, |app, _| app.selected_agent.clone()), Some("b-leaf".into()), "clicking latch must not move selection");
        assert!(!ask(&window, |app, cx| app.agent_list.is_focused(cx)), "clicking latch must not leave keyboard on the sidebar list");

        // Folds survive project switch and SavedWindowState restart.
        ask(&window, |app, cx| app.set_active_tree(Some("p2".into()), cx));
        ask(&window, |app, cx| app.set_active_tree(Some("t".into()), cx));
        assert_eq!(tree_row_handles(&window), vec!["lead", "b-mid"], "fold kept across project switch");
        let saved: SavedWindowState = ask(&window, |app, cx| serde_json::from_str(&app.save_state(cx).unwrap()).unwrap());
        window.close();

        let restored = open_with_agents(
            vec![
                make_agent("lead", None, CliKind::Claude, AgentState::Idle),
                make_agent("b-mid", Some("lead"), CliKind::Codex, AgentState::Idle),
                make_agent("b-work", Some("b-mid"), CliKind::Antigravity, AgentState::Working),
            ],
            Some(saved),
        );
        assert_eq!(tree_row_handles(&restored), vec!["lead", "b-mid"], "fold kept across restart");

        // Search opens the branch to show the match. Pressing its latch
        // here must not silently change how the tree looks after search.
        ask(&restored, |app, cx| app.message(Msg::SidebarFiltered("b-work".into()), cx));
        press_latch(&restored, "b-mid", 1);
        assert_eq!(tree_row_handles(&restored), ["lead", "b-mid", "b-work"]);
        ask(&restored, |app, cx| app.message(Msg::SidebarFiltered(String::new()), cx));
        assert_eq!(tree_row_handles(&restored), ["lead", "b-mid"]);

        // Both clicks on the triangle belong to it. Neither opens b-mid's terminal.
        ask(&restored, |app, cx| app.message(Msg::ShowAgent("lead".into()), cx));
        let row = row_of(&restored, "b-mid");
        let at = point(px(row.x + latch_centre(1)), px(row.y + 13.0));
        press_latch(&restored, "b-mid", 1);
        assert_eq!(tree_row_handles(&restored), ["lead", "b-mid", "b-work"]);
        for down in [true, false] {
            ask(&restored, move |_, cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), 2)).recv_timeout(WAIT).unwrap();
        }
        let selected = ask(&restored, |app, _| app.selected_agent.clone());
        let folded = tree_row_handles(&restored);
        restored.close();
        assert_eq!(selected.as_deref(), Some("lead"), "a double-click on the latch opened b-mid");
        assert_eq!(folded, ["lead", "b-mid"]);
    }

    /// Ben's tree (2026-12-21): a row keeps its place while agents work and rest and while a
    /// branch folds or opens; what needs someone floats to the top of its siblings and goes
    /// back once answered, its mark, its line's ink and its place saying the same of it; a
    /// press on a latch folds that row at any depth; and a branch's guide runs down every row
    /// under it, those under its last one too.
    #[test]
    fn the_tree_keeps_each_row_in_place_and_says_one_thing_of_it() {
        let _lint = olo_kit::lint::Lint::new();
        let mut lead = make_agent("lead", None, CliKind::Claude, AgentState::Idle);
        lead.role = Some("lead".into());
        let agents = vec![
            make_terminal("term-1", AgentState::Working),
            make_agent("zed", None, CliKind::Claude, AgentState::Working),
            lead,
            make_agent("a1", Some("lead"), CliKind::Claude, AgentState::Idle),
            make_agent("a1-x", Some("a1"), CliKind::Claude, AgentState::Idle),
            make_agent("a1-x-q", Some("a1-x"), CliKind::Claude, AgentState::Working),
            make_agent("a1-y", Some("a1"), CliKind::Claude, AgentState::Idle),
            make_agent("a2", Some("lead"), CliKind::Codex, AgentState::Working),
            make_agent("a10", Some("lead"), CliKind::Codex, AgentState::Idle),
            make_agent("a10-t", Some("a10"), CliKind::Codex, AgentState::Idle),
            make_agent("a10-t-k", Some("a10-t"), CliKind::Codex, AgentState::Idle),
        ];
        // (Tall enough to draw every row: what is scrolled out of sight has no guides to read.)
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 900.0), move |cx| app_with_agents(agents, None, cx));
        // (Stopped rows shown, as a person shows them: a failed agent is stopped, and floats
        // only where it is drawn.)
        ask(&window, |app, cx| {
            app.sidebar_show_stopped = true;
            cx.invalidate();
        });
        let calm = ["lead", "a1", "a1-x", "a1-x-q", "a1-y", "a2", "a10", "a10-t", "a10-t-k", "zed", "term-1"];
        assert_eq!(tree_row_handles(&window), calm, "the lead first, each branch in name order, terminals last");
        let fills = olo_kit::lint::drawn(&window, olo_kit::review::drawn_fills);
        let ink = crate::shell::tree_guide(&olo_kit::theme::palette());
        for (handle, depth) in calm.into_iter().zip([0, 1, 2, 3, 2, 1, 1, 2, 3, 0, 0]) {
            let row = row_of(&window, handle);
            let runs = |level: &usize| {
                let x = row.x + latch_centre(*level);
                fills.iter().any(|f| f.color == [ink.h, ink.s, ink.l, ink.a] && (f.rect.min.x - x).abs() <= 1.0 && f.rect.min.y <= row.y + 0.5 && f.rect.max.y >= row.y + row.height - 0.5)
            };
            assert_eq!((0..6).filter(runs).collect::<Vec<_>>(), (0..depth).collect::<Vec<_>>(), "{handle}: the guide of each level it is under runs its whole height");
        }

        let set = |handle: &'static str, change: Box<dyn FnOnce(&mut AgentView) + Send>| {
            ask(&window, move |app, cx| {
                change(app.agents.iter_mut().find(|a| a.handle == handle).unwrap());
                cx.invalidate();
            });
        };
        for (handle, state) in [("lead", AgentState::Working), ("a2", AgentState::Idle), ("term-1", AgentState::Idle), ("zed", AgentState::Idle), ("a1-y", AgentState::Working), ("a10", AgentState::Working)] {
            set(handle, Box::new(move |a| a.state = state));
            assert_eq!(tree_row_handles(&window), calm, "{handle} working or resting moved a row");
        }

        // What needs someone floats, its mark and its line saying what its place does;
        // answered, it goes back. Paused is a person's own doing, and what Auto Approve
        // counts down over waits for nobody: neither floats.
        let tr = olo_kit::words::tr;
        let state = |json: serde_json::Value| -> AgentState { serde_json::from_value(json).unwrap() };
        let approval = move || state(serde_json::json!({"kind": "waiting_approval", "approval_id": "ap", "tool": "Bash", "summary": "Run?", "choices": [], "raw_box": "", "raised_at": 0}));
        let question = move || state(serde_json::json!({"kind": "waiting_question", "question_id": "q", "prompt": "Which?", "raised_at": 0}));
        let counting = |words: &str| Some(olo_armada_proto::AutoAnswer { approval_id: "ap".into(), request: Some(1), words: words.into(), yes: true, left_ms: 8_000 });
        type Change = Box<dyn Fn(&mut AgentView) + Send + Sync>;
        use AttentionSeverity as Says;
        let needing: Vec<(&str, Change, Says, StatusMark, Option<String>)> = vec![
            ("approval", Box::new(move |a| a.state = approval()), Says::Warning, StatusMark::Warning, Some(olo_kit::tr!("Approval: {}", "Bash"))),
            ("question", Box::new(move |a| a.state = question()), Says::Warning, StatusMark::Warning, Some(tr("Asks a question").into())),
            (
                "queued",
                Box::new(move |a| a.state = state(serde_json::json!({"kind": "queued_question", "question_id": "q", "prompt": "Which?", "raised_at": 0}))),
                Says::Warning,
                StatusMark::Warning,
                None,
            ),
            (
                "slow menu",
                Box::new(move |a| a.state = state(serde_json::json!({"kind": "slow_response_menu", "options": [], "raised_at": 0}))),
                Says::Warning,
                StatusMark::Warning,
                Some(tr("Its menu needs you: slow response").into()),
            ),
            (
                "capacity",
                Box::new(move |a| a.state = state(serde_json::json!({"kind": "provider_capacity", "provider": "anthropic", "retry_after_secs": null, "detail": ""}))),
                Says::Warning,
                StatusMark::Warning,
                None,
            ),
            (
                "quota",
                Box::new(move |a| a.state = state(serde_json::json!({"kind": "quota_exhausted", "provider": "anthropic", "account": null, "reset_at": null, "detail": ""}))),
                Says::Warning,
                StatusMark::Warning,
                None,
            ),
            (
                "filtered",
                Box::new(move |a| a.state = state(serde_json::json!({"kind": "content_filtered", "detail": "withheld"}))),
                Says::Warning,
                StatusMark::Warning,
                Some(tr("Reply withheld by the provider").into()),
            ),
            (
                "signed out",
                Box::new(move |a| a.state = state(serde_json::json!({"kind": "auth_expired", "provider": "anthropic", "account": null, "detail": ""}))),
                Says::Error,
                StatusMark::Error,
                None,
            ),
            ("resumed another", Box::new(move |a| a.state = state(serde_json::json!({"kind": "resume_mismatch", "expected": "a", "actual": "b"}))), Says::Error, StatusMark::Error, None),
            ("failed", Box::new(|a| a.state = AgentState::Exited { code: 1 }), Says::Error, StatusMark::Error, Some(olo_kit::tr!("Exited ({})", 1))),
            ("missing status", Box::new(|a| a.state = AgentState::Exited { code: -1 }), Says::Error, StatusMark::Error, Some(tr("Exited").into())),
            ("hangup", Box::new(|a| a.state = AgentState::Exited { code: 129 }), Says::Error, StatusMark::Error, Some(olo_kit::tr!("Exited ({})", 129))),
            ("cut off", Box::new(|a| a.cut_off = Some("gone".into())), Says::Error, StatusMark::Error, Some(tr("Cut off from the daemon: start it again").into())),
            (
                "account held",
                Box::new(|a| a.account_hold = Some(olo_armada_proto::AccountHold { programs: vec![CliKind::Codex], reason: olo_armada_proto::AccountReason::Missing, repair: None })),
                Says::Error,
                StatusMark::Error,
                None,
            ),
            (
                "paused",
                Box::new(|a| (a.state, a.status_note) = (AgentState::Paused { acked: true }, Some("billing endpoints".into()))),
                Says::None,
                StatusMark::Off,
                Some(format!("{} · billing endpoints", tr("paused"))),
            ),
            (
                "pausing",
                Box::new(|a| (a.state, a.status_note) = (AgentState::Paused { acked: false }, Some("billing endpoints".into()))),
                Says::None,
                StatusMark::Busy,
                Some(format!("{} · billing endpoints", tr("pausing"))),
            ),
            (
                "drained",
                Box::new(|a| (a.state, a.status_note) = (AgentState::Draining { acked: true, requested_at: 0 }, Some("billing endpoints".into()))),
                Says::None,
                StatusMark::Off,
                Some(format!("{} · billing endpoints", tr("drained"))),
            ),
            (
                "draining",
                Box::new(|a| (a.state, a.status_note) = (AgentState::Draining { acked: false, requested_at: 0 }, Some("billing endpoints".into()))),
                Says::None,
                StatusMark::Busy,
                Some(format!("{} · billing endpoints", tr("draining"))),
            ),
            (
                "approval counted down",
                Box::new(move |a| (a.state, a.auto_answer) = (approval(), counting("Bash: cargo test"))),
                Says::None,
                StatusMark::Busy,
                Some(olo_kit::tr!("Auto Approve: {}", "Bash")),
            ),
            (
                "question counted down",
                Box::new(move |a| (a.state, a.auto_answer) = (question(), counting("ExitPlanMode: the plan"))),
                Says::None,
                StatusMark::Busy,
                Some(olo_kit::tr!("Auto Approve: {}", "ExitPlanMode")),
            ),
            (
                "counted down over no words",
                Box::new(move |a| (a.state, a.auto_answer) = (question(), counting(""))),
                Says::None,
                StatusMark::Busy,
                Some(olo_kit::tr!("Auto Approve: {}", tr("command"))),
            ),
            (
                "counted down, cut off",
                Box::new(move |a| (a.state, a.auto_answer, a.cut_off) = (approval(), counting("Bash: cargo test"), Some("gone".into()))),
                Says::Error,
                StatusMark::Error,
                Some(tr("Cut off from the daemon: start it again").into()),
            ),
        ];
        for (what, change, says, mark, said) in needing {
            set("a10", Box::new(move |a| change(a)));
            let a10 = ask(&window, |app, _| app.agents.iter().find(|a| a.handle == "a10").cloned().unwrap());
            assert_eq!((row_attention(&a10), agent_state_mark(&a10)), (says, mark), "{what}: its place and its mark");
            if let Some(said) = said {
                assert_eq!(crate::agent_line_in(&a10, None), (said, false), "{what}: its line");
            }
            let floated = if says == Says::None { calm.to_vec() } else { vec!["lead", "a10", "a10-t", "a10-t-k", "a1", "a1-x", "a1-x-q", "a1-y", "a2", "zed", "term-1"] };
            assert_eq!(tree_row_handles(&window), floated, "{what}");
            set(
                "a10",
                Box::new(|a| {
                    (a.state, a.cut_off, a.account_hold, a.auto_answer, a.status_note) = (AgentState::Idle, None, None, None, None);
                }),
            );
            assert_eq!(tree_row_handles(&window), calm, "{what} answered goes back");
        }

        // Its countdown stopped, the box waits for a person: its row says so, and so does
        // the row it is folded in.
        let folded_in_lead = || {
            press_latch(&window, "lead", 0);
            let held = ask(&window, |app, _| app.side_rows[0].fold_summary.clone()).expect("the lead's row is folded");
            press_latch(&window, "lead", 0);
            (held.needing, held.attention)
        };
        set("a10", Box::new(move |a| (a.state, a.auto_answer) = (approval(), counting("Bash: cargo test"))));
        let while_counting = row_of(&window, "a10").name.unwrap();
        assert!(while_counting.contains(&olo_kit::tr!("Auto Approve: {}", "Bash")), "{while_counting:?}");
        assert_eq!(folded_in_lead(), (0, Says::None), "nobody is needed while it counts down");
        set("a10", Box::new(|a| a.auto_answer = None));
        let stopped = row_of(&window, "a10").name.unwrap();
        assert!(stopped.contains(&olo_kit::tr!("Approval: {}", "Bash")) && stopped != while_counting, "{stopped:?} after {while_counting:?}");
        assert_eq!(folded_in_lead(), (1, Says::Warning), "its box waits for a person");
        set("a10", Box::new(|a| a.state = AgentState::Idle));

        // A latch at each depth folds its row and opens it again; folded, a row keeps its own
        // line, what its branch holds said after it, and nothing above it moves.
        set("a1-x-q", Box::new(|a| a.state = AgentState::Exited { code: 2 }));
        let open_said = row_of(&window, "a1").name.unwrap();
        for (handle, depth, shown) in [
            ("a1-x", 2, vec!["lead", "a1", "a1-x", "a1-y", "a2", "a10", "a10-t", "a10-t-k", "zed", "term-1"]),
            ("a1", 1, vec!["lead", "a1", "a2", "a10", "a10-t", "a10-t-k", "zed", "term-1"]),
            ("lead", 0, vec!["lead", "zed", "term-1"]),
        ] {
            press_latch(&window, handle, depth);
            assert_eq!(tree_row_handles(&window), shown, "the latch of {handle} folds it");
        }
        press_latch(&window, "lead", 0);
        press_latch(&window, "a1", 1);
        let folded = ask(&window, |app, _| app.side_rows.iter().find(|r| r.key.as_agent() == Some("a1-x")).and_then(|r| r.fold_summary.clone())).expect("a1-x stays folded");
        assert_eq!((folded.total, folded.attention), (1, AttentionSeverity::Error), "the mark at its line's end says what is in it");
        press_latch(&window, "a1", 1);
        let folded_said = row_of(&window, "a1").name.unwrap();
        assert!(folded_said.starts_with(open_said.trim_end()), "folded, a1 keeps its own line: {folded_said:?} after {open_said:?}");
        assert!(folded_said.contains(&olo_kit::words::count(3, "1 agent", "{n} agents")), "and says what its branch holds after it: {folded_said:?}");
        assert_eq!(tree_row_handles(&window), ["lead", "a1", "a2", "a10", "a10-t", "a10-t-k", "zed", "term-1"]);
        window.close();
    }

    /// A tree deeper than its sidebar has room for, in the least width and in a wider one:
    /// nothing on a row runs over anything else on it, at any scale; every latch is in the
    /// list and folds its own row; and a row drawn less deep than it stands says in a tip
    /// whose it is.
    #[test]
    fn a_tree_deeper_than_its_sidebar_keeps_each_rows_words_and_latch() {
        const NAMES: [&str; 8] = ["api", "api-tests", "api-tests-load", "api-load-eu", "api-load-eu-1", "eu-1-report", "eu-1-report-csv", "eu-1-check"];
        // (Two branches of eight levels, each row's words long and its program another's than
        // its parent's; the last of each cut off.)
        let agents = || -> Vec<AgentView> {
            let mut all = vec![make_agent("lead", None, CliKind::Claude, AgentState::Idle)];
            for branch in ["b", "z"] {
                let mut parent = "lead".to_owned();
                for (at, name) in NAMES.iter().enumerate() {
                    let handle = format!("{branch}-{name}");
                    let mut agent = make_agent(&handle, Some(&parent), [CliKind::Codex, CliKind::Command, CliKind::Claude][at % 3], AgentState::Idle);
                    agent.status_note = Some("billing endpoints: 14 of 22 done".into());
                    agent.cut_off = (at + 1 == NAMES.len()).then(|| "gone".into());
                    all.push(agent);
                    parent = handle;
                }
            }
            all[0].role = Some("lead".into());
            all
        };
        let options = WindowOptions::new("Olo Agent Armada", 1060.0, 900.0);
        let mut lint = olo_kit::lint::Lint::new();
        for (width, deepest) in [(204.0, 3), (244.0, 5)] {
            // (The other branch folded at the deepest level drawn: its mark and "+N" beside
            // its line.)
            let build = move |cx: &mut Cx<ArmadaApp>| {
                let saved = serde_json::json!({ "host_id": null, "tree_id": null, "agent_handle": null, "tab": "board", "sidebar_width": width, "sidebar_collapsed": false });
                let mut app = app_with_agents(agents(), Some(serde_json::from_value(saved).unwrap()), cx);
                app.sidebar_folds.insert(app.active_fold_key(), [RowKey::Agent(format!("z-{}", NAMES[deepest - 1]))].into());
                app
            };
            let over: Vec<_> = lint.window(&options, build).into_iter().filter(|f| f.kind.starts_with("text-over")).collect();
            olo_kit::lint::assert_clean(&format!("a deep tree in a sidebar {width} wide"), &over);

            let window = olo_kit::open_window(options.clone(), build);
            assert_eq!(ask(&window, |app, _| app.side_pane.width()), width);
            let tips: Vec<String> = olo_kit::lint::drawn(&window, |cx| cx.cut_texts().into_iter().map(|(_, whole)| whole.to_string()).collect());
            let mut way = "lead".to_owned();
            for (at, name) in NAMES.iter().enumerate() {
                way += &format!(" › b-{name}");
                assert_eq!(tips.contains(&way), at + 1 > deepest, "{width} wide: {way:?} in {tips:?}");
            }
            for depth in (0..NAMES.len()).rev() {
                let handle = depth.checked_sub(1).map_or("lead".to_owned(), |at| format!("b-{}", NAMES[at]));
                let (row, drawn) = (row_of(&window, &handle), depth.min(deepest));
                assert!(latch_centre(drawn) + 5.0 < row.width, "{width} wide: {handle}'s latch is outside the list");
                press_latch(&window, &handle, drawn);
                let shown = tree_row_handles(&window);
                let under = if depth == 0 { None } else { Some(NAMES[depth]) };
                assert!(shown.contains(&handle) && !under.is_some_and(|name| shown.contains(&format!("b-{name}"))), "{width} wide: the latch of {handle} folds it: {shown:?}");
            }
            assert_eq!(tree_row_handles(&window), ["lead"]);
            window.close();
        }
    }

    /// Fleet says of a ship what its row in the tree says, before the agent's own note: a
    /// menu waiting for someone was hidden behind "14 of 22 done".
    #[test]
    fn fleet_says_what_an_agents_row_says_before_its_note() {
        let _lint = olo_kit::lint::Lint::new();
        let mut agents: Vec<AgentView> = [
            ("slow", serde_json::json!({ "kind": "slow_response_menu", "options": [], "raised_at": 0 })),
            ("held", serde_json::json!({ "kind": "paused", "acked": true })),
            ("ready", serde_json::json!({ "kind": "draining", "acked": true, "requested_at": 0 })),
            ("busy", serde_json::json!({ "kind": "working" })),
        ]
        .into_iter()
        .map(|(handle, state)| make_agent(handle, Some("lead"), CliKind::Claude, serde_json::from_value(state).unwrap()))
        .collect();
        for agent in &mut agents {
            agent.status_note = Some("14 of 22 done".into());
        }
        let mut lead = make_agent("lead", None, CliKind::Claude, AgentState::Idle);
        lead.role = Some("lead".into());
        agents.push(lead);
        let window = open_with_agents(agents, None);
        ask(&window, |app, cx| {
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Fleet;
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        let nodes = olo_kit::lint::nodes(&window);
        for said in [
            format!("slow: {}", olo_kit::words::tr("Its menu needs you: slow response")),
            format!("held: {} · 14 of 22 done", olo_kit::words::tr("paused")),
            format!("ready: {} · 14 of 22 done", olo_kit::words::tr("drained")),
            "busy: 14 of 22 done".to_owned(),
        ] {
            assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(&said)), "no ship says {said:?}: {:?}", nodes.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>());
        }
        window.close();
    }

    /// A message to the second ship passes below both captions. At some
    /// window heights the crane reaches across the start of that passage.
    #[test]
    fn a_message_in_fleet_clears_the_crane_and_its_crate() {
        let _lint = olo_kit::lint::Lint::new();
        let mut hits = Vec::new();
        for (height, folded, two_lines) in [(238., true, false), (246., false, true), (246., false, false)] {
            let mut lead = make_agent("lead", None, CliKind::Claude, AgentState::Idle);
            lead.role = Some("lead".into());
            if two_lines {
                lead.status_note = Some("Checking the billing endpoints and the receipts from the last payment".into());
            }
            let api = make_agent("api", Some("lead"), CliKind::Claude, AgentState::Idle);
            let window = olo_kit::open_window(WindowOptions::new("Fleet", 1060., height), move |cx| {
                let mut app = app_with_agents(vec![lead, api], None, cx);
                app.side_pane.set_collapsed(folded);
                app.side_pane.show_rest();
                app.tab = MainTab::Board;
                app.board_pane.view = crate::board::BoardView::Fleet;
                app.jobs.push(
                    serde_json::from_value(serde_json::json!({
                        "job_id": "check", "tree_id": "t", "name": "check", "command": [], "cwd": "/var/tmp", "status": "running", "created_at": 1
                    }))
                    .unwrap(),
                );
                app
            });
            ask(&window, |app, cx| {
                app.fleet_event(
                    &olo_armada_proto::ArmadaEvent {
                        seq: 1,
                        ts: 0,
                        tree_id: "t".into(),
                        agent_id: None,
                        handle: Some("api".into()),
                        kind: olo_armada_proto::EventKind::PeerMessage,
                        summary: String::new(),
                        payload: serde_json::json!({"by_person": "zoe"}),
                        last_message: None,
                    },
                    cx,
                );
            });
            let quay = olo_kit::lint::drawn(&window, olo_kit::review::drawn_fills).into_iter().map(|f| f.rect).find(|r| r.width() == 56. && r.height() > 100.).expect("the strip of land");
            let name = format!("{}: ", olo_kit::words::tr("Jobs"));
            let crane = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref().is_some_and(|s| s.starts_with(&name))).unwrap();
            let path = ask(&window, |app, _| app.board_pane.fleet.message_path.take());
            window.close();
            let first = *path.first().expect("a message from shore");
            // The jib extends 30% of the crane's width over the water. The crate
            // extends half as far again. Leave room for the 10 pt lamp on the line.
            let reach = quay.right() + 0.45 * crane.width;
            let y = crane.y + 0.5 * crane.height;
            let crosses = |p: &olo_kit::Point<Pixels>| (f32::from(p.y) - y).abs() < 0.15 * crane.width + 5.;
            if path.iter().any(|p| crosses(p) && f32::from(p.x) < reach + 5.) {
                hits.push((quay.height(), first, reach, y));
            }
            if !crosses(&first) {
                assert!(f32::from(first.x) <= quay.right() + 3., "a clear passage should start at the quay");
            }
        }
        assert!(hits.is_empty(), "messages crossed the crane (height, start, reach, y): {hits:?}");
    }

    /// A paused agent says so first, in its row and on its ship in Fleet, whatever else it
    /// says in its state's place: whom it waits for, its wait, what auto mode refused it, its
    /// own note. A row that read "Waiting for lead" gave no word that the agent goes on only
    /// once it is resumed.
    #[test]
    fn a_paused_agent_says_so_before_what_stands_in_for_it() {
        let _lint = olo_kit::lint::Lint::new();
        let tr = olo_kit::words::tr;
        let make = |handle: &str, state| make_agent(handle, Some("lead"), CliKind::Claude, state);
        let paused = |handle: &str| make(handle, AgentState::Paused { acked: true });
        let mut lead = make_agent("lead", None, CliKind::Claude, AgentState::Idle);
        lead.role = Some("lead".into());
        let (mut waits, mut held, mut refused, mut noted) = (paused("waits"), paused("held"), paused("refused"), paused("noted"));
        waits.waiting_on = vec!["lead".into()];
        held.wait_state = olo_armada_proto::WaitState::WaitingForLead;
        refused.refused = serde_json::from_value(serde_json::json!({ "count": 1, "calls": [{ "at_ms": 0, "tool": "Bash", "call": "rm -rf build" }] })).unwrap();
        noted.status_note = Some("14 of 22 done".into());
        let said = [
            ("waits", olo_kit::tr!("Waiting for {}", "lead").to_string()),
            ("held", tr("waiting for lead").to_owned()),
            ("refused", crate::refused_line(refused.refused.as_ref().unwrap())),
            ("noted", "14 of 22 done".to_owned()),
        ]
        .map(|(handle, said)| (handle, format!("{} · {said}", tr("paused"))));
        let window = open_with_agents(vec![lead, waits, held, refused, noted], None);
        ask(&window, |app, cx| {
            app.tab = MainTab::Agent;
            app.choose_agent("lead".into());
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        let nodes = olo_kit::lint::nodes(&window);
        // (Each line's first 28 characters, cut to the sidebar's width with "…".)
        let painted: Vec<String> = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines).into_iter().map(|(line, ..)| line).collect();
        let mut wrong = Vec::new();
        for (handle, said) in &said {
            let row = nodes.iter().filter(|n| n.role == "Row").filter_map(|n| n.name.as_deref()).find(|name| name.split(' ').next() == Some(*handle)).unwrap_or_else(|| panic!("no row {handle}"));
            if !row.ends_with(said.as_str()) || row.matches(tr("paused")).count() != 1 {
                wrong.push(format!("{handle}'s row, to an agent, isn't {said:?}: {row:?}"));
            }
            let least = tr("paused").chars().count() + 6;
            if !painted.iter().map(|line| line.trim_end_matches('…')).any(|line| line.chars().count() >= least && said.starts_with(line)) {
                wrong.push(format!("no line in the tree reads {said:?}: {painted:?}"));
            }
        }
        ask(&window, |app, cx| {
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Fleet;
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        let nodes = olo_kit::lint::nodes(&window);
        for (handle, said) in &said {
            let ship = nodes.iter().filter(|n| n.role == "Button").filter_map(|n| n.name.as_deref()?.strip_prefix(&format!("{handle}: "))).next();
            if ship != Some(said.as_str()) {
                wrong.push(format!("{handle}'s ship in Fleet says {ship:?}, not {said:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        window.close();
    }

    /// Who leads the project is first in the tree, whatever its name: the agent the daemon
    /// says leads it, before a command others hang from; that command where no agent does.
    /// (Faults: the command stood among the others, by its name; then it stood over the agent
    /// that leads.)
    #[test]
    fn who_leads_the_project_is_first_in_the_tree() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open_with_agents(
            vec![
                make_agent("alone", None, CliKind::Claude, AgentState::Idle),
                make_agent("zz-run", None, CliKind::Command, AgentState::Idle),
                make_agent("b-api", Some("zz-run"), CliKind::Claude, AgentState::Idle),
            ],
            None,
        );
        for (lead, order) in [(Some("alone"), ["alone", "zz-run", "b-api"]), (None, ["zz-run", "b-api", "alone"])] {
            ask(&window, move |app, cx| {
                app.trees[0].lead = lead.map(str::to_owned);
                cx.invalidate();
            });
            assert_eq!(tree_row_handles(&window), order, "led by {lead:?}");
            let stepped = ask(&window, |app, _| app.ordered_agents().into_iter().map(|(a, _)| a.handle).collect::<Vec<_>>());
            assert_eq!(stepped, order, "and to the commands that step through them, led by {lead:?}");
            let shown = ask(&window, |app, cx| {
                app.choose_agent("b-api".into());
                app.command("lead.show", cx);
                app.selected_agent.clone()
            });
            assert_eq!(shown.as_deref(), lead.or(Some("b-api")), "Show Lead, led by {lead:?}");
        }
        window.close();
    }

    #[test]
    fn edit_find_reaches_active_tabs_search_or_sidebar() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open_with_agents(vec![make_agent("lead", None, CliKind::Claude, AgentState::Idle)], None);
        ask(&window, |app, cx| {
            app.tab = MainTab::Agent;
            app.message(Msg::RunCommand("edit.find".into()), cx);
        });
        assert!(ask(&window, |app, cx| app.sidebar_search.read(cx).is_focused(cx)), "Find on Agent tab focuses sidebar search");

        // Status -> Jobs with no jobs (empty state, no Jobs search mounted): falls back to sidebar search.
        ask(&window, |app, cx| {
            app.tab = MainTab::Board;
            app.board_pane.view = crate::board::BoardView::Jobs;
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        assert!(ask(&window, |app, cx| app.sidebar_search.read(cx).is_focused(cx)), "Find on empty Jobs falls back to sidebar search");

        // Status -> Jobs with jobs: Find focuses Jobs' search field.
        let job: JobRecord = serde_json::from_value(serde_json::json!({
            "job_id": "lint",
            "tree_id": "t",
            "requested_by": "lead",
            "name": "lint",
            "command": ["make", "lint"],
            "cwd": "/var/tmp",
            "status": "succeeded",
            "created_at": 1,
            "started_at": 1,
            "finished_at": 2
        }))
        .unwrap();
        ask(&window, move |app, cx| {
            app.jobs = vec![job];
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        assert!(ask(&window, |app, cx| app.jobs_pane.search_focused(cx)), "Find on Status -> Jobs focuses Jobs search");

        // Status -> List (no search field of its own): Find focuses sidebar search.
        ask(&window, |app, cx| {
            app.board_pane.view = crate::board::BoardView::List;
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        assert!(ask(&window, |app, cx| app.sidebar_search.read(cx).is_focused(cx)), "Find on Status -> List falls back to sidebar search");

        // Agent Screens (when ready with screens): Find focuses Screens search.
        ask(&window, |app, cx| {
            app.tab = MainTab::Screens;
            app.screens_pane.seed_ready_for_test(vec![olo_rex_link::screen_wire::HostScreen {
                name: "web".into(),
                title: Some("web".into()),
                state: HostScreenState::Running,
                width: 1280,
                height: 800,
                scale: 1.0,
                sound: false,
                pid: None,
                started: Some(1),
                archive_directory: None,
                last_used: None,
                actions: None,
                controlled: false,
                owner: None,
                started_by: None,
            }]);
            app.screens_listed(cx);
        });
        ask(&window, |_, _| ());
        ask(&window, |app, cx| app.message(Msg::RunCommand("edit.find".into()), cx));
        assert!(ask(&window, |app, cx| app.screens_pane.search_focused(cx)), "Find on Agent Screens focuses Screens search");

        // Down from sidebar search moves focus into the agent tree.
        ask(&window, |app, cx| {
            app.tab = MainTab::Agent;
            app.message(Msg::RunCommand("edit.find".into()), cx);
        });
        ask(&window, |_, _| ());
        ask(&window, |_, cx| cx.headless_key("down")).recv_timeout(WAIT).unwrap();
        assert!(ask(&window, |app, cx| app.agent_list.is_focused(cx)), "Down from sidebar search moves focus into tree");
        window.close();
    }

    #[test]
    fn the_tag_menu_checks_and_clears_every_spelling_the_filter_matches() {
        let mut a = make_agent("builder", None, CliKind::Codex, AgentState::Working);
        a.tags = vec!["Liberté".into(), "LibertÉ".into(), "Liberte".into()];
        let mut other = make_agent("editor", None, CliKind::Claude, AgentState::Idle);
        other.tags = vec!["Liberté".into()];
        let text = "tag:liberté";
        let query = Query::parse(text, SIDEBAR_KEYS);
        let facets = sidebar_facets(&[a.clone(), other], &[]);
        let popup = build_filter_menu(text, &facets, false, 0);
        let rows = popup
            .items
            .iter()
            .flat_map(|item| match item {
                olo_kit::MenuItem::Submenu(sub) => sub.items.as_slice(),
                _ => &[],
            })
            .filter_map(|item| match item {
                olo_kit::MenuItem::Action(action) if action.command.starts_with("facet:tag:") => Some(action),
                _ => None,
            });
        let mut seen = Vec::new();
        for action in rows {
            let value = action.command.strip_prefix("facet:tag:").unwrap();
            a.tags = vec![value.to_owned()];
            assert_eq!(action.checked, agent_matches_query(&a, &query), "{value}");
            if action.checked {
                let changed = apply_filter_menu_command(&action.command, text, &facets);
                assert!(matches!(changed, Some(FilterChoice::SetQuery(next)) if next.is_empty()), "{value}");
            }
            seen.push((value, action.detail.as_ref().unwrap().prefix.as_str()));
        }
        assert_eq!(seen, [("Liberte", "1"), ("LibertÉ", "1"), ("Liberté", "2")]);
    }

    #[test]
    fn single_agent_matcher_for_palette_matches_words_facets_and_negations() {
        let mut a = make_agent("b-billing", Some("lead"), CliKind::Codex, AgentState::Working);
        a.tags = vec!["payments".into(), "urgent".into()];
        a.status_note = Some("fixing invoice totals".into());

        assert!(agent_matches_words(&a, &[Needle::new("billing"), Needle::new("invoice")]));
        assert!(agent_matches_words(&a, &[Needle::new("codex"), Needle::new("payments")]));
        assert!(!agent_matches_words(&a, &[Needle::new("billing"), Needle::new("frontend")]));

        let q = Query::parse("state:working harness:codex tag:payments -frontend", SIDEBAR_KEYS);
        assert!(agent_matches_query(&a, &q));
        let q_excl = Query::parse("state:working -tag:urgent", SIDEBAR_KEYS);
        assert!(!agent_matches_query(&a, &q_excl));

        // Filter menu builds Show Stopped + inline State + Harness/Tag submenus and applies commands.
        let facets = sidebar_facets(&[a.clone(), make_agent("b-old", None, CliKind::Claude, AgentState::Stopped)], &[]);
        let menu = build_filter_menu("state:working", &facets, false, 1);
        assert!(menu.items.iter().any(|i| matches!(i, olo_kit::MenuItem::Action(act) if act.command == "toggle:stopped")));
        assert!(menu.items.iter().any(|i| matches!(i, olo_kit::MenuItem::Action(act) if act.command == "facet:state:working" && act.checked)));
        assert!(menu.items.iter().any(|i| matches!(i, olo_kit::MenuItem::Submenu(sub) if sub.title == "Harness")));
        assert!(menu.items.iter().any(|i| matches!(i, olo_kit::MenuItem::Submenu(sub) if sub.title == "Tag")));
        assert!(menu.items.iter().any(|i| matches!(i, olo_kit::MenuItem::Action(act) if act.command == "clear")));
        assert!(matches!(apply_filter_menu_command("toggle:stopped", "", &facets), Some(FilterChoice::ToggleStopped)));
        match apply_filter_menu_command("facet:harness:codex", "state:working", &facets) {
            Some(FilterChoice::SetQuery(next)) => assert!(next.contains("harness:codex") && next.contains("state:working")),
            _ => panic!("expected updated query with harness:codex"),
        }
        // (A choice typed twice is one: chosen again, it goes.)
        assert!(matches!(apply_filter_menu_command("facet:state:working", "state:working state:Working", &facets), Some(FilterChoice::SetQuery(next)) if next.is_empty()));
        match apply_filter_menu_command("clear", "state:working", &facets) {
            Some(FilterChoice::SetQuery(next)) => assert!(next.is_empty()),
            _ => panic!("expected empty query on clear"),
        }
    }
}
