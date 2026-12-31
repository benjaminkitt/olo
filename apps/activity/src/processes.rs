//! Every process: a list (or a tree of who started whom), searched and
//! filtered with the kit's search (`user:`, `state:`, `kind:`, `pid:`),
//! sorted by any column; inspect one, quit it, send it any signal or
//! change its priority. Rows are sorted only when the list or the query
//! changes, not each frame, and only the rows on screen are drawn.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use olo_kit::{
    Bounds, ClickEvent, Cx, Element, FontWeight, IntoElement as _, Menu, Painter, ParentElement as _, PathBuilder, Pixels, Point, SharedString, Styled as _, WindowCx, div,
    files::format_size,
    menu, metrics as m, point, px,
    search::{Facet, FilterBar, Query},
    style,
    widgets::{Button, CheckBox, Column, ColumnListView, StringView, button_width, open_alert},
};

use olo_protocol::performance::{PerformanceSettings, SupervisorState};
use olo_system::process::Id;
use serde::{Deserialize, Serialize};

use crate::{
    Access, Activity,
    actions::SIGNALS,
    sample::{Proc, Unit},
};

/// What the sorted rows were made from: when it changes, they are made
/// again.
#[derive(Debug, Clone, PartialEq)]
struct RowsKey {
    generation: u64,
    sort: Option<(usize, bool)>,
    search: String,
    tree: bool,
}

/// Keep the previous order until the next reading has moved the selection.
#[derive(Default)]
pub struct RowsCache {
    key: Option<RowsKey>,
    rows: Rc<Rows>,
}

/// The rows shown, made when the list or the query changes: each one's
/// place, process and name (for typing to select).
#[derive(Default)]
pub struct Rows {
    pub refs: Vec<RowRef>,
    pub ids: Vec<Id>,
    pub names: Vec<SharedString>,
    /// Each folded row represents only descendants kept by the search.
    folded: HashMap<Id, Vec<Id>>,
}

/// A row: which process, how deep in the tree, whether it has children.
#[derive(Debug, Clone, Copy)]
pub struct RowRef {
    pub index: usize,
    pub depth: u16,
    pub children: bool,
}

const INDENT: f32 = 14.0;
const TRIANGLE: f32 = 12.0;

/// What a process is doing, from /proc's state letter.
pub fn state_name(state: char) -> &'static str {
    match state {
        'R' => "Running",
        'S' => "Sleeping",
        'D' => "Waiting",
        'T' | 't' => "Stopped",
        'Z' => "Zombie",
        'I' => "Idle",
        _ => "Other",
    }
}

const KEYS: &[&str] = &["user", "state", "kind", "pid"];

fn facets(app: &Activity) -> Rc<Vec<Facet>> {
    let mut users: std::collections::BTreeMap<&str, usize> = Default::default();
    for p in &app.processes {
        *users.entry(p.user.as_str()).or_default() += 1;
    }
    use olo_kit::words::tr;
    let mut user = Facet::new("user", tr("User")).any(tr("Everyone")).multiple();
    for (u, n) in users {
        user = user.value(u, u, Some(n));
    }
    let mut state = Facet::new("state", tr("State")).any(tr("Any State")).multiple();
    for s in ["Running", "Sleeping", "Waiting", "Stopped", "Zombie", "Idle"] {
        let n = app.processes.iter().filter(|p| state_name(p.state) == s).count();
        state = state.value(s.to_lowercase(), tr(s), Some(n));
    }
    let k = app.processes.iter().filter(|p| p.is_kernel_thread()).count();
    let kind = Facet::new("kind", tr("Kind")).any(tr("All Kinds")).value("program", tr("Programs"), Some(app.processes.len() - k)).value("kernel", tr("Kernel Threads"), Some(k));
    Rc::new(vec![user, state, kind, Facet::new("pid", tr("Process")).typed_only()])
}

fn matches(q: &Query, p: &Proc) -> bool {
    q.matches(|key, n| match key {
        None => n.in_text(&p.name) || n.in_text(&p.command) || n.is(&p.pid.to_string()),
        Some("user") => n.is(&p.user),
        Some("state") => n.is(state_name(p.state)),
        Some("kind") => n.is(if p.is_kernel_thread() { "kernel" } else { "program" }),
        Some("pid") => n.is(&p.pid.to_string()) || n.is(&p.ppid.to_string()),
        _ => false,
    })
}

fn compare(col: usize, a: &Proc, b: &Proc) -> std::cmp::Ordering {
    let o = match col {
        0 => olo_kit::files::natural_cmp(&a.name, &b.name),
        1 => a.pid.cmp(&b.pid),
        2 => a.user.cmp(&b.user),
        3 => a.cpu.total_cmp(&b.cpu),
        4 => a.memory.cmp(&b.memory),
        5 => a.threads.cmp(&b.threads),
        6 => a.read.unwrap_or(-1.0).total_cmp(&b.read.unwrap_or(-1.0)),
        7 => a.written.unwrap_or(-1.0).total_cmp(&b.written.unwrap_or(-1.0)),
        8 => a.sent.unwrap_or(-1.0).total_cmp(&b.sent.unwrap_or(-1.0)),
        9 => a.received.unwrap_or(-1.0).total_cmp(&b.received.unwrap_or(-1.0)),
        10 => a.nice.cmp(&b.nice),
        11 => state_name(a.state).cmp(state_name(b.state)),
        12 => a.cpu_time.total_cmp(&b.cpu_time),
        13 => a.started.total_cmp(&b.started),
        // Each GPU's column: those using it above those not.
        n => {
            let g = |pr: &Proc| pr.gpus.get(n - GPU_COLUMNS).copied().flatten().unwrap_or(-1.0);
            g(a).total_cmp(&g(b))
        }
    };
    o.then(a.pid.cmp(&b.pid))
}

