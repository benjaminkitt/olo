//! A process's inspector (Get Info for a process): what it is and how
//! it is doing, over tabs of its threads, open files, memory, environment
//! and resources (the cores it may use, how the kernel treats it when
//! memory runs out, its limits) and what the supervisor (Preferences ▸
//! Performance) found about it, with what can be done to it. Its details
//! are read on a worker (or by the helper, with full access) at each
//! sample.

use std::{
    collections::{HashMap, VecDeque},
    rc::Rc,
    time::Instant,
};

use olo_kit::words::{of_text, tr};
use olo_kit::{
    ClipboardItem, Corner, Cx, Element, FontWeight, Hsla, IntoElement as _, Menu, MenuBar, Painter, ParentElement as _, ScrollHandle, SharedString, Styled as _, View, ViewRef, WindowCx, agent,
    canvas, clipboard, div,
    files::format_size,
    menu, metrics as m,
    palette::Hue,
    px,
    style::{self, c},
    theme,
    widgets::{
        Button, CheckBox, Column, ColumnListView, EmptyState, Graph, HEADER_HEIGHT, ListModel, MenuField, ScrollView, Series, StringView, TabView,
        dashboard::{self, Facts, facts_label_width},
        nice_ceiling,
    },
};

use olo_system::process::Id;

use crate::{
    Access, Shared,
    actions::Action,
    details::Details,
    processes::{Background, BackgroundChange, PRIORITIES, Said, ids_text, signal_menu, state_name},
    sample::{Proc, System},
    sections::{self, duration},
};

pub const TABS: [&str; 7] = ["General", "Threads", "Open Files", "Memory", "Environment", "Resources", "Supervisor"];
/// The Supervisor tab: what the supervisor's alert and Deskbar's menu open.
pub const SUPERVISOR_TAB: usize = 6;
const HEAD: f32 = 64.0;
// A horizontal third has room beside the lists for a second column.
const SHORT: f32 = 340.0;
const TWO_COLUMNS: f32 = 880.0;

const OOM: [(i32, &str); 5] = [(1000, "First to Go"), (500, "Sooner"), (0, "Normally"), (-500, "Later"), (-1000, "Never")];

/// What a sample says of an inspected process: it (None: it has quit),
/// its parent and that one's name, and the machine's figures its tabs go by.
#[derive(Clone, Default)]
pub struct Seen {
    pub proc: Option<Proc>,
    pub parent: Option<(Id, String)>,
    pub uptime: f64,
    pub cores: usize,
    /// Whether the sample listed any processes.
    pub listed: bool,
}

impl Seen {
    pub fn of(list: &[Proc], system: &System, process: Id) -> Seen {
        let proc = list.iter().find(|p| p.id() == process).cloned();
        let parent = proc.as_ref().and_then(|p| list.iter().find(|q| q.pid == p.ppid)).map(|q| (q.id(), q.name.clone()));
        Seen { proc, parent, uptime: system.uptime, cores: system.cores, listed: !list.is_empty() }
    }
}

/// What an inspector is told, by the app.
pub enum Msg {
    /// What every window knows changed (settings, access, the supervisor).
    Shared(Box<Shared>),
    /// A sample's account of its process.
    Seen(Box<Seen>),
    Details(Result<Box<Details>, String>),
    /// Show this tab.
    Tab(usize),
    /// Something that couldn't be done.
    Alert(String),
    /// What came of a change to the Background list made here.
    Said(Said),
}

pub struct Inspector {
    pub process: Id,
    pub name: String,
    tab: usize,
    details: Option<Result<Details, String>>,
    /// Each thread's ticks at the last reading, and when.
    before: Option<(Instant, HashMap<Id, u64>)>,
    thread_cpu: HashMap<i32, f64>,
    /// Threads, open files, memory maps, environment, limits.
    lists: [ListModel; 5],
    facts_scroll: ScrollHandle,
    cpu_scroll: ScrollHandle,
    memory_scroll: ScrollHandle,
    /// The cores chosen, while changing them.
    cores: Option<Vec<bool>>,
    shared: Shared,
    seen: Seen,
    /// Its CPU over time, since the inspector opened.
    history: Rc<VecDeque<(f64, f64)>>,
    /// When the latest sample came.
    last: Option<f64>,
    hz: f64,
}

type Me = ViewRef<Inspector>;

impl Inspector {
    pub fn new(process: Id, name: String, tab: usize, shared: Shared, seen: Option<Seen>, _: &mut Cx<Self>) -> Self {
        let lists = std::array::from_fn(|_| ListModel::new(false));
        // SAFETY: sysconf has no preconditions.
        let hz = if shared.route == crate::Route::Example { 100. } else { unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64 };
        Inspector {
            process,
            name,
            tab: tab.min(TABS.len() - 1),
            // (It had quit before this opened, and which it was isn't known.)
            details: process.start.is_none().then(|| Err(tr("The process has quit.").to_owned())),
            before: None,
            thread_cpu: HashMap::new(),
            lists,
            facts_scroll: ScrollHandle::new(),
            cpu_scroll: ScrollHandle::new(),
            memory_scroll: ScrollHandle::new(),
            cores: None,
            shared,
            seen: seen.unwrap_or_default(),
            history: Default::default(),
            last: None,
            hz,
        }
    }

    /// New details: each thread's CPU since the last.
    fn take(&mut self, d: Result<Details, String>) {
        if let Ok(d) = &d {
            let now = Instant::now();
            let ticks: HashMap<Id, u64> = d.threads.iter().filter(|t| t.start != 0).map(|t| (Id::new(t.tid, t.start), t.ticks)).collect();
            if let Some((at, was)) = &self.before {
                let secs = now.duration_since(*at).as_secs_f64().max(0.001);
                self.thread_cpu = ticks.iter().map(|(id, t)| (id.pid, was.get(id).map_or(0.0, |w| t.saturating_sub(*w) as f64 / self.hz / secs * 100.0))).collect();
            } else if self.shared.route == crate::Route::Example
                && let Some(proc) = &self.seen.proc
            {
                self.thread_cpu.insert(proc.pid, proc.cpu);
            }
            self.before = Some((now, ticks));
        }
        self.details = Some(d);
    }

    /// A sample's account of it: its CPU kept for the graph.
    fn saw(&mut self, seen: Seen) {
        let at = self.shared.clock.elapsed().as_secs_f64();
        if let Some(p) = &seen.proc {
            let h = Rc::make_mut(&mut self.history);
            if self.shared.route == crate::Route::Example && h.is_empty() {
                h.extend(crate::example::process_history(at, p.cpu));
            }
            h.push_back((at, p.cpu));
            while h.front().is_some_and(|(t, _)| *t < at - crate::KEEP_SECONDS) {
                h.pop_front();
            }
        }
        self.last = Some(at);
        self.seen = seen;
    }