/// A search in a tree keeps each match and the path to it. Folding
/// affects which rows are drawn, never which paths the search kept.
fn filtered(app: &Activity) -> (HashMap<i32, usize>, Vec<bool>) {
    let procs = &app.processes;
    let by_pid: HashMap<_, _> = if app.settings.tree { procs.iter().enumerate().map(|(i, p)| (p.pid, i)).collect() } else { HashMap::new() };
    let q = Query::parse(&app.settings.search, KEYS);
    if q.is_empty() {
        return (by_pid, vec![true; procs.len()]);
    }
    let mut keep: Vec<bool> = procs.iter().map(|p| matches(&q, p)).collect();
    if app.settings.tree {
        for (i, p) in procs.iter().enumerate() {
            if keep[i] {
                let mut pp = p.ppid;
                while let Some(&j) = by_pid.get(&pp) {
                    if keep[j] {
                        break;
                    }
                    keep[j] = true;
                    pp = procs[j].ppid;
                }
            }
        }
    }
    (by_pid, keep)
}

impl Activity {
    /// Apply a process link from another section. Open the path to each
    /// live target and keep a search that still includes all of them.
    pub(super) fn reveal_processes(&mut self, ids: Vec<Id>, cx: &mut Cx<Self>) {
        if !self.settings.search.is_empty() || self.settings.tree && !self.collapsed.is_empty() {
            let (by_pid, keep) = filtered(self);
            let mut visited = HashSet::new();
            let mut clear = false;
            for (i, p) in self.processes.iter().enumerate().filter(|(_, p)| ids.contains(&p.id())) {
                clear |= !keep[i];
                let mut pp = p.ppid;
                while let Some(&parent) = by_pid.get(&pp) {
                    if parent == i || !visited.insert(parent) {
                        break;
                    }
                    if self.collapsed.remove(&self.processes[parent].id()) {
                        self.rows_cache.key = None;
                    }
                    pp = self.processes[parent].ppid;
                }
            }
            if clear {
                self.settings.search.clear();
                self.search.update(cx, |field, cx| field.set_text("", cx));
            }
        }
        self.selected = ids;
        self.reveal_selected = true;
    }

    // A status strip can outlive its list. Keep the selection for when
    // the list returns, but offer no process actions while it is hidden.
    fn shows_process_list(&self) -> bool {
        self.layout().is_none_or(|layout| layout.find("ProcessList").is_some())
    }

    /// Use the filtered tree behind the visible selection. A command can
    /// arrive after a sample or a search change and before the next draw.
    pub fn chosen(&self) -> Vec<Id> {
        if self.selected.is_empty() || !self.shows_process_list() {
            return Vec::new();
        }
        let pending;
        let rows = match &self.rows_cache.key {
            Some(k) if k.generation == self.generation && k.search == self.settings.search && k.tree == self.settings.tree => self.rows_cache.rows.as_ref(),
            _ => {
                pending = make_rows(self);
                &pending
            }
        };
        let mut out: Vec<_> = olo_kit::list::matching_rows(&self.selected, &rows.ids).map(|i| rows.ids[i]).collect();
        for i in 0..out.len() {
            if let Some(descendants) = rows.folded.get(&out[i]) {
                out.extend_from_slice(descendants);
            }
        }
        out
    }
}

fn make_rows(app: &Activity) -> Rows {
    let mut folded = HashMap::new();
    let refs = sorted_rows(app, &mut folded);
    let ids = refs.iter().map(|r| app.processes[r.index].id()).collect();
    let names = refs.iter().map(|r| SharedString::from(app.processes[r.index].name.clone())).collect();
    Rows { refs, ids, names, folded }
}

/// The rows to show, sorted globally in the list or among siblings in the tree.
fn sorted_rows(app: &Activity, folded: &mut HashMap<Id, Vec<Id>>) -> Vec<RowRef> {
    let (by_pid, keep) = filtered(app);
    let procs = &app.processes;
    let (col, asc) = app.settings.sort.unwrap_or((3, false));
    let cmp = |a: &usize, b: &usize| {
        let o = compare(col, &procs[*a], &procs[*b]);
        if asc { o } else { o.reverse() }
    };
    if !app.settings.tree {
        let mut v: Vec<usize> = (0..procs.len()).filter(|&i| keep[i]).collect();
        v.sort_by(cmp);
        return v.into_iter().map(|index| RowRef { index, depth: 0, children: false }).collect();
    }
    let mut children: HashMap<i32, Vec<usize>> = Default::default();
    let mut roots = Vec::new();
    for (i, p) in procs.iter().enumerate().filter(|(i, _)| keep[*i]) {
        if p.ppid != p.pid && by_pid.get(&p.ppid).is_some_and(|&j| keep[j]) {
            children.entry(p.ppid).or_default().push(i);
        } else {
            roots.push(i);
        }
    }
    roots.sort_by(cmp);
    for v in children.values_mut() {
        v.sort_by(cmp);
    }
    let mut out = Vec::with_capacity(procs.len());
    let mut stack: Vec<(usize, u16, Option<Id>)> = roots.into_iter().rev().map(|i| (i, 0, None)).collect();
    while let Some((i, depth, parent)) = stack.pop() {
        let id = procs[i].id();
        let kids = children.get(&id.pid);
        if let Some(parent) = parent {
            folded.entry(parent).or_default().push(id);
        } else {
            out.push(RowRef { index: i, depth, children: kids.is_some() });
        }
        if let Some(kids) = kids {
            let parent = parent.or_else(|| app.collapsed.contains(&id).then_some(id));
            for &k in kids.iter().rev() {
                stack.push((k, depth.saturating_add(1), parent));
            }
        }
    }
    out
}