    /// A failed details read says nothing about whether the process
    /// exited, even if it arrives before the first process list.
    fn gone(&self) -> bool {
        self.process.start.is_none() || (self.seen.listed && self.seen.proc.is_none())
    }

    /// The inspected process, where `id` is its number alone: that means it
    /// in this window, whatever process has the number by now.
    fn own(&self, id: Id) -> Option<Id> {
        (id == Id { pid: self.process.pid, start: None }).then_some(self.process)
    }

    /// The process `id` means in this window.
    fn meant(&self, id: Id) -> Id {
        self.own(id).unwrap_or_else(|| crate::meant(id, None))
    }

    /// Whether `command` would do something to the inspected process, or
    /// say something of it.
    fn acts(&self, command: &str) -> bool {
        let mut parts = command.split(':');
        match (parts.next(), parts.next()) {
            (Some("quit-process" | "force-quit-process"), None) => true,
            (Some("signal" | "nice" | "quit" | "force-quit" | "copy-command" | "show-program" | "select" | "inspect"), Some(ids)) => {
                crate::id_list(ids).is_some_and(|ids| ids.into_iter().any(|id| self.own(id).unwrap_or(id) == self.process))
            }
            _ => false,
        }
    }

    /// `command` as the app is given it: where it is for processes, the
    /// inspected one is named by when it started too. The app would take its
    /// number alone for whichever process it lists by that, or has it now.
    fn for_app(&self, command: &str) -> String {
        if let Some((what @ ("quit" | "force-quit" | "copy-pid" | "copy-command" | "show-program" | "select" | "inspect"), ids)) = command.split_once(':')
            && let Some(ids) = crate::id_list(ids)
        {
            let ids: Vec<Id> = ids.into_iter().map(|id| self.own(id).unwrap_or(id)).collect();
            return format!("{what}:{}", ids_text(&ids));
        }
        command.to_owned()
    }

    fn current_menus(&self) -> Vec<Menu> {
        if self.shared.route == crate::Route::Example {
            return vec![Menu::new("File").app_items(None).item("Close", "close").key("w")];
        }
        let nices: Vec<i32> = self.seen.proc.iter().map(|p| p.nice).collect();
        let procs: Vec<&Proc> = self.seen.proc.iter().collect();
        let background = Background::of(&procs, crate::uid(), &self.shared.background, &self.shared.supervisor);
        let process = self.seen.proc.is_some().then_some(self.process);
        crate::menus(&self.shared.settings, &self.shared.sections, self.shared.access, process.as_slice(), &nices, background, true)
    }