/// "1:02:03" of CPU time.
fn cpu_time(s: f64) -> String {
    let t = s.max(0.0);
    let (h, mi, sec) = ((t / 3600.0) as u64, (t % 3600.0 / 60.0) as u64, t % 60.0);
    if h > 0 { format!("{h}:{mi:02}:{:02.0}", sec.floor()) } else { format!("{mi}:{:0>4}", style::decimal(sec)) }
}

/// When a process started (since boot), as a time today or a date.
fn started(app: &Activity, since_boot: f64) -> String {
    use olo_kit::when;
    when::date_and_time((app.system.boot as f64 + since_boot) as i64, when::now(), when::twenty_four_hour())
}

/// "12@8812" or "12@8812,40@9000", for a command: what it is chosen for is
/// what the menu or the button was shown for, whatever has the number since.
pub fn ids_text(ids: &[Id]) -> String {
    ids.iter().map(Id::to_string).collect::<Vec<_>>().join(",")
}

/// The Send Signal submenu for `ids`.
pub fn signal_menu(ids: &[Id]) -> Menu {
    let mut menu = Menu::new("Send Signal");
    let ids = ids_text(ids);
    for (n, name, what) in SIGNALS {
        menu = menu.item(format!("{} ({name})", olo_kit::words::tr(what)), format!("signal:{ids}:{n}"));
    }
    menu
}

/// The priorities offered, as nice values.
pub const PRIORITIES: [(i32, &str); 7] = [(-20, "Highest"), (-10, "High"), (-5, "Above Normal"), (0, "Normal"), (5, "Below Normal"), (10, "Low"), (19, "Lowest")];

/// The Priority submenu for `ids`, whose nice values are `nices`: the
/// one they all have checked (none if they differ).
pub fn priority_menu(ids: &[Id], nices: &[i32]) -> Menu {
    let mut menu = Menu::new("Priority");
    let all = nices.first().copied().filter(|n| nices.iter().all(|m| m == n));
    let ids = ids_text(ids);
    for (n, name) in PRIORITIES {
        menu = menu.item(format!("{} ({n})", olo_kit::words::tr(name)), format!("nice:{ids}:{n}")).checked(all == Some(n));
    }
    menu
}

/// **Background** in a process's menus: whether what the menu is for is
/// background work, by the name each program has on the Background list
/// of Preferences ▸ Performance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Background {
    /// Every one of them that can be is on the list.
    pub on: bool,
    /// Said at the right: the name the list has or would have, where the
    /// row shows another (a script's), or what started it.
    pub detail: Option<String>,
    /// What choosing it does. For none of them where none can be on the
    /// list: only one's own can, and neither the system's nor a shell alone.
    pub change: BackgroundChange,
}

impl Background {
    /// For `procs`, this person's being `uid`'s.
    pub fn of(procs: &[&Proc], uid: u32, list: &[String], st: &SupervisorState) -> Background {
        let able: Vec<&Proc> = procs.iter().copied().filter(|p| can_be_background(p, uid)).collect();
        let on = !able.is_empty() && able.iter().all(|p| p.program.on(list));
        let detail = match procs {
            [p] if on => (p.program.interpreter.is_some() || p.program.name != p.name).then(|| p.program.name.clone()),
            [p] => match st.lowered.iter().find(|l| (l.pid, l.start) == (p.pid, p.start)).and_then(|l| l.started_by.as_ref()) {
                Some(by) => Some(olo_kit::tr!("started by {}", by)),
                None => (!able.is_empty() && (p.program.interpreter.is_some() || p.program.name != p.name)).then(|| p.program.name.clone()),
            },
            _ => None,
        };
        Background { on, detail, change: BackgroundChange::new(&able, list, !on) }
    }

    /// The item.
    pub fn item(self, menu: Menu) -> Menu {
        let menu = menu.item("Background", self.change.command()).checked(self.on).enabled(!self.change.names.is_empty());
        match self.detail {
            Some(detail) => menu.detail(detail),
            None => menu,
        }
    }
}

fn can_be_background(p: &Proc, uid: u32) -> bool {
    p.uid == uid && !p.is_kernel_thread() && p.program.can_be_listed()
}

/// Names to be put on the Background list, or taken off it. A menu's item
/// carries them as its menu showed them, so what is done is what it said:
/// a process that has ended since makes no difference, nor another that has
/// its number.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundChange {
    pub on: bool,
    pub names: Vec<String>,
}

impl BackgroundChange {
    /// For those of `procs` it changes something for: each one's program by
    /// the name the menu shows it by, or by every name `list` has it by.
    fn new(procs: &[&Proc], list: &[String], on: bool) -> BackgroundChange {
        // (Each name once, in the order of the processes.)
        let (mut names, mut known) = (Vec::new(), std::collections::HashSet::new());
        let mut add = |name| {
            if known.insert(name) {
                names.push(String::clone(name));
            }
        };
        for p in procs.iter().filter(|p| p.program.on(list) != on) {
            if on {
                add(&p.program.name);
            } else {
                p.program.found_in(list).for_each(&mut add);
            }
        }
        BackgroundChange { on, names }
    }

    fn command(&self) -> String {
        format!("background:{}", serde_json::to_string(self).unwrap_or_default())
    }

    /// The change `command` asks for: a menu item's own, or
    /// "background:PIDS:on" and ":off", an agent's, for the processes as
    /// they are listed now (`proc`), this person's being `uid`'s.
    pub fn of_command<'a>(command: &str, uid: u32, proc: impl Fn(i32) -> Option<&'a Proc>, list: &[String]) -> Option<BackgroundChange> {
        let what = command.strip_prefix("background:")?;
        if what.starts_with('{') {
            return serde_json::from_str(what).ok();
        }
        let (pids, on) = what.split_once(':')?;
        let on = match on {
            "on" => true,
            "off" => false,
            _ => return None,
        };
        let named = |id: Id| proc(id.pid).filter(|p| id.start.is_none_or(|start| start == p.start));
        let procs: Vec<&Proc> = crate::id_list(pids)?.into_iter().filter_map(named).filter(|p| can_be_background(p, uid)).collect();
        Some(BackgroundChange::new(&procs, list, on))
    }

    /// `list` with it made.
    pub fn make(&self, list: &mut Vec<String>) {
        for name in &self.names {
            if !self.on {
                list.retain(|n| n != name);
            } else if !list.contains(name) {
                list.push(name.clone());
            }
        }
    }

    /// Make it in the settings, on a worker; the supervisor follows them.
    /// `say` gets what is to be said of it, if anything is.
    pub fn save(self, say: impl FnOnce(Said) + Send + 'static) {
        std::thread::spawn(move || {
            if let Some(said) = self.save_in(&PerformanceSettings::path()) {
                say(said);
            }
        });
    }

    /// [`BackgroundChange::save`], in the settings at `path`.
    pub fn save_in(self, path: &std::path::Path) -> Option<Said> {
        if self.names.is_empty() {
            return None;
        }
        match PerformanceSettings::change_in(path, |s| self.make(&mut s.background)) {
            Ok(now) => (self.on && !(now.enabled && now.priorities)).then_some(Said::NotLowering),
            Err(e) => Some(Said::Unsaved(save_error(path, &e))),
        }
    }
}

/// The worker checks whether the settings themselves need repair. A
/// concurrent change can also reject a save while leaving a valid file.
pub(super) fn save_error(path: &std::path::Path, error: &std::io::Error) -> String {
    use std::io::ErrorKind::InvalidData;
    tracing::warn!("activity: {}: {error}", path.display());
    if error.kind() == InvalidData && PerformanceSettings::read_from(path).is_err_and(|e| e.kind() == InvalidData) {
        olo_kit::tr!("These settings can’t be read or changed. Repair or remove {}.", olo_xdg::display_path(path))
    } else {
        olo_kit::tr!("Couldn’t save the settings: {}", error)
    }
}

/// What is to be said, over the window it was chosen in, of a change to the
/// Background list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    Unsaved(String),
    /// Added, but background work isn't lowered now.
    NotLowering,
}

impl Said {
    pub fn show(self, cx: &mut WindowCx) {
        let tr = olo_kit::words::tr;
        match self {
            Said::Unsaved(message) => crate::alert(&message, cx),
            Said::NotLowering => {
                let message = tr("Added to the Background list, but Olo isn’t lowering background work now. Turn that on?");
                open_alert(cx, "Activity Monitor", "info", message, &["Not Now", "Turn On"], |choice, _| {
                    if *choice == Some(1) {
                        crate::sections::supervise(crate::sections::Supervise::Lower);
                    }
                });
            }
        }
    }
}

/// The menu of a row: for the processes chosen (`ids`, the row's among
/// them), every item acting on them all; Inspect on the first.
fn row_menu(app: &Activity, ids: &[Id]) -> Menu {
    let several = ids.len() > 1;
    let first = ids_text(&ids[..ids.len().min(1)]);
    let list = ids_text(ids);
    let programs = if several { "Show Programs in Tracker" } else { "Show Program in Tracker" };
    let mut menu = Menu::new("")
        .item("Inspect", format!("inspect:{first}"))
        .separator()
        .item(if several { olo_kit::tr!("Quit {} Processes", ids.len()) } else { olo_kit::words::tr("Quit").into() }, format!("quit:{list}"))
        .item(if several { olo_kit::tr!("Force Quit {} Processes…", ids.len()) } else { olo_kit::words::tr("Force Quit…").into() }, format!("force-quit:{list}"))
        .separator()
        .submenu(signal_menu(ids))
        .submenu(priority_menu(ids, &app.nices(ids)));
    menu = app.background(ids).item(menu);
    menu = menu
        .separator()
        .item(programs, format!("show-program:{list}"))
        .item(if several { "Copy Process IDs" } else { "Copy Process ID" }, format!("copy-pid:{list}"))
        .item(if several { "Copy Command Lines" } else { "Copy Command Line" }, format!("copy-command:{list}"));
    if app.access != Access::Full && ids.iter().any(|&id| app.proc(id).is_some_and(|p| p.uid != app.uid)) {
        menu = menu.separator().item("Get Full Access…", "full-access").enabled(app.access == Access::Mine);
    }
    if app.example_data() {
        menu.dim(&|cmd| !app.route.allows(cmd));
    }
    menu
}