    /// `command` from its menus and buttons: the Process menu's acting
    /// on this one; what isn't about it is the app's.
    fn run_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        if self.shared.route == crate::Route::Example && command != "close" || !self.shared.route.allows(command) {
            return;
        }
        let (process, access) = (self.process, self.shared.access);
        if self.gone() && self.acts(command) {
            return crate::alert(tr("The process has quit."), cx);
        }
        let listed = |pid| self.seen.proc.as_ref().filter(|p| p.pid == pid);
        if let Some(actions) = crate::process_actions(command, |id| self.meant(id)) {
            return crate::act_all(self.shared.route, access, actions, cx);
        }
        if let Some(change) = BackgroundChange::of_command(command, crate::uid(), listed, &self.shared.background) {
            let me = cx.messenger();
            return change.save(move |said| {
                me.send(Msg::Said(said));
            });
        }
        if let Some(path) = command.strip_prefix("open-path:") {
            let _ = olo_kit::tracker::open(std::path::Path::new(path));
            return;
        }
        if let Some(text) = command.strip_prefix("copy-text:") {
            return clipboard::write(ClipboardItem::new_string(text.to_owned()));
        }
        if let Some(name) = command.strip_prefix("supervisor-ignore:") {
            return sections::supervise(sections::Supervise::Ignore(name.to_owned()));
        }
        if let Some(id) = command.strip_prefix("inspect:").and_then(|id| id.parse::<Id>().ok()) {
            return self.shared.route.send(crate::Msg::Inspect(self.meant(id), 0, None));
        }
        match command {
            "close" => cx.close_window(),
            "quit-process" => crate::quit_processes(self.shared.route, access, vec![process], self.name.clone(), false, cx),
            "force-quit-process" => crate::quit_processes(self.shared.route, access, vec![process], self.name.clone(), true, cx),
            "full-access" => self.shared.route.send(crate::Msg::GetAccess(Vec::new())),
            "supervisor-preferences" => sections::supervise(sections::Supervise::Preferences),
            _ => self.shared.route.send(crate::Msg::Command(self.for_app(command))),
        }
    }

    /// `command`, from a handler that has only the window.
    fn run(me: &Me, command: &str, cx: &mut WindowCx) {
        let command = command.to_owned();
        me.update(cx, move |v, cx| v.run_command(&command, cx));
    }

    fn act_on(me: &Me, action: Action, cx: &mut WindowCx) {
        me.update(cx, move |v, cx| v.act(action, cx));
    }

    fn act(&self, action: Action, cx: &mut WindowCx) {
        crate::act_all(self.shared.route, self.shared.access, vec![action], cx);
    }

    fn general(&self, me: &Me, d: &Details, proc: Option<&Proc>, width: f32) -> Element {
        let p = theme::palette();
        let status = |k: &str| d.status.iter().find(|(n, _)| n == k).map(|(_, v)| v.parse::<u64>().map(style::integer).unwrap_or_else(|_| v.clone()));
        let parent = proc.map(|pr| pr.ppid).unwrap_or(0);
        let parent_name = self.seen.parent.as_ref().map(|(_, name)| format!("{name} ")).unwrap_or_default();
        let io = |k: &str| d.io.as_ref().and_then(|io| io.iter().find(|(n, _)| n == k).map(|(_, v)| *v));
        // A kernel thread has no program or folder, even to root.
        let unreadable = if proc.is_some_and(Proc::is_kernel_thread) { tr("None: a kernel thread") } else { tr("Needs full access") };
        let mut rows: Vec<(&str, String)> = vec![
            ("Program", d.exe.clone().unwrap_or_else(|| unreadable.into())),
            ("Command", if d.command.is_empty() { "—".into() } else { d.command.join(" ") }),
            ("Folder", d.cwd.clone().unwrap_or_else(|| unreadable.into())),
            ("Parent", if parent > 0 { format!("{parent_name}({parent})") } else { "—".into() }),
            ("User", proc.map_or_else(String::new, |pr| format!("{} ({})", pr.user, pr.uid))),
        ];
        if let Some(pr) = proc {
            let ago = self.seen.uptime - pr.started;
            rows.push(("Started", olo_kit::tr!("{} ago", duration(ago))));
            rows.push(("CPU time", duration(pr.cpu_time)));
        }
        rows.push(("Scheduling", of_text(&d.policy).to_string()));
        let cores = match &d.affinity {
            Some(a) if a.len() >= self.seen.cores => olo_kit::tr!("Any of the {}", style::thousands(self.seen.cores)),
            Some(a) => a.iter().map(|c| (c + 1).to_string()).collect::<Vec<_>>().join(", "),
            None => "—".into(),
        };
        rows.push(("Cores", cores));
        if let (Some(voluntary), Some(forced)) = (status("voluntary_ctxt_switches"), status("nonvoluntary_ctxt_switches")) {
            rows.push(("Context switches", olo_kit::tr!("{} voluntary, {} forced", voluntary, forced)));
        }
        if let (Some(r), Some(w)) = (io("read_bytes"), io("write_bytes")) {
            rows.push(("Disk", olo_kit::tr!("{} read, {} written", format_size(r), format_size(w))));
        }
        if let (Some(r), Some(w)) = (io("rchar"), io("wchar")) {
            rows.push(("All I/O", olo_kit::tr!("{} read, {} written", format_size(r), format_size(w))));
        }
        rows.push(("Control group", if d.cgroup.is_empty() { "—".into() } else { d.cgroup.clone() }));
        if !d.namespaces.is_empty() {
            rows.push(("Isolated", d.namespaces.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(", ")));
        }
        // Priority, as one more fact (its field's text on the values'
        // line), and the parent.
        let facts: Vec<_> = rows.into_iter().map(|(label, value)| (olo_kit::words::of(label), SharedString::from(value))).collect();
        let label_w = facts_label_width(facts.iter().map(|(label, _)| label.as_ref()));
        let (dim, text) = (style::disabled_text(&p), c(p.panel_text));
        let nice = proc.map_or(0, |pr| pr.nice);
        let options: Vec<SharedString> = PRIORITIES.iter().map(|(n, name)| SharedString::from(format!("{} ({n})", tr(name)))).collect();
        let chosen = PRIORITIES.iter().position(|(n, _)| *n == nice).unwrap_or_else(|| PRIORITIES.iter().position(|(n, _)| *n >= nice).unwrap_or(3));
        let process = self.process;
        let nice_me = *me;
        // MenuField snaps its frame before adding the text inset. On the
        // 4-point grid the frame lands on a whole pixel at every scale.
        let divider = (label_w - m::TEXT_INSET).max(olo_kit::widgets::divider_for(&["Priority"]));
        let divider = (divider / 4.0).ceil() * 4.0;
        let field = MenuField::new(SharedString::from(format!("inspect-nice-{}", process.pid)), options, chosen)
            .enabled(self.shared.route != crate::Route::Example)
            .label("Priority")
            .quiet_label()
            .divider(divider)
            .on_change(move |i, cx| {
                let nice = PRIORITIES[*i].0;
                Inspector::act_on(&nice_me, Action::Nice { process, nice }, cx);
            });
        let mut row = div().flex().items_center().gap(px(m::SPACING)).mt(px(m::TIGHT)).flex_shrink_0();
        if parent > 1 {
            let up = *me;
            let shown = self.seen.parent.as_ref().map_or(Id { pid: parent, start: None }, |(id, _)| *id);
            let button = Button::new("Inspect Parent").min_width(130.0).on_click(move |_, cx| Inspector::run(&up, &format!("inspect:{shown}"), cx));
            let room = width - m::SPACING - button.natural_width();
            row = if room < field.natural_width() { row.flex_col().items_end().child(field.width(width)) } else { row.flex_row().justify_between().child(field.width(room.min(divider + 200.0))) };
            row = row.child(button);
        } else {
            row = row.child(field.width(width.min(divider + 200.0)));
        }
        let height = dashboard::facts_height(facts.len());
        let facts = ScrollView::new(&self.facts_scroll).auto_hide(true).border(false).child(Facts::new(facts).label_width(divider + m::TEXT_INSET).colors(dim, text));
        div().flex().flex_col().size_full().child(div().h(px(height)).min_h_0().child(facts)).child(row).into_any_element()
    }

    fn threads(&self, d: &Details, cx: &mut Cx<Self>) -> Element {
        let columns = vec![
            Column::new("ID", 70.0).right(),
            Column::new("Name", 190.0),
            Column::new("State", 80.0),
            Column::new("% CPU", 60.0).right().fits_title(),
            Column::new("Nice", 50.0).right(),
            Column::new("Core", 50.0).right(),
        ];
        let mut rows: Vec<&crate::details::Thread> = d.threads.iter().collect();
        let (col, asc) = self.lists[0].state().sort.unwrap_or((3, false));
        let cpu = |t: &crate::details::Thread| self.thread_cpu.get(&t.tid).copied().unwrap_or(0.0);
        rows.sort_by(|a, b| {
            let o = match col {
                0 => a.tid.cmp(&b.tid),
                1 => a.name.cmp(&b.name),
                2 => state_name(a.state).cmp(state_name(b.state)),
                3 => cpu(a).total_cmp(&cpu(b)),
                4 => a.nice.cmp(&b.nice),
                _ => a.core.cmp(&b.core),
            }
            .then(a.tid.cmp(&b.tid));
            if asc { o } else { o.reverse() }
        });
        self.lists[0].state_mut().sort = Some((col, asc));
        let cells: Rc<Vec<[String; 6]>> = Rc::new(
            rows.iter()
                .map(|t| [t.tid.to_string(), t.name.clone(), olo_kit::words::tr(state_name(t.state)).to_owned(), style::decimal(cpu(t)), t.nice.to_string(), (t.core + 1).to_string()])
                .collect(),
        );
        // (Sorted as it is drawn, from the list's sort: nothing to be told.)
        list(ColumnListView::new(cx, format!("inspect-threads-{}", self.process.pid), &self.lists[0], columns, cells.len(), text_cells(cells)).on_sort(|_, _| {}))
    }

    fn files(&self, me: &Me, d: &Details, cx: &mut Cx<Self>) -> Element {
        let Some(files) = &d.files else { return needs_access(me, self.shared.access, "Its open files can be seen with full access.") };
        let columns = vec![Column::new("FD", 50.0).right(), Column::new("Kind", 70.0), Column::new("Mode", 50.0), Column::new("What", 400.0)];
        let cells: Rc<Vec<[String; 4]>> = Rc::new(files.iter().map(|f| [f.fd.to_string(), of_text(&f.kind).to_string(), f.mode.clone(), f.target.clone()]).collect());
        let paths: Rc<Vec<Option<String>>> = Rc::new(files.iter().map(|f| (f.kind == "File" || f.kind == "Folder").then(|| f.target.clone())).collect());
        let (open_me, open_paths) = (*me, paths.clone());
        let (menu_me, menu_cells) = (*me, cells.clone());
        let n = cells.len();
        list(
            ColumnListView::new(cx, format!("inspect-files-{}", self.process.pid), &self.lists[1], columns, n, text_cells(cells))
                .empty_text("No open files.")
                .on_open(move |row, cx| {
                    if let Some(Some(path)) = open_paths.get(*row) {
                        Inspector::run(&open_me, &format!("open-path:{path}"), cx);
                    }
                })
                .on_context(move |&(row, at), cx| {
                    let Some(cl) = menu_cells.get(row) else { return };
                    let menu = match paths.get(row) {
                        Some(Some(path)) => Menu::new("").item("Show in Tracker", format!("open-path:{path}")).separator().item("Copy Path", format!("copy-text:{path}")),
                        _ => Menu::new("").item("Copy", format!("copy-text:{}", cl[3])),
                    };
                    let to = menu_me;
                    menu::context_menu(cx, menu, at, move |cmd, cx| Inspector::run(&to, cmd, cx));
                }),
        )
    }

    fn memory(&self, me: &Me, d: &Details, width: f32, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let names = [
            ("Rss", "Resident"),
            ("Pss", "Its share"),
            ("Pss_Anon", "Its share, private"),
            ("Pss_File", "Its share, of files"),
            ("Shared_Clean", "Shared, unchanged"),
            ("Shared_Dirty", "Shared, changed"),
            ("Private_Clean", "Private, unchanged"),
            ("Private_Dirty", "Private, changed"),
            ("Swap", "Swapped out"),
            ("Locked", "Locked in memory"),
        ];
        let mut out = div().flex().flex_col().size_full();
        if let Some(mem) = &d.memory {
            let mut rows: Vec<(SharedString, SharedString)> =
                names.iter().filter_map(|(k, label)| mem.iter().find(|(n, _)| n == k).map(|(_, v)| (SharedString::from(*label), SharedString::from(format_size(*v))))).collect();
            // A vertical third fits one column of readings. In a horizontal
            // third, leave the mappings their own column beside the readings.
            let pair = width >= 540.0;
            let right = if pair { rows.split_off(rows.len().div_ceil(2)) } else { Vec::new() };
            let height = dashboard::facts_height(rows.len());
            let (dim, text) = (style::disabled_text(&p), c(p.panel_text));
            let column = |rows| div().flex_1().min_w_0().child(Facts::new(rows).colors(dim, text));
            let readings = div().flex().flex_row().gap(px(m::SECTION)).flex_shrink_0().child(column(rows)).children(pair.then(|| column(right)));
            let facts = ScrollView::new(&self.memory_scroll).auto_hide(true).border(false).child(readings);
            out = if f32::from(cx.viewport_size().height) < SHORT && width >= TWO_COLUMNS {
                out.flex_row().gap(px(m::SECTION)).child(div().flex_1().min_w_0().child(facts))
            } else {
                out.gap(px(m::SPACING)).child(div().h(px(height)).min_h_0().max_h(olo_kit::relative(0.5)).child(facts))
            };
        }
        let Some(regions) = &d.regions else { return out.child(div().flex_1().min_h_0().child(needs_access(me, self.shared.access, "What it maps can be seen with full access."))).into_any_element() };
        let columns = vec![Column::new("Mapped", 340.0), Column::new("Mappings", 70.0).right().fits_title(), Column::new("Size", 80.0).right(), Column::new("Access", 60.0)];
        let cells: Rc<Vec<[String; 4]>> = Rc::new(regions.iter().map(|r| [r.path.clone(), style::thousands(r.count), format_size(r.size), r.perms.clone()]).collect());
        out.child(list(ColumnListView::new(cx, format!("inspect-maps-{}", self.process.pid), &self.lists[2], columns, cells.len(), text_cells(cells)))).into_any_element()
    }

    fn environment(&self, me: &Me, d: &Details, cx: &mut Cx<Self>) -> Element {
        let Some(env) = &d.environment else { return needs_access(me, self.shared.access, "Its environment can be seen with full access.") };
        let columns = vec![Column::new("Name", 180.0), Column::new("Value", 400.0)];
        let cells: Rc<Vec<[String; 2]>> = Rc::new(env.iter().map(|(k, v)| [k.clone(), v.clone()]).collect());
        let (menu_me, menu_cells) = (*me, cells.clone());
        let pid = self.process.pid;
        list(ColumnListView::new(cx, format!("inspect-env-{pid}"), &self.lists[3], columns, cells.len(), text_cells(cells)).empty_text("No environment.").on_context(move |&(row, at), cx| {
            let Some([k, v]) = menu_cells.get(row) else { return };
            let menu = Menu::new("").item("Copy Value", format!("copy-text:{v}")).item("Copy Name and Value", format!("copy-text:{k}={v}"));
            let to = menu_me;
            menu::context_menu(cx, menu, at, move |cmd, cx| Inspector::run(&to, cmd, cx));
        }))
    }

    fn resources(&self, me: &Me, d: &Details, width: f32, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let n = self.seen.cores.max(1);
        // The cores it may run on.
        let allowed: Vec<bool> = (0..n).map(|i| d.affinity.as_ref().is_none_or(|a| a.contains(&i))).collect();
        let cores = self.cores.clone().filter(|c| c.len() == n).unwrap_or_else(|| allowed.clone());
        // Both labels on one divider, BeOS style.
        let allowed_on = tr("May run on:");
        let divider = facts_label_width([allowed_on, tr("Out of memory:")]);
        let text = c(p.panel_text);
        let may = canvas(move |g, b| {
            let r = style::label(g, b.right() - px(m::LABEL_GAP), b.top() + px(m::MARK_ROW / 2.0), style::Align::Right, allowed_on, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), text);
            agent::record(g, agent::Node::label(allowed_on, r));
        })
        .w(px(divider))
        .flex_shrink_0();
        // In a horizontal third, put the settings beside the limits.
        let short = f32::from(cx.viewport_size().height) < SHORT;
        let beside = short && width >= TWO_COLUMNS;
        let settings_width = if beside {
            (width - m::SECTION) / 2.0
        } else if short {
            width - olo_kit::widgets::SCROLL_BAR
        } else {
            width
        };
        let numbers: Vec<_> = (1..=n).map(|i| i.to_string()).collect();
        let cell = numbers.iter().map(|label| olo_kit::widgets::check_box_width(label)).fold(0.0, f32::max) + m::SPACING;
        let per_row = ((settings_width - divider) / cell).floor().max(1.0) as usize;
        let mut boxes = div().flex().flex_row().flex_wrap().w_full().flex_shrink_0();
        for (i, number) in numbers.into_iter().enumerate() {
            let (to, all) = (*me, cores.clone());
            boxes = boxes.child(div().w(px(cell)).h(px(m::MARK_ROW)).child(
                CheckBox::new(number, cores[i]).enabled(self.shared.route != crate::Route::Example).id(format!("inspect-core-{i}")).on_toggle(move |on, cx| {
                    let mut next = all.clone();
                    next[i] = *on;
                    to.update(cx, move |v, cx| {
                        v.cores = Some(next);
                        cx.invalidate();
                    });
                }),
            ));
        }
        let changed = cores != allowed;
        let process = self.process;
        let (apply_me, revert_me) = (*me, *me);
        let chosen_cores: Vec<usize> = cores.iter().enumerate().filter(|(_, on)| **on).map(|(i, _)| i).collect();
        let apply = Button::new("Apply").min_width(90.0).enabled(changed && !chosen_cores.is_empty());
        let revert = Button::new("Revert").min_width(90.0).enabled(changed);
        let pair = apply.natural_width() + m::SPACING + revert.natural_width();
        let buttons = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .gap(px(m::SPACING))
            .pl(px(divider.min((settings_width - pair).max(0.0))))
            .mt(px(m::TIGHT))
            .child(apply.on_click(move |_, cx| {
                let cores = chosen_cores.clone();
                apply_me.update(cx, move |v, cx| {
                    v.cores = None;
                    v.act(Action::Affinity { process, cores }, cx);
                    cx.invalidate();
                });
            }))
            .child(revert.on_click(move |_, cx| {
                revert_me.update(cx, |v, cx| {
                    v.cores = None;
                    cx.invalidate();
                })
            }));
        // When memory runs out.
        let options: Vec<SharedString> = OOM.iter().map(|(v, n)| SharedString::from(format!("{} ({v})", tr(n)))).collect();
        let adj = d.oom_adjust.unwrap_or(0);
        let chosen = OOM.iter().position(|(v, _)| *v <= adj).unwrap_or(OOM.len() - 1);
        let oom_me = *me;
        let field = MenuField::new(SharedString::from(format!("inspect-oom-{}", process.pid)), options, chosen)
            .enabled(self.shared.route != crate::Route::Example)
            .label("Out of memory:")
            .divider(divider)
            .on_change(move |i, cx| {
                Inspector::act_on(&oom_me, Action::OomAdjust { process, value: OOM[*i].0 }, cx);
            });
        let score: SharedString = d.oom_score.map(|s| olo_kit::tr!("Score {} of {}", style::integer(s), style::integer(2000u32))).unwrap_or_default().into();
        let dim = style::disabled_text(&p);
        let score_width = f32::from(style::text_width(score.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let stacked = field.natural_width() + m::SPACING + score_width > settings_width;
        let score_el = canvas(move |g, b| {
            // On the field's text's baseline.
            let baseline = style::baseline_at(g, b.center().y, style::PLAIN_SIZE);
            let r = style::label_on_baseline(g, b.left(), baseline, style::Align::Left, score.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), dim);
            agent::record(g, agent::Node::label(score.clone(), r));
        })
        .w(px(score_width))
        .h(px(if stacked { m::LABEL_ROW } else { m::CONTROL_HEIGHT }));
        let mut oom = div().flex().flex_shrink_0();
        if stacked {
            oom = oom.flex_col().gap(px(m::TIGHT)).child(field.width(settings_width)).child(div().pl(px(divider)).child(score_el));
        } else {
            let room = settings_width - m::SPACING - score_width;
            oom = oom.flex_row().gap(px(m::SPACING)).child(field.width(room.min(divider + 180.0))).child(score_el);
        }
        // Its limits.
        let columns = vec![Column::new("Limit", 180.0), Column::new("Soft", 110.0).right(), Column::new("Hard", 110.0).right(), Column::new("Units", 80.0)];
        let cells: Rc<Vec<[String; 4]>> = Rc::new(d.limits.iter().map(|l| [limit_name(&l.name), limit_value(&l.soft, &l.units), limit_value(&l.hard, &l.units), limit_unit(l).into()]).collect());
        let limits = Rc::new(d.limits.clone());
        let menu_me = *me;
        let limits_list = ColumnListView::new(cx, format!("inspect-limits-{}", process.pid), &self.lists[4], columns, cells.len(), text_cells(cells)).on_context(move |&(row, at), cx| {
            let Some(l) = limits.get(row) else { return };
            let Some(res) = l.resource.clone() else { return };
            let hard: Option<u64> = l.hard.parse().ok();
            let menu = Menu::new("").item("Raise Soft Limit to Hard", "hard").enabled(l.soft != l.hard).item("Make Unlimited", "unlimited").enabled(hard.is_some());
            let (to, l) = (menu_me, l.clone());
            menu::context_menu(cx, menu, at, move |how, cx| {
                let num = |s: &str| s.parse::<u64>().ok();
                let (soft, hard) = match how {
                    "hard" => (num(&l.hard), num(&l.hard)),
                    _ => (None, None),
                };
                Inspector::act_on(&to, Action::Limit { process, resource: res.clone(), soft, hard }, cx);
            });
        });
        let cpus = div().flex().flex_row().min_h_0().child(may);
        let column = || div().flex().flex_col().min_h_0();
        let scroll = ScrollView::new(&self.cpu_scroll).border(false).auto_hide(true);
        let page = div().flex().size_full();
        // Give the limits at least a header, a row and room to scroll sideways.
        let table = column().flex_1().min_h(px(HEADER_HEIGHT + m::LIST_ROW + olo_kit::widgets::SCROLL_BAR + 4.0)).child(limits_list);
        let settings = if short && !beside {
            // At the window minimum in both directions, scroll the controls together.
            let controls = column().flex_shrink_0().child(cpus.child(div().flex_1().min_w_0().child(boxes))).child(buttons).child(oom.mt(px(m::SECTION)));
            column().flex_1().child(scroll.child(controls))
        } else {
            let cpus = cpus.child(div().flex_1().min_w_0().child(scroll.child(boxes)));
            if beside {
                // The first checkbox and the memory field share a baseline.
                let inset = (m::CONTROL_HEIGHT - m::MARK_ROW) / 2.0;
                let affinity = column().flex_1().pt(px(inset)).child(cpus.flex_1()).child(buttons);
                let limits = column().flex_1().gap(px(m::SPACING)).child(oom).child(table);
                return page.flex_row().gap(px(m::SECTION)).child(affinity).child(limits).into_any_element();
            }
            let rows = n.div_ceil(per_row) as f32;
            column().child(cpus.h(px(rows * m::MARK_ROW))).child(buttons).child(oom.mt(px(m::SECTION)))
        };
        page.flex_col().gap(px(m::SPACING)).child(settings).child(table).into_any_element()
    }
}