/// The filters' menus for the processes now (made again when they change).
fn facets_now(app: &mut Activity, cx: &mut Cx<Activity>) -> Rc<Vec<Facet>> {
    let made = (app.generation, olo_kit::words::current().code);
    if let Some((g, f)) = &app.facets
        && *g == made
    {
        return f.clone();
    }
    let f = facets(app);
    app.facets = Some((made, f.clone()));
    app.search.update(cx, |s, cx| s.set_facets(f.clone(), cx));
    f
}

// Reorder only when the reading, query, sort or tree changes. A fold
// clears the key but keeps the rows that own the current selection.
fn rows_now(app: &mut Activity, cx: &mut Cx<Activity>) -> Rc<Rows> {
    let key = RowsKey { generation: app.generation, sort: app.settings.sort, search: app.settings.search.clone(), tree: app.settings.tree };
    let reveal = std::mem::take(&mut app.reveal_selected);
    let rows = if app.rows_cache.key.as_ref() == Some(&key) {
        let rows = app.rows_cache.rows.clone();
        if !reveal {
            return rows;
        }
        rows
    } else {
        Rc::new(make_rows(app))
    };
    let moved = app.rows_cache.rows.ids != rows.ids;
    if moved {
        app.list.cancel_row_press();
    }
    let first = {
        let mut state = app.list.state_mut();
        state.sort = app.settings.sort;
        if moved || reveal {
            sync_selection(&mut state, &mut app.selected, &app.rows_cache.rows.ids, &rows.ids, reveal);
        }
        state.single()
    };
    if reveal && let Some(r) = first {
        app.list.reveal(cx, r);
    }
    app.rows_cache = RowsCache { key: Some(key), rows: rows.clone() };
    rows
}

fn sync_selection(state: &mut olo_kit::list::ListState, selected: &mut Vec<Id>, previous: &[Id], ids: &[Id], reveal: bool) {
    if reveal || previous.is_empty() {
        state.selected.clear();
        if !selected.is_empty() {
            state.selected.extend(olo_kit::list::matching_rows(selected.iter(), ids));
        }
        state.cursor = state.single();
        state.anchor = state.cursor;
        state.roving = false;
    } else if state.cursor.is_some() || state.anchor.is_some() || !state.selected.is_empty() {
        // A PID alone could refer to a new process by the next reading.
        if state.selected.len() <= 3 {
            state.remap_rows(|row| {
                let id = previous.get(row)?;
                ids.iter().position(|p| p == id)
            });
        } else {
            let positions: std::collections::HashMap<_, _> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
            state.remap_rows(|row| positions.get(previous.get(row)?).copied());
        }
        state.anchor = state.anchor.or_else(|| state.single());
        state.cursor = state.cursor.or(state.anchor);
    }
    selected.clear();
    selected.extend(state.selected.iter().map(|&r| ids[r]));
}

/// A cell's text, and for a tree's first column how deep it is and
/// whether it has a triangle (open or not).
fn cell_text(app: &Activity, r: RowRef, column: usize) -> (String, Option<(u16, Option<bool>)>) {
    let Some(pr) = app.processes.get(r.index) else {
        return (String::new(), None);
    };
    let unknown = || "—".to_owned();
    let text = match column {
        0 if app.settings.tree => {
            return (pr.name.clone(), Some((r.depth, r.children.then(|| !app.collapsed.contains(&pr.id())))));
        }
        0 => pr.name.clone(),
        1 => pr.pid.to_string(),
        2 => pr.user.clone(),
        3 => style::decimal(pr.cpu),
        // Kernel threads have no memory of their own.
        4 if pr.memory == 0 => unknown(),
        4 => format_size(pr.memory),
        5 => style::integer(pr.threads),
        6 => pr.read.map_or_else(unknown, |v| Unit::Rate.format(v)),
        7 => pr.written.map_or_else(unknown, |v| Unit::Rate.format(v)),
        8 => pr.sent.map_or_else(unknown, |v| Unit::Rate.format(v)),
        9 => pr.received.map_or_else(unknown, |v| Unit::Rate.format(v)),
        10 => pr.nice.to_string(),
        11 => olo_kit::words::tr(state_name(pr.state)).to_owned(),
        12 => cpu_time(pr.cpu_time),
        13 => started(app, pr.started),
        // A GPU's: how much of it this process keeps busy; blank if it
        // doesn't use it.
        n => pr.gpus.get(n - GPU_COLUMNS).copied().flatten().map_or_else(String::new, style::decimal),
    };
    (text, None)
}

/// Where the GPUs' columns begin.
const GPU_COLUMNS: usize = 14;

/// A GPU's name for its column: its maker and "GPU" ("Intel GPU").
fn short_gpu_name(name: &str) -> String {
    let maker = name.split_whitespace().next().unwrap_or("GPU");
    if maker.eq_ignore_ascii_case("gpu") { "GPU".into() } else { format!("{maker} GPU") }
}

/// An open triangle points down, a closed one right.
fn triangle(g: &mut Painter, mid: Point<Pixels>, open: bool, color: olo_kit::Hsla) {
    let pts = if open { [(-4.0, -2.0), (4.0, -2.0), (0.0, 3.0)] } else { [(-2.0, -4.0), (3.0, 0.0), (-2.0, 4.0)] };
    let mut path = PathBuilder::fill();
    path.move_to(mid + point(px(pts[0].0), px(pts[0].1)));
    path.line_to(mid + point(px(pts[1].0), px(pts[1].1)));
    path.line_to(mid + point(px(pts[2].0), px(pts[2].1)));
    path.close();
    if let Ok(path) = path.build() {
        g.paint_path(path, color);
    }
}

/// Where a tree row's triangle begins, `depth` deep in a Name cell whose
/// left edge is at `cell`.
fn triangle_left(cell: Pixels, depth: u16) -> Pixels {
    cell + px(m::CELL_INSET - 4.0 + depth as f32 * INDENT)
}

/// The list of processes.
fn list(app: &mut Activity, rows: Rc<Rows>, cx: &mut Cx<Activity>) -> Element {
    let mut columns = vec![
        Column::new("Name", 200.0),
        Column::new("ID", 64.0).right(),
        Column::new("User", 72.0),
        Column::new("% CPU", 72.0).right(),
        Column::new("Memory", 76.0).right(),
        Column::new("Threads", 62.0).right(),
        Column::new("Read", 76.0).right(),
        Column::new("Written", 76.0).right(),
        Column::new("Sent", 76.0).right(),
        Column::new("Received", 76.0).right(),
        Column::new("Nice", 44.0).right(),
        Column::new("State", 72.0),
        Column::new("CPU Time", 76.0).right(),
        Column::new("Started", 160.0),
    ];
    // A column for each GPU (% of it this process keeps busy), after the
    // rest (so a sort kept from before is the same column), named by the
    // GPU: "Intel GPU", "NVIDIA GPU".
    let gpu_names: Vec<String> = app.system.gpus.iter().map(|g| short_gpu_name(&g.name)).collect();
    for (i, name) in gpu_names.iter().enumerate() {
        let taken = gpu_names[..i].contains(name);
        let title = if gpu_names.len() == 1 {
            "% GPU".to_owned()
        } else if taken {
            format!("% {name} {i}")
        } else {
            format!("% {name}")
        };
        columns.push(Column::new(SharedString::from(title), 96.0).right());
    }
    let columns: Rc<[Column]> = columns.into();
    let press_columns = columns.clone();
    let (cell_rows, key_rows, columns_n) = (rows.clone(), rows.clone(), columns.len());
    let (names, select_rows, press_rows, open_rows, menu_rows) = (rows.clone(), rows.clone(), rows.clone(), rows.clone(), rows.clone());
    let list = ColumnListView::new(cx, "activity-processes", &app.list, columns, rows.refs.len(), move |app: &Activity, cell, g| {
        let Some(&r) = cell_rows.refs.get(cell.row) else {
            return;
        };
        let (text, tree) = cell_text(app, r, cell.column);
        if let Some((depth, open)) = tree {
            let x = triangle_left(cell.bounds.left(), depth);
            if let Some(open) = open {
                let mid = point(x + px(TRIANGLE / 2.0), cell.bounds.center().y);
                triangle(g, mid, open, cell.text_color);
            }
            cell.bounds = Bounds::from_corners(point(x + px(TRIANGLE + 2.0 - m::CELL_INSET), cell.bounds.top()), cell.bounds.bottom_right());
        }
        cell.text(g, text);
    })
    .empty_text("No processes match.")
    // A row is drawn again only when what it says does (most of a second's
    // samples change a few rows' figures).
    .row_key(move |app: &Activity, row| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        if let Some(&r) = key_rows.refs.get(row) {
            for column in 0..columns_n {
                cell_text(app, r, column).hash(&mut h);
            }
        }
        h.finish()
    })
    .type_select(move |_: &Activity, i| names.names.get(i).cloned().unwrap_or_default())
    .on_sort(cx.listener(|a: &mut Activity, _: &(), cx| {
        a.settings.sort = a.list.state().sort;
        a.store();
        cx.invalidate();
    }))
    .on_select(cx.listener(move |a: &mut Activity, _: &(), cx| {
        let mut state = a.list.state_mut();
        // Select All can start without a keyboard position.
        if let Some(first) = state.single() {
            state.anchor.get_or_insert(first);
            state.cursor.get_or_insert(first);
        }
        a.selected = state.selected.iter().filter_map(|&r| select_rows.ids.get(r).copied()).collect();
        drop(state);
        cx.invalidate();
    }))
    // A row can scroll without repainting. Locate its triangle at the press.
    .on_press(cx.asks(move |a: &mut Activity, &(row, at): &(usize, Point<Pixels>), cx| {
        let Some(r) = press_rows.refs.get(row).filter(|r| a.settings.tree && r.children) else { return false };
        let x = triangle_left(a.list.cell_window_bounds(&press_columns, row, 0).left(), r.depth);
        let hit = (x - px(2.0)..x + px(TRIANGLE + 2.0)).contains(&at.x);
        let Some(&id) = press_rows.ids.get(row).filter(|_| hit) else { return false };
        if !a.collapsed.remove(&id) {
            a.collapsed.insert(id);
        }
        a.rows_cache.key = None;
        cx.invalidate();
        true
    }))
    .on_open(cx.listener(move |a: &mut Activity, row: &usize, cx| {
        if let Some(&id) = open_rows.ids.get(*row) {
            a.inspect(id, cx);
        }
    }))
    .on_context(cx.listener(move |a: &mut Activity, &(row, at): &(usize, Point<Pixels>), cx| {
        let Some(&id) = menu_rows.ids.get(row) else {
            return;
        };
        // On a chosen row: for every one chosen; else that row, chosen.
        if !a.selected.contains(&id) {
            a.selected = vec![id];
        }
        cx.invalidate();
        let ids = a.chosen();
        if ids.is_empty() {
            return;
        }
        let (menu, to) = (row_menu(a, &ids), cx.view_ref());
        menu::context_menu(cx, menu, at, crate::runs(to));
    }));

    div().size_full().flex().flex_col().child(list).into_any_element()
}