/// A list filling what's left of a tab.
fn list(view: ColumnListView<Inspector>) -> Element {
    div().flex_1().min_h_0().flex().flex_col().child(view).into_any_element()
}

/// Cells of plain text.
fn text_cells<const N: usize>(cells: Rc<Vec<[String; N]>>) -> impl Fn(&Inspector, &mut olo_kit::widgets::Cell, &mut Painter) + 'static {
    move |_, cell, g| {
        if let Some(row) = cells.get(cell.row) {
            cell.text(g, row[cell.column].clone());
        }
    }
}

/// A limit's name for people ("Max cpu time" is "CPU time").
fn limit_name(name: &str) -> String {
    let n = name.trim_start_matches("Max ");
    match n {
        "cpu time" => olo_kit::words::tr("CPU time").into(),
        "resident set" => olo_kit::words::tr("Resident memory").into(),
        "msgqueue size" => olo_kit::words::tr("Message queues").into(),
        "realtime priority" => olo_kit::words::tr("Real-time priority").into(),
        "realtime timeout" => olo_kit::words::tr("Real-time timeout").into(),
        _ => {
            let mut s = n.to_owned();
            if let Some(f) = s.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            of_text(&s).to_string()
        }
    }
}

fn limit_unit(limit: &crate::details::Limit) -> &str {
    let unit = limit.units.as_str();
    match unit {
        "seconds" => tr("seconds"),
        // Numeric byte limits already show the appropriate unit in each value.
        "bytes" if limit.soft.parse::<u64>().is_ok() || limit.hard.parse::<u64>().is_ok() => "",
        "bytes" => tr("bytes"),
        "processes" => tr("processes"),
        "files" => tr("files"),
        "locks" => tr("locks"),
        "signals" => tr("signals"),
        "us" => "µs",
        _ => unit,
    }
}

/// A limit in bytes as a size ("8.0 MB"); other counts grouped in the window language.
fn limit_value(v: &str, units: &str) -> String {
    match (units, v.parse::<u64>()) {
        _ if v == "unlimited" => tr("unlimited").into(),
        ("bytes", Ok(n)) => format_size(n),
        (_, Ok(n)) => style::integer(n),
        _ => v.to_owned(),
    }
}

/// An empty tab whose contents need full access, with the way to get it.
fn needs_access(me: &Me, access: Access, text: &'static str) -> Element {
    let text = match access {
        Access::Asking => "Asking for full access…",
        _ => text,
    };
    let mut empty = EmptyState::new(text).icon("authentication");
    if access == Access::Mine && crate::helper::way() != crate::helper::Way::Off {
        let me = *me;
        empty = empty.action("Get Full Access…", move |_, cx| Inspector::run(&me, "full-access", cx));
    }
    div().size_full().child(empty).into_any_element()
}

/// What the supervisor has on `process`: each finding with how sure it is,
/// what it means and the evidence; whether it lowered it, and why; or,
/// unless it is `gone`, that it favours it (the active window's app).
fn supervised(me: &Me, st: &olo_protocol::performance::SupervisorState, process: Id, gone: bool) -> Element {
    if !st.running {
        let me = *me;
        return div()
            .size_full()
            .child(
                EmptyState::new("The supervisor is off")
                    .detail("Turned on in Performance preferences (or Deskbar’s gauge), it lowers background work and watches for stuck processes, leaks and memory hogs.")
                    .action("Performance Preferences…", move |_, cx| Inspector::run(&me, "supervisor-preferences", cx)),
            )
            .into_any_element();
    }
    let findings: Vec<&olo_protocol::performance::Finding> = st.findings.iter().filter(|f| f.pid == process.pid && f.start.is_none_or(|start| process.start == Some(start))).collect();
    let lowered = st.lowered.iter().find(|l| Id::new(l.pid, l.start) == process);
    let favoured = !gone && st.favoured.as_ref().is_some_and(|(p, _)| *p == process.pid);
    if findings.is_empty() && lowered.is_none() && !favoured {
        return div().size_full().child(EmptyState::new("Nothing found").detail("The supervisor hasn’t found anything wrong with this process, and hasn’t changed its priority.")).into_any_element();
    }
    let p = theme::palette();
    let (text, dim) = (c(p.panel_text), style::disabled_text(&p));
    // Each paragraph wrapped to the tab, one under the other.
    let para = |s: String, color: Hsla| StringView::new(s).wrap(true).color(color);
    let heading = |s: String| StringView::new(s).wrap(true).bold(true).color(text);
    let gap = || div().h(px(m::SPACING * 1.5)).flex_shrink_0();
    let mut out = div().flex().flex_col().size_full();
    for f in &findings {
        let urgent = if f.urgent { format!(", {}", tr("Urgent")) } else { String::new() };
        out = out.child(heading(format!("{} ({}{urgent})", tr(f.kind.title()), olo_kit::tr!("{}% sure", style::fixed(f64::from(f.confidence * 100.0), 0))))).child(para(f.summary.clone(), text));
        for e in &f.evidence {
            out = out.child(para(format!("•  {e}"), dim));
        }
        out = out.child(gap());
    }
    if let Some(l) = lowered.filter(|l| l.is_lowered()) {
        out = out
            .child(heading(tr("Lowered").into()))
            .child(para(
                olo_kit::tr!(
                    "As {}: nice {} → {}, {} scheduling, {} I/O priority{}, so the active window’s app and Olo stay quick.",
                    sections::why(l),
                    l.nice_before,
                    l.nice,
                    l.policy,
                    l.io,
                    l.unit.as_ref().map(|u| format!(", {}", olo_kit::tr!("and {} as a whole idle", u))).unwrap_or_default()
                ),
                text,
            ))
            .child(gap());
    }
    if let Some(limit) = lowered.and_then(|l| l.cores.as_ref()) {
        out = out.child(heading(tr("Core limit").into())).child(para(olo_kit::tr!("As background work, it runs only on {}.", sections::cpus_text(&limit.to)), text)).child(gap());
    }
    if favoured {
        out = out.child(heading(tr("Favored").into())).child(para(olo_kit::words::tr("It has the active window: never lowered while it does.").into(), text)).child(gap());
    }
    let mut buttons = div().flex().flex_row().flex_wrap().gap(px(m::SPACING));
    if let Some(f) = findings.first() {
        let (to, name) = (*me, f.name.clone());
        buttons = buttons.child(Button::new("Ignore This Process").on_click(move |_, cx| Inspector::run(&to, &format!("supervisor-ignore:{name}"), cx)));
    }
    let to = *me;
    buttons = buttons.child(Button::new("Performance Preferences…").on_click(move |_, cx| Inspector::run(&to, "supervisor-preferences", cx)));
    out.child(buttons).into_any_element()
}