pub fn view(app: &mut Activity, width: f32, cx: &mut Cx<Activity>) -> Element {
    let tree = app.browser.as_ref().and_then(|b| b.tree.clone());
    let layout = tree.as_deref();
    let parts = |group: &str, defaults: &'static [&'static str]| -> Vec<&str> {
        match layout {
            Some(root) => root.find(group).into_iter().flat_map(|p| p.children.iter().map(|c| c.kind.as_str())).collect(),
            None => defaults.to_vec(),
        }
    };
    let order = parts("ProcessTools", &["ProcessSearch", "ProcessFilters", "ProcessTree"]);
    let buttons = parts("ProcessActions", &["InspectProcess", "QuitProcess", "ForceQuitProcess"]);
    let facets = facets_now(app, cx);
    let tree_w = if order.contains(&"ProcessTree") { 64.0 } else { 0. };
    let bar_w = FilterBar::width(&app.settings.search, &facets) + m::SPACING + 40.0;
    let one_row = width - bar_w - tree_w - 2.0 * m::SPACING >= 220.0;
    // In a short tile leave room for the rows. The search field offers
    // the same filters and the Process menu has the selection's actions.
    let short = f32::from(cx.viewport_size().height) < 300.0;
    // (The search field clears it all.)
    let filters = FilterBar::new("activity-processes", app.settings.search.clone(), facets).no_clear().on_change(cx.listener(|a: &mut Activity, text: &String, cx| {
        let to = text.clone();
        a.search.update(cx, |s, cx| s.set_text(to, cx));
        a.settings.search = text.clone();
        a.store();
        cx.invalidate();
    }));
    let tree =
        div().w(px(tree_w)).flex_shrink_0().child(CheckBox::new("Tree", app.settings.tree).id("activity-tree").height(m::CONTROL_HEIGHT).on_toggle(cx.listener(|a: &mut Activity, on: &bool, cx| {
            a.settings.tree = *on;
            a.store();
            cx.invalidate();
        })));
    let mut filters = Some(filters);
    let mut tree = Some(tree);
    let mut row = div().flex().flex_row().items_center().gap(px(m::SPACING));
    let mut below = None;
    for part in order {
        match part {
            "ProcessSearch" => row = row.child(div().flex_1().min_w_0().child(&app.search)),
            "ProcessTree" => row = row.children(tree.take()),
            "ProcessFilters" if one_row => row = row.children(filters.take().map(|f| f.max_width(bar_w))),
            "ProcessFilters" if !short || layout.is_some_and(|p| p.find("ProcessSearch").is_none()) => {
                let indent = olo_kit::search::list_indent(cx);
                below = filters.take().map(|f| div().pl(px(indent)).child(f.max_width((width - indent).max(1.))));
            }
            _ => {}
        }
    }
    let controls = div().flex().flex_col().gap(px(m::SPACING)).child(row).children(below);

    // Drop filtered selections before building the actions below the list.
    let rows = rows_now(app, cx);
    // The totals and the buttons under the list.
    let threads: u64 = app.processes.iter().map(|p| p.threads as u64).sum();
    let summary: SharedString = olo_kit::tr!(
        "{} of {} processes, {} threads · {} CPU",
        style::thousands(rows.refs.len()),
        style::thousands(app.processes.len()),
        style::integer(threads),
        app.latest("cpu").map(|v| style::percent(v, 0)).unwrap_or_default()
    )
    .into();
    // The buttons act on every process chosen (Inspect on the first).
    let bw = 96.0;
    let actions = buttons
        .iter()
        .filter_map(|&kind| {
            Some(match kind {
                "InspectProcess" => ("Inspect", "inspect"),
                "QuitProcess" => ("Quit", "quit"),
                "ForceQuitProcess" => ("Force Quit…", "force-quit"),
                _ => return None,
            })
        })
        .collect::<Vec<_>>();
    let buttons_w = actions.iter().map(|(label, _)| button_width(label, false).max(bw)).sum::<f32>() + actions.len().saturating_sub(1) as f32 * m::SPACING;
    let summary_w = f32::from(style::text_width(summary.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
    let beside = summary_w + m::SPACING + buttons_w <= width;
    let summary = StringView::new(summary).wrap(!beside).into_element();
    let show_buttons = beside || !short || layout.is_some_and(|t| t.find("ProcessStatus").is_none());
    let mut actions = if show_buttons && !actions.is_empty() {
        let sel = app.chosen();
        let ids = ids_text(&sel);
        let buttons = actions.into_iter().map(|(label, cmd)| {
            let command = format!("{cmd}:{ids}");
            Button::new(label).min_width(bw).enabled(!sel.is_empty() && app.route.allows(&command)).on_click(cx.listener(move |a: &mut Activity, _: &ClickEvent, cx| a.run(&command, cx)))
        });
        Some(div().flex().flex_row().flex_wrap().justify_end().gap(px(m::SPACING)).children(buttons))
    } else {
        None
    };
    let mut list = Some(rows);
    let mut controls = Some(controls);
    let mut summary = Some(summary);
    let parts: Vec<_> = layout.into_iter().flat_map(|t| &t.children).filter(|p| p.kind != "MonitorNavigation").collect();
    let order = if layout.is_some() { parts.iter().map(|p| p.kind.as_str()).collect::<Vec<_>>() } else { vec!["ProcessTools", "ProcessList", "ProcessStatus", "ProcessActions"] };
    let mut content = div().size_full().flex().flex_col().gap(px(m::SPACING));
    let mut i = 0;
    let mut group = 0;
    while i < order.len() {
        let kind = order[i];
        match kind {
            "ProcessTools" => content = content.children(controls.take()),
            "ProcessList" => {
                if app.shows_process_list()
                    && let Some(rows) = list.take()
                {
                    content = content.child(div().flex_1().min_h_0().child(self::list(app, rows, cx)));
                }
            }
            "ProcessStatus" if beside && order.get(i + 1) == Some(&"ProcessActions") => {
                content = content.child(div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING)).flex_shrink_0().children(summary.take()).children(actions.take()));
            }
            "ProcessStatus" => content = content.children(summary.take()),
            "ProcessActions" => content = content.children(actions.take()),
            _ => {
                let first = i;
                while i < order.len() && crate::monitor::group(order[i]) != Some(crate::Section::Processes) {
                    i += 1
                }
                if let Some(browser) = app.browser.as_mut() {
                    if browser.card_scrolls.len() == group {
                        browser.card_scrolls.push(olo_kit::ScrollHandle::new());
                    }
                    let scroll = browser.card_scrolls[group].clone();
                    content = content.children(crate::sections::alongside_processes(app, &parts[first..i], width, &scroll, cx));
                    group += 1;
                }
                continue;
            }
        }
        i += 1;
    }
    content.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_only_monitor_cannot_act_on_a_selection_from_its_hidden_list() {
        use olo_kit::{WindowHandle, WindowOptions, lint, parts::Part};
        use std::sync::Arc;

        let _lint = lint::Lint::new();
        let part = |kind: &str| Part { kind: kind.into(), key: kind.into(), ..Default::default() };
        let layout = |list: Option<Part>| {
            let children = list.into_iter().chain([part("ProcessStatus")]).collect();
            let tree = Part { children, ..part("MonitorModel") };
            crate::monitor::validate_monitor(&tree).unwrap();
            Arc::new(tree)
        };
        let full = layout(Some(part("ProcessList")));
        let open = || {
            let window = olo_kit::open_window(WindowOptions::new("Activity (otalk)", 900., 620.), Activity::example);
            window.update(|app, cx| app.run("select:101", cx));
            window
        };
        let show = |window: &WindowHandle<Activity>, tree| {
            window.update(move |app, cx| app.set_composition(Some(tree), cx));
            lint::drawn(window, |cx| {
                let selected = cx.agent_nodes().iter().any(|n| n.role == "Row" && n.selected == Some(true));
                let inspect = cx.update_main_view(|app: &mut Activity, _| app.otalk_menus().iter().any(|menu| menu.find_action("inspect-process").is_some_and(|a| a.enabled))).unwrap();
                (selected, inspect)
            })
        };
        let (first, second) = (open(), open());
        assert_eq!(show(&first, full.clone()), (true, true));
        assert_eq!(show(&second, full.clone()), (true, true));
        assert_eq!(show(&first, layout(None)), (false, false));
        for flag in ["hidden", "away"] {
            let mut list = part("ProcessList");
            list.props.insert(flag.into(), true.into());
            assert_eq!(show(&first, layout(Some(list))), (false, false));
        }
        assert_eq!(show(&second, full.clone()), (true, true));
        assert_eq!(show(&first, full), (true, true));
        first.close();
        second.close();
    }

    #[test]
    fn a_reused_pid_cannot_inherit_the_selection() {
        use olo_kit::list::ListState;
        let [old, new, kept] = [Id::new(41, 5), Id::new(41, 11), Id::new(42, 7)];
        let mut state = ListState { multiple: true, ..Default::default() };
        let mut selected = vec![old, kept];
        sync_selection(&mut state, &mut selected, &[], &[old, kept], true);
        assert_eq!(state.single(), Some(0));
        sync_selection(&mut state, &mut selected, &[old, kept], &[kept, new], false);
        assert_eq!(selected, [kept]);
        assert_eq!((state.cursor(), state.anchor), (Some(0), Some(0)));
        sync_selection(&mut state, &mut selected, &[kept, new], &[new], false);
        assert!(selected.is_empty());
        assert_eq!((state.cursor(), state.anchor), (None, None));
    }

    #[test]
    fn times() {
        assert_eq!(cpu_time(75.25), "1:15.2");
        assert_eq!(cpu_time(3725.0), "1:02:05");
        assert_eq!(state_name('D'), "Waiting");
    }
}