impl View for Inspector {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Shared(shared) => self.shared = *shared,
            Msg::Seen(seen) => self.saw(*seen),
            Msg::Details(d) => self.take(d.map(|d| *d)),
            Msg::Tab(tab) => self.tab = tab.min(TABS.len() - 1),
            Msg::Alert(message) => crate::alert(&message, cx),
            Msg::Said(said) => said.show(cx),
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.shared.route != crate::Route::Standalone && !self.shared.route.inspector_command(command, &self.current_menus()) {
            return false;
        }
        self.run_command(command, cx);
        true
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.shared.route.send(crate::Msg::InspectorClosed(self.process));
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let me = cx.view_ref();
        let p = theme::palette();
        let process = self.process;
        let pid = process.pid;
        if self.shared.route == crate::Route::Example {
            cx.set_window_title(crate::example::inspector_title(&self.name));
        }
        let proc = self.seen.proc.clone();
        let bar = MenuBar::of(self, cx, |v, _| v.current_menus());
        let height = f32::from(cx.viewport_size().height);
        let show_head = height >= 480.0;
        let gone = self.gone();

        // The head: its name and how it is doing.
        let name: SharedString = self.name.clone().into();
        let sub: SharedString = match &proc {
            Some(pr) => olo_kit::tr!("Process {} · {} · {}", pr.pid, pr.user, olo_kit::words::tr(state_name(pr.state))),
            None if gone => olo_kit::tr!("Process {} has quit", pid),
            None => olo_kit::tr!("Process {}", pid),
        }
        .into();
        let figs: Option<SharedString> = proc.as_ref().map(|pr| {
            let memory = if pr.is_kernel_thread() { olo_kit::words::tr("a kernel thread").to_owned() } else { format_size(pr.memory) };
            format!("{} CPU · {memory}", style::percent(pr.cpu, 1)).into()
        });
        let words = canvas(move |g, b| {
            let p = theme::palette();
            let (text, dim) = (c(p.panel_text), style::disabled_text(&p));
            let plain = style::ui_font(FontWeight::NORMAL);
            let n = style::label_fit(g, b.left(), b.top() + px(12.0), style::Align::Left, name.clone(), dashboard::FIGURE_SIZE, style::ui_font(FontWeight::BOLD), text, b.size.width);
            agent::record(g, agent::Node { role: "Heading", name: Some(name.clone()), bounds: n, enabled: true, ..Default::default() });
            let s = style::label_fit(g, b.left(), b.top() + px(34.0), style::Align::Left, sub.clone(), style::PLAIN_SIZE, plain.clone(), dim, b.size.width);
            agent::record(g, agent::Node::label(sub.clone(), s));
            if let Some(f) = &figs {
                let r = style::label_fit(g, b.left(), b.top() + px(52.0), style::Align::Left, f.clone(), style::SMALL_SIZE, plain, text, b.size.width);
                agent::record(g, agent::Node::label(f.clone(), r));
            }
        })
        .flex_1()
        .min_w_0()
        .h_full();
        let mut head = div().flex().flex_row().gap(px(m::SPACING)).h(px(HEAD)).flex_shrink_0().child(words);
        let graph = if !show_head || self.history.len() < 2 {
            div().into_any_element()
        } else {
            let top = self.history.iter().map(|(_, v)| *v).fold(100.0, f64::max);
            let series = vec![Series::new("CPU", c(p.hue(Hue::Blue)), self.history.clone()).fill(true)];
            Graph::live(SharedString::from(format!("inspect-{pid}")), series, self.shared.graph_clock(self.last))
                .span(self.shared.settings.span as f64)
                .max(nice_ceiling(top))
                .unit(|v| style::percent(v, 1))
                .smooth(self.shared.settings.smooth)
                .into_any_element()
        };
        head = head.child(div().flex_1().min_w_0().h_full().child(graph));

        // Use the section menu in short tiles too, to save the tab panel's insets.
        let width = f32::from(cx.viewport_size().width) - 2.0 * m::WINDOW_INSET;
        let short = height < SHORT;
        let names = TABS.iter().copied().map(SharedString::from).collect::<Vec<_>>();
        let tabs = TabView::new(format!("inspect-tabs-{pid}"), names.clone(), self.tab);
        let show_tabs = !short && tabs.whole_width() <= width;
        let page_width = if show_tabs { width - 2.0 * m::WINDOW_INSET } else { width };
        let content = if self.tab == SUPERVISOR_TAB {
            supervised(&me, &self.shared.supervisor, process, gone)
        } else {
            match &self.details {
                None => div().size_full().child(EmptyState::new("Reading…")).into_any_element(),
                Some(Err(e)) => {
                    // An older helper could report a quit for an unreadable status file.
                    let text = if proc.is_some() && e == tr("The process has quit.") { tr("Reading…").to_owned() } else { e.clone() };
                    div().size_full().child(EmptyState::new(text)).into_any_element()
                }
                Some(Ok(d)) => {
                    let d = d.clone();
                    match self.tab {
                        0 => self.general(&me, &d, proc.as_ref(), page_width),
                        2 => self.files(&me, &d, cx),
                        3 => self.memory(&me, &d, page_width, cx),
                        4 => self.environment(&me, &d, cx),
                        5 => self.resources(&me, &d, page_width, cx),
                        _ => self.threads(&d, cx),
                    }
                }
            }
        };
        let select = cx.listener(|v: &mut Inspector, i: &usize, cx| v.message(Msg::Tab(*i), cx));
        let page = if show_tabs {
            tabs.on_select(select).child(content).into_any_element()
        } else {
            let chooser = MenuField::new(format!("inspect-section-{pid}"), names, self.tab).name("Section").on_change(select);
            div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(m::SPACING))
                .child(div().flex().flex_shrink_0().child(chooser))
                .child(div().flex_1().min_h_0().flex().flex_col().child(content))
                .into_any_element()
        };

        // What can be done to it.
        let alive = proc.is_some() && self.shared.route != crate::Route::Example;
        let bw = 96.0;
        let (signal_me, quit_me, force_me) = (me, me, me);
        // The Process menu keeps these actions when the buttons do not fit.
        let signal = Button::new("Send Signal…").min_width(120.0).enabled(alive);
        let quit = Button::new("Quit").min_width(bw).enabled(alive);
        let force = Button::new("Force Quit…").min_width(bw).enabled(alive);
        let foot_width = signal.natural_width() + quit.natural_width() + force.natural_width() + 3.0 * m::SPACING;
        let foot = div()
            .flex()
            .flex_row()
            .gap(px(m::SPACING))
            .h(px(m::CONTROL_HEIGHT))
            .flex_shrink_0()
            .child(signal.on_click(move |_, cx| {
                let (to, b) = (signal_me, cx.listener_bounds());
                menu::popup(cx, signal_menu(&[process]), b, Corner::BottomLeft, move |cmd, cx| Inspector::run(&to, cmd, cx));
            }))
            .child(div().flex_1())
            .child(quit.on_click(move |_, cx| Inspector::run(&quit_me, "quit-process", cx)))
            .child(force.on_click(move |_, cx| Inspector::run(&force_me, "force-quit-process", cx)));
        div().size_full().flex().flex_col().bg(c(p.panel_background)).child(bar).child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(m::SPACING))
                .p(px(m::WINDOW_INSET))
                .children(show_head.then_some(head))
                .child(div().flex_1().min_h_0().child(page))
                .children((!short && width >= foot_width).then_some(foot)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{WindowOptions, lint};
    use std::sync::mpsc;

    fn inspector(cx: &mut Cx<Inspector>) -> Inspector {
        let shared = Shared {
            route: crate::Route::Standalone,
            settings: Default::default(),
            access: Access::Full,
            sections: crate::sections_for(false, false),
            background: Default::default(),
            supervisor: Default::default(),
            clock: Instant::now(),
        };
        let row = crate::background_tests::process(42, 1, "example", "/bin/example", &[]);
        let id = row.id();
        Inspector::new(id, row.name.clone(), 0, shared, Some(Seen::of(&[row], &System::default(), id)), cx)
    }

    #[test]
    fn inspector_shows_the_cpu_and_mapping_headers_in_german() {
        crate::test_language::in_language("de", || {
            let _lint = lint::Lint::new();
            let mut missing = Vec::new();
            for (tab, header) in [(1, "% CPU"), (3, "Zuordnungen")] {
                let window = olo_kit::open_window(WindowOptions::new("Example", 950., 620.), move |cx| {
                    let mut v = inspector(cx);
                    v.tab = tab;
                    v.take(Ok(Details { threads: vec![crate::details::Thread::default()], regions: Some(vec![crate::details::Region::default()]), ..Default::default() }));
                    v
                });
                let words = lint::drawn(&window, olo_kit::review::drawn_text);
                window.close();
                if !words.iter().any(|t| t.label == header) {
                    missing.push(header);
                }
            }
            assert!(missing.is_empty(), "{missing:?}");
        });
    }

    #[test]
    fn a_thread_number_used_again_starts_at_zero_cpu() {
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Example", 950.0, 620.0), inspector);
        let (send, recv) = mpsc::channel();
        window.update(move |v, cx| {
            let rates = [(10, 100), (11, 115), (11, 130), (0, 145), (0, 160)].map(|(start, ticks)| {
                let mut thread = crate::details::Thread { tid: 48, start, ticks, ..Default::default() };
                if start == 0 {
                    // A helper from before the upgrade didn't send the thread's start.
                    let mut data = serde_json::to_value(thread).unwrap();
                    data.as_object_mut().unwrap().remove("start");
                    thread = serde_json::from_value(data).unwrap();
                }
                let details = Details { pid: 42, threads: vec![thread], ..Default::default() };
                v.message(Msg::Details(Ok(Box::new(details))), cx);
                v.thread_cpu.get(&48).copied().unwrap_or_default()
            });
            send.send(rates).unwrap();
        });
        let rates = recv.recv_timeout(lint::HANG_GUARD).unwrap();
        window.close();
        assert_eq!(rates[..2], [0.0, 0.0]);
        assert!(rates[2] > 0.0);
        assert_eq!(rates[3..], [0.0, 0.0]);
    }

    #[test]
    fn an_unreadable_status_before_the_first_sample_is_not_an_exit() {
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Example", 950.0, 620.0), |cx| {
            let mut v = inspector(cx);
            v.seen = Seen::default();
            v
        });
        let controls = || {
            lint::drawn(&window, |cx| {
                let tree = agent::tree(cx);
                let button = tree.nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr("Quit"))).unwrap();
                assert!(menu::open_menu_by_key(cx, tr("Process")));
                let menus = menu::open_menus(cx);
                let item = menus.iter().find_map(|m| m.find_action("quit-process")).unwrap();
                menu::put_away(cx);
                (button.enabled, item.enabled, tree.nodes)
            })
        };
        let (button, item, _) = controls();
        window.update(|v, cx| v.message(Msg::Details(Err("Permission denied".into())), cx));
        let (after, menu, nodes) = controls();
        window.close();
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Permission denied")));
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some(&olo_kit::tr!("Process {} has quit", 42))));
        assert_eq!((button, after), (item, menu));
    }

    #[test]
    fn quit_stays_in_the_inspector_and_its_number_never_means_another_process() {
        if lint::own_program("inspector::tests::quit_stays_in_the_inspector_and_its_number_never_means_another_process").is_some() {
            return;
        }
        let (send, received) = mpsc::channel();
        let (opened, window) = mpsc::channel();
        let _ended = lint::program_that_ends(move |app| {
            olo_kit::message_handler(app, move |msg, _| {
                if let Ok(msg) = msg.downcast::<crate::Msg>() {
                    let _ = send.send(*msg);
                }
            });
            opened.send(olo_kit::open_window(WindowOptions::new("Example", 950.0, 620.0), inspector)).unwrap();
        });
        let window = window.recv_timeout(lint::HANG_GUARD).unwrap();
        // An older helper can report an unreadable status as a quit.
        window.update(|v, cx| v.message(Msg::Details(Err(tr("The process has quit.").into())), cx));
        let nodes = lint::drawn(&window, |cx| agent::tree(cx).nodes);
        let quit = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr("Quit"))).unwrap();
        assert!(quit.enabled);
        let at = olo_kit::point(px(quit.x + quit.width / 2.0), px(quit.y + quit.height / 2.0));
        lint::drawn(&window, move |cx| cx.headless_click(at));
        let next = || received.recv_timeout(lint::HANG_GUARD).unwrap();
        let clicked = next();
        window.update(|v, cx| {
            v.command("select:42", cx);
            v.command("inspect:42,40", cx);
            v.message(Msg::Seen(Box::new(Seen { listed: true, ..Default::default() })), cx);
            v.command("select:42", cx);
            v.command("inspect:42,40", cx);
            v.command("section:cpu", cx);
        });
        let mut commands = Vec::new();
        while let crate::Msg::Command(cmd) = next() {
            commands.push(cmd);
            if commands.last().unwrap() == "section:cpu" {
                break;
            }
        }
        window.close();
        assert_eq!(commands, ["select:42@7", "inspect:42@7,40", "section:cpu"]);
        assert!(matches!(clicked, crate::Msg::Act(actions) if actions == [Action::Signal { process: Id::new(42, 7), signal: libc::SIGTERM }]));
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some(tr("The process has quit."))));
    }
}
