//! Performance: the supervisor that keeps the desktop responsive
//! (olo-supervisor; off by default), what it may do, and every number its
//! judgements go by. The settings live in their own file
//! (`performance.json`), which the supervisor follows, and Deskbar and
//! Activity Monitor change too (`File`: read and written by one thread,
//! a change at a time, so that what they change stays).
//!
//! And the scheduler the computer runs under, where its kernel can load
//! one (sched_ext): the kernel's own or LAVD (`scx_lavd`),
//! with what is scheduling now as the kernel says it. That isn't a
//! setting of the person's but the computer's: choosing one has Olo
//! Doctor set it (`olo-doctor --scheduler`, as root through polkit), and
//! what's shown is read from the system (`olo_system::scheduler`).
//!
//! And the kernel's settings Olo suggests, with Olo's own pieces in the
//! kernel (the Kernel tab; `olo_system::kernel_tuning`): each with a
//! switch, what it does, and its figures as they are, read every two
//! seconds while the tab is shown and not at all otherwise. They're the
//! computer's too: a switch has Olo Doctor set it (`olo-doctor --kernel`).
//!
//! Beside it, the kept core (`Settings::keep_core`, app_server's, and the
//! system's services kept off it too, Olo Doctor's as root:
//! `olo-doctor --keep-core`), and the pointer on a thread of its own:
//! app_server's settings (`Settings::input_thread`), through the form
//! like any other.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::Duration,
};

use olo_kit::{
    Child, Cx, ParentElement as _, SharedString, Styled as _, WindowCx, div, metrics as m, px, style,
    widgets::{Button, CheckBox, MenuField, RadioButton, Slider, StringView, TabView, TextControl, TextField, TextFieldEvent, open_alert},
};
use olo_protocol::performance::{PerformanceSettings, Thresholds};
use olo_sync::Mutex;
use olo_system::{
    cores::{self, Cores, Kind, SystemConf},
    kernel_tuning::{self as tuning, Setting},
    scheduler::{self, Choice},
};

use crate::{
    Msg, PanelView,
    form::{SETTING_GAP, Ui},
    panel,
};

/// The scheduler as last read, and a change of it under way.
#[derive(Clone, Default)]
struct Scheduler {
    /// None until read; Some(None): this kernel can't load one (nothing
    /// is shown).
    state: Option<Option<scheduler::State>>,
    /// The one being put in force (the administrator's password asked,
    /// the steps run): shown as chosen meanwhile.
    applying: Option<Choice>,
    /// How the last change went, until the next.
    said: Option<Result<String, String>>,
    /// The online processors and the core reserved for the window server.
    online: Option<Arc<[usize]>>,
    kept: Option<Vec<usize>>,
    /// The system service settings. No action until the first read.
    services: Option<Arc<SystemConf>>,
    /// The cores programs may use, without the kept core and with it.
    /// None until read.
    cores: Option<Arc<[Cores; 2]>>,
    /// The system's part being changed (Olo Doctor, a password asked),
    /// and how it went.
    keeping: bool,
    keep_said: Option<Result<String, String>>,
}

/// The kernel's settings as last read, and a switch of one under way.
#[derive(Clone, Default)]
struct Kernel {
    /// None until read.
    state: Option<tuning::State>,
    /// The one being switched, and to what (the administrator's password
    /// asked, the steps run): shown so meanwhile.
    applying: Option<(Setting, bool)>,
    /// How the last switch went, until the next.
    said: Option<Result<String, String>>,
}

/// The Kernel tab's reader: a thread that reads the settings and their
/// figures every two seconds while the tab is shown (the connections on
/// BBRv3 every fifth time: listing them is the kernel's walk of its
/// whole table), and sleeps until it's shown otherwise; it ends with the
/// panel.
struct KernelWatch {
    shared: Arc<Mutex<Kernel>>,
    /// The tab is shown; the panel has closed.
    shown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    thread: Option<std::thread::Thread>,
}

impl KernelWatch {
    fn new() -> KernelWatch {
        let (shared, shown, closed): (Arc<Mutex<Kernel>>, _, _) = (Default::default(), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        // Tests (the layout lint): a computer with everything on, and
        // the longest of what each says.
        if cfg!(test) {
            shared.lock().unwrap().state = Some(made_up_kernel());
            return KernelWatch { shared, shown, closed, thread: None };
        }
        let (out, proxy, is_shown, is_closed) = (shared.clone(), olo_kit::proxy(), shown.clone(), closed.clone());
        let thread = std::thread::Builder::new()
            .name("kernel-settings".into())
            .spawn(move || {
                let places = tuning::Places::here();
                let (mut last, mut looks): (Option<tuning::State>, u32) = (None, 0);
                while !is_closed.load(Ordering::Relaxed) {
                    if !is_shown.load(Ordering::Relaxed) {
                        // (Shown again: everything afresh.)
                        looks = 0;
                        std::thread::park();
                        continue;
                    }
                    let now = match &last {
                        Some(before) if looks % 5 != 0 => tuning::look_again(&places, before),
                        _ => tuning::look(&places),
                    };
                    looks += 1;
                    last = Some(now.clone());
                    {
                        let mut k = out.lock().unwrap();
                        if k.state.as_ref() != Some(&now) {
                            k.state = Some(now);
                            proxy.send(Msg::Redraw);
                        }
                    }
                    std::thread::park_timeout(Duration::from_secs(2));
                }
            })
            .expect("thread");
        KernelWatch { shared, shown, closed, thread: Some(thread.thread().clone()) }
    }

    /// The tab came to be shown, or stopped being.
    fn show(&self, on: bool) {
        if self.shown.swap(on, Ordering::Relaxed) != on
            && on
            && let Some(t) = &self.thread
        {
            t.unpark();
        }
    }
}

impl Drop for KernelWatch {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        if let Some(t) = &self.thread {
            t.unpark();
        }
    }
}

/// A computer with every setting on, for the layout lint.
#[cfg(test)]
fn made_up_kernel() -> tuning::State {
    tuning::State {
        preemption: Some(tuning::Preemption { built: "lazy".into(), started: Some("full".into()), kept: Some("full".into()), switched: None, live: true, lost: false }),
        turns: Some(tuning::Turns { built_ns: 2_800_000, switched_ns: Some(tuning::SHORT_TURN_NS), kept: true, live: true }),
        slow_disks: tuning::SlowDisks {
            can: true,
            kept: true,
            disks: vec![tuning::SlowDisk { name: "sdb".into(), model: "Kingston DataTraveler 3.0".into(), limit: Some(tuning::SLOW_DISK_BYTES) }],
            may_wait: 15_355_826_176,
            waiting: 30_195_712,
        },
        dirty_writeback: Some(tuning::DirtyWriteback {
            ram_bytes: 66_827_145_216,
            bg_bytes: tuning::DIRTY_BACKGROUND_BYTES,
            dirty_bytes: tuning::DIRTY_BYTES,
            bg_ratio: 0,
            dirty_ratio: 0,
            bg_now_bytes: tuning::DIRTY_BACKGROUND_BYTES,
            limit_now_bytes: tuning::DIRTY_BYTES,
            waiting_bytes: 30_195_712,
            kept: true,
        }),
        nvme_scheduler: Some(tuning::NvmeScheduler {
            kept: true,
            disks: vec![tuning::NvmeDisk { name: "nvme0n1".into(), model: "SKHynix HFS002TFM9X179N".into(), scheduler: "kyber".into(), has_kyber: true }],
        }),
        bbr3: Some(tuning::Bbr3 {
            control: "bbr3".into(),
            loaded: true,
            kept: true,
            said: Some("bbr3".into()),
            on_it: Some(tuning::OnIt { connections: 137, of: 152, round_trip_ms: Some(118.4), sent: 386_748_267, sent_again: 35_939 }),
            series: "7.9".into(),
            checked: false,
        }),
        graphics_memory: Some(tuning::GraphicsMemory { patched: true, kept: true, said: None }),
        graphics_pages: Some(tuning::GraphicsPages {
            loaded: true,
            offered: true,
            in_force: true,
            kept: true,
            checked: true,
            changed: Some(20_481),
            said: Some("in force".into()),
            kernel: "7.3.4-300.fc45.x86_64".into(),
        }),
    }
}

#[cfg(not(test))]
fn made_up_kernel() -> tuning::State {
    tuning::State::default()
}

/// One change to the settings.
type Edit = Arc<dyn Fn(&mut PerformanceSettings) + Send + Sync>;

/// What the thread that has the settings' file is asked.
enum Job {
    Read,
    /// The change, by its number. (The app runs on until it is saved,
    /// also when its last window closes.)
    Change(u64, Edit, olo_kit::ExpectedWindow),
}

/// What it says.
struct News {
    /// The changes up to this one have had their turn.
    done: u64,
    /// The settings in the file. None: it is there and can't be read.
    now: Option<PerformanceSettings>,
    /// Whether the changes it made were saved; None where it made none.
    saved: Option<bool>,
}

/// What went wrong with the file last.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trouble {
    Unreadable,
    Unsaved,
}

/// The settings' file, read and changed by a thread of its own, one thing
/// after another.
struct File {
    /// The settings as the panel shows them: the file's, with the changes
    /// made here that aren't in it yet. None until it has been read, and
    /// while it can't be.
    settings: Option<PerformanceSettings>,
    unsaved: VecDeque<(u64, Edit)>,
    changes: u64,
    trouble: Option<Trouble>,
    jobs: Sender<Job>,
    news: Receiver<News>,
    _watch: Option<olo_kit::watch::Watch>,
}

impl File {
    /// The file at `path`, followed as others change it; `redraw` when there
    /// is news of it.
    fn open(path: PathBuf, redraw: impl Fn() + Send + 'static) -> File {
        let (jobs, todo) = channel();
        let (tell, news) = channel();
        // (Watched before the first read, so that no change is missed.)
        let changed = jobs.clone();
        let watch = olo_kit::watch::watch([path.clone()], move |_| drop(changed.send(Job::Read)));
        std::thread::Builder::new()
            .name("performance-settings".into())
            .spawn(move || {
                while let Ok(first) = todo.recv() {
                    // (A slider dragged asks for many: all there are, at once.)
                    let changes: Vec<_> =
                        std::iter::once(first).chain(todo.try_iter()).filter_map(|job| if let Job::Change(n, edit, running) = job { Some((n, edit, running)) } else { None }).collect();
                    let read = || PerformanceSettings::read_from(&path).inspect_err(|e| tracing::warn!("{}: {e}", path.display())).ok();
                    let said = match changes.last() {
                        None => News { done: 0, now: read(), saved: None },
                        Some(&(done, ..)) => match PerformanceSettings::change_in(&path, |s| changes.iter().for_each(|(_, edit, _)| edit(s))) {
                            Ok(now) => News { done, now: Some(now), saved: Some(true) },
                            Err(e) => {
                                tracing::warn!("{}: a change wasn't saved: {e}", path.display());
                                News { done, now: read(), saved: Some(false) }
                            }
                        },
                    };
                    let _ = tell.send(said);
                    redraw();
                }
            })
            .expect("thread");
        let _ = jobs.send(Job::Read);
        File { settings: None, unsaved: VecDeque::new(), changes: 0, trouble: None, jobs, news, _watch: watch }
    }

    /// No file: `settings`, and changes that go nowhere (the layout lint).
    fn of(settings: PerformanceSettings) -> File {
        File { settings: Some(settings), unsaved: VecDeque::new(), changes: 0, trouble: None, jobs: channel().0, news: channel().1, _watch: None }
    }

    fn change(&mut self, edit: Edit) {
        let Some(s) = self.settings.as_mut() else { return };
        let before = s.clone();
        edit(s);
        if *s == before {
            return;
        }
        self.changes += 1;
        if self.jobs.send(Job::Change(self.changes, edit.clone(), olo_kit::expect_window())).is_ok() {
            self.unsaved.push_back((self.changes, edit));
        }
    }

    /// What the thread has said since.
    fn follow(&mut self) {
        while let Ok(News { done, now, saved }) = self.news.try_recv() {
            self.unsaved.retain(|(n, _)| *n > done);
            self.trouble = match (&now, saved) {
                (None, _) => Some(Trouble::Unreadable),
                (_, Some(false)) => Some(Trouble::Unsaved),
                (_, None) if self.trouble == Some(Trouble::Unsaved) => Some(Trouble::Unsaved),
                _ => None,
            };
            self.settings = now.map(|mut now| {
                self.unsaved.iter().for_each(|(_, edit)| edit(&mut now));
                now
            });
        }
    }
}

/// `names` as the Background list's field shows them: a comma after each,
/// and one that has a comma, a quote or a space at an end in quotes, the
/// quotes in it twice (as a table's cell is written: `"build,all.py"`).
fn list_text(names: &[String]) -> String {
    let shown = |name: &String| if name.contains([',', '"']) || name.trim() != name { format!("\"{}\"", name.replace('"', "\"\"")) } else { name.clone() };
    names.iter().map(shown).collect::<Vec<_>>().join(", ")
}

/// The names in such a text. (A quote with no other to close it is a
/// letter like any other.)
fn names_in(text: &str) -> Vec<String> {
    /// The name in quotes `text` begins with, and what comes after it.
    fn quoted(text: &str) -> Option<(String, &str)> {
        let mut rest = text.strip_prefix('"')?;
        let mut name = String::new();
        loop {
            let (part, after) = rest.split_once('"')?;
            name.push_str(part);
            if let Some(more) = after.strip_prefix('"') {
                name.push('"');
                rest = more;
                continue;
            }
            // (Quotes round a whole name, or else letters.)
            let after = after.trim_start();
            return match after.strip_prefix(',') {
                Some(after) => Some((name, after)),
                None => after.is_empty().then_some((name, "")),
            };
        }
    }
    let (mut names, mut rest) = (Vec::new(), text);
    while !rest.is_empty() {
        let (name, after) = quoted(rest.trim_start()).unwrap_or_else(|| {
            let (name, after) = rest.split_once(',').unwrap_or((rest, ""));
            (name.trim().to_owned(), after)
        });
        if !name.is_empty() {
            names.push(name);
        }
        rest = after;
    }
    names
}

/// The Background list while it is edited: as it was when its field
/// opened, and the field's text.
struct ListEdit {
    before: Vec<String>,
    text: String,
}

impl ListEdit {
    /// The names added and the names removed, and nothing else: another
    /// program may have changed the list meanwhile. None where the names
    /// are the same.
    fn edit(&self) -> Option<Edit> {
        let now = names_in(&self.text);
        let less = |a: &[String], b: &[String]| a.iter().filter(|n| !b.contains(n)).cloned().collect::<Vec<_>>();
        let (added, removed) = (less(&now, &self.before), less(&self.before, &now));
        (!added.is_empty() || !removed.is_empty()).then(|| {
            Arc::new(move |s: &mut PerformanceSettings| {
                s.background.retain(|n| !removed.contains(n));
                for name in &added {
                    if !s.background.contains(name) {
                        s.background.push(name.clone());
                    }
                }
            }) as Edit
        })
    }
}

pub struct State {
    file: File,
    scheduler: Arc<Mutex<Scheduler>>,
    kernel: KernelWatch,
    /// The background programs (comma separated), and the list being
    /// edited there: saved once the field closes, by its button, Return,
    /// or with the panel. (Not as it is typed: "go" on the way to
    /// "google" is a program too.)
    background: Child<TextField>,
    list: Option<ListEdit>,
    /// The tab shown (`TABS`).
    tab: usize,
    condition: usize,
    editing: bool,
    ignored: Option<String>,
}

impl Drop for State {
    fn drop(&mut self) {
        self.close_list();
    }
}

pub const WIDTH: f32 = 560.0;
pub const CONDITIONS: [&str; 4] = ["Stuck in a loop", "Leaking memory", "Using too much memory", "Leaving zombies"];

impl State {
    pub fn hide(&mut self) {
        self.kernel.show(false);
        self.close_list();
    }

    /// The list's field closed: what was changed in it is saved.
    fn close_list(&mut self) {
        self.editing = false;
        if let Some(edit) = self.list.take().and_then(|list| list.edit()) {
            self.file.change(edit);
        }
    }

    pub fn tab_name(&self) -> &'static str {
        TABS[self.tab]
    }

    pub fn reveal(&mut self, group: Option<&str>, name: Option<&str>) {
        if self.tab == 0 && name == Some("Background") {
            self.editing = true;
        }
        if let Some(i) = CONDITIONS.iter().position(|name| Some(*name) == group) {
            self.condition = i;
        }
    }

    pub fn new(cx: &mut Cx<PanelView>) -> State {
        // Tests (the layout lint): the defaults, not this account's file.
        let file = if cfg!(test) {
            File::of(PerformanceSettings::default())
        } else {
            let proxy = olo_kit::proxy();
            File::open(PerformanceSettings::path(), move || proxy.send(Msg::Redraw))
        };
        let background = olo_kit::widgets::text_field(cx, |f| f.name("Background").hint("Program names, comma separated").may_shorten());
        cx.subscribe(&background, |v, e: &TextFieldEvent, cx| {
            let panel::State::Performance(st) = &mut v.state else { return };
            match e {
                TextFieldEvent::Changed => {
                    let text = st.background.read(cx).text().to_owned();
                    if let Some(list) = &mut st.list {
                        list.text = text;
                    }
                }
                TextFieldEvent::Entered => st.close_list(),
                TextFieldEvent::Typed(_) => {}
            }
            cx.notify();
        });
        // The scheduler: read as the panel opens and again every few
        // seconds while it's open (the kernel can put one out at any
        // time). Tests: LAVD chosen and scheduling.
        let scheduler: Arc<Mutex<Scheduler>> = Default::default();
        if cfg!(test) {
            let mut s = scheduler.lock().unwrap();
            s.state = Some(Some(scheduler::State { chosen: Choice::Lavd, installed: true, loaded: Some("lavd_1.1.4_x86_64_unknown_linux_gnu".into()) }));
            // (The ThinkPad's, its services not yet kept off: the longest
            // the box gets.)
            s.online = Some((0..16).collect());
            s.kept = Some(vec![2]);
            s.services = Some(Arc::new(SystemConf::Missing));
            s.cores = Some(Arc::new([thinkpads_cores(&[]), thinkpads_cores(&[2])]));
        } else {
            let (out, proxy) = (Arc::downgrade(&scheduler), olo_kit::proxy());
            std::thread::Builder::new()
                .name("scheduler".into())
                .spawn(move || {
                    let places = scheduler::Places::here();
                    // Ends once the panel (the only strong reference) has closed.
                    while let Some(shared) = out.upgrade() {
                        // The cores, first of all (the Supervisor tab is
                        // drawn with them), and again when one of them goes
                        // offline or comes back.
                        if look_at_cores(&shared, cores::online()) {
                            proxy.send(Msg::Redraw);
                        }
                        let now = scheduler::look(&places);
                        let previous = shared.lock().unwrap().services.clone();
                        let services = cores::system_conf_state(Path::new(cores::SYSTEM_CONF));
                        {
                            let mut s = shared.lock().unwrap();
                            // Doctor may have completed a newer read during this one.
                            let changed = !s.keeping && s.services == previous && s.services.as_deref() != Some(&services);
                            if changed {
                                s.services = Some(Arc::new(services));
                                s.keep_said = None;
                            }
                            if changed || s.state.as_ref() != Some(&now) {
                                s.state = Some(now);
                                proxy.send(Msg::Redraw);
                            }
                        }
                        drop(shared);
                        std::thread::sleep(Duration::from_secs(5));
                    }
                })
                .expect("thread");
        }
        State { file, scheduler, kernel: KernelWatch::new(), background, list: None, tab: 0, condition: 0, editing: false, ignored: None }
    }
}

/// Refresh the cores when the set of online processors changes. The
/// first read counts even when the kernel supplies an empty list.
fn look_at_cores(shared: &Mutex<Scheduler>, online: Vec<usize>) -> bool {
    if shared.lock().unwrap().online.as_deref() == Some(online.as_slice()) {
        return false;
    }
    let kept = cores::kept();
    let cores = [Cores::now(&[]), Cores::now(kept.as_deref().unwrap_or_default())];
    let mut s = shared.lock().unwrap();
    (s.online, s.kept, s.cores) = (Some(online.into()), kept, Some(Arc::new(cores)));
    true
}

/// Ben's ThinkPad's cores (the layout lint: the most the tab can hold).
fn thinkpads_cores(kept: &[usize]) -> Cores {
    let cores = |cpus: std::ops::Range<usize>| cpus.rev().filter(|c| !kept.contains(c)).map(|c| vec![c]).collect();
    Cores { performance: cores(0..4), efficiency: cores(4..16), same: Vec::new() }
}

/// The panel on a computer with one kind of core (the settings' index).
#[cfg(test)]
pub fn one_kind_of_core(v: &mut PanelView) {
    let same = Cores { same: (0..8).map(|c| vec![c]).collect(), ..Default::default() };
    state_of(v).unwrap().scheduler.lock().unwrap().cores = Some(Arc::new([same.clone(), same]));
}

/// Performance's tabs.
pub const TABS: [&str; 5] = ["Supervisor", "Watchdog", "Scheduler", "Kernel", "Disks"];
/// The Kernel and Disks tabs' places among them (both read `tuning::State`).
const KERNEL_TAB: usize = 3;
const DISKS_TAB: usize = 4;

fn is_kernel_tab(tab: usize) -> bool {
    tab == KERNEL_TAB || tab == DISKS_TAB
}

/// Performance shown on tab `name` (`--tab`).
pub fn show_tab(st: &mut State, name: &str) {
    if let Some(i) = TABS.iter().position(|t| t.eq_ignore_ascii_case(name)) {
        st.tab = i;
        st.kernel.show(is_kernel_tab(i));
    }
}

/// The core limit's sliders, one for each kind of core a computer has.
const CORE_SLIDERS: [(Kind, &str); 3] = [(Kind::Performance, "Performance cores"), (Kind::Efficiency, "Efficiency cores"), (Kind::Same, "Cores")];

/// The control to point at for `name`, a setting as search lists it (in the
/// words shown). Search has every kind of core's slider, and a computer has
/// one or two of them: another's is this one's own, or with no core to
/// leave out, the check box above. As it is until the cores are known.
pub fn control_here(st: &State, name: &str) -> String {
    let shown = |name| olo_kit::words::tr(name).to_owned();
    let asked = CORE_SLIDERS.iter().any(|(_, slider)| shown(slider) == name);
    let cores = st.scheduler.lock().unwrap().cores.clone().filter(|_| asked);
    let Some(cores) = cores else { return name.to_owned() };
    let mut here = CORE_SLIDERS.iter().filter(|(kind, _)| cores[0].len() > 1 && !cores[0].of(*kind).is_empty()).map(|(_, slider)| shown(slider)).peekable();
    let first = here.peek().cloned().unwrap_or_else(|| shown("Lower background work"));
    here.find(|slider| slider == name).unwrap_or(first)
}

/// Switch one of the kernel's settings: Olo Doctor does it (`olo-doctor
/// --kernel SETTING on|off`: its helper, as root through polkit, which
/// asks for the password), on a thread; how it went is said under the
/// boxes.
fn set_kernel(shared: Arc<Mutex<Kernel>>, proxy: olo_kit::Proxy, setting: Setting, on: bool) {
    {
        let mut k = shared.lock().unwrap();
        if k.applying.is_some() {
            return;
        }
        k.applying = Some((setting, on));
        k.said = None;
    }
    proxy.send(Msg::Redraw);
    std::thread::Builder::new()
        .name("kernel-apply".into())
        .spawn(move || {
            let said = crate::ask_doctor(&["--kernel", setting.word(), if on { "on" } else { "off" }]);
            let now = tuning::look(&tuning::Places::here());
            let mut k = shared.lock().unwrap();
            (k.applying, k.said, k.state) = (None, Some(said), Some(now));
            drop(k);
            proxy.send(Msg::Redraw);
        })
        .expect("thread");
}

/// A size in words ("16 MB", "1 GB", "14.3 GB").
fn size(bytes: u64) -> String {
    use olo_kit::files::SizeUnit;
    match bytes {
        b if b >= 1 << 30 => SizeUnit::Gigabyte.format(b as f64 / (1u64 << 30) as f64, usize::from(b % (1 << 30) != 0)),
        b if b >= 1 << 20 => SizeUnit::Megabyte.format(b as f64 / (1u64 << 20) as f64, 0),
        b => SizeUnit::Kilobyte.format(b as f64 / 1024.0, 0),
    }
}

/// A count in words ("386.7 million", "35,939").
fn count(n: u64) -> String {
    match n {
        n if n >= 1_000_000_000 => format!("{:.1} billion", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{:.1} million", n as f64 / 1e6),
        n => style::thousands(n as usize),
    }
}

/// What the Kernel tab says of each setting: its box's title, its
/// switch's label, whether it's on, what it does, and its figures. A
/// setting the computer hasn't is left out, or says why it can't be set
/// (no switch).
struct KernelBox {
    title: &'static str,
    setting: Setting,
    label: &'static str,
    /// None: it can't be set here (`about` says why).
    on: Option<bool>,
    /// Its switch is there and can't be pressed: what it would turn on
    /// can't be, here (`about` says why).
    locked: bool,
    /// Olo Doctor has more to say of it: a button that opens it.
    doctor: bool,
    about: String,
    facts: Vec<(&'static str, String)>,
}

fn kernel_boxes(s: &tuning::State, scheduled_by: Option<&str>) -> Vec<KernelBox> {
    let mut boxes = Vec::new();
    boxes.push(match &s.preemption {
        Some(p) => KernelBox {
            title: "Preemption",
            setting: Setting::Preemption,
            label: "Switch to a woken program at once",
            on: Some(p.on()),
            locked: false,
            doctor: false,
            // (A scheduler loaded over the kernel's asks for its switches
            // itself: the setting changes nothing while it schedules.)
            about: match scheduled_by {
                Some(name) => olo_kit::tr!("With this on, a program woken while the processors are busy runs at once instead of waiting for the kernel’s next tick (full preemption). {} is scheduling now and decides that itself: this is for the kernel’s own scheduler.", name),
                None => olo_kit::words::tr("With this on, a program woken while the processors are busy runs at once instead of waiting up to a millisecond for the kernel’s next tick (full preemption).").into(),
            },
            // (In words, not the kernel's: its own, "lazy", read as jargon on
            // a tab otherwise plain. Its word is in the sentence's brackets:
            // Opus's look.)
            facts: vec![("Now", preemption_words(p.now())), ("Next start", preemption_words(p.next()))],
        },
        None => KernelBox {
            title: "Preemption",
            setting: Setting::Preemption,
            label: "",
            on: None,
            locked: false,
            doctor: false,
            about: olo_kit::words::tr("This kernel has one way of preempting only: it wasn’t built to be told another.").into(),
            facts: Vec::new(),
        },
    });
    if let Some(t) = &s.turns {
        let ms = |ns: u64| olo_kit::tr!("{} ms", format!("{}", ns as f64 / 1e6));
        boxes.push(KernelBox {
            title: "Processor Turns",
            setting: Setting::ShortTurns,
            label: "Keep a busy program’s turn short",
            on: Some(t.on()),
            locked: false,
            doctor: false,
            // (As preemption: a scheduler loaded over the kernel's has
            // turns of its own.)
            about: match scheduled_by {
                Some(name) => {
                    olo_kit::tr!("With this on, a busy program gives way to a waiting one after 0.7 ms instead of {} (base slice). {} is scheduling now and decides that itself.", ms(t.built_ns), name)
                }
                None => olo_kit::tr!("With this on, a busy program gives way to a waiting one after 0.7 ms instead of {}, so windows and typing keep up under load (base slice).", ms(t.built_ns)),
            },
            // (The same rows on and off: off, both say Linux's own.)
            facts: vec![("Turn now", ms(t.now_ns())), ("Linux’s own", ms(t.built_ns)), ("Kept after restart", olo_kit::words::tr(if t.kept { "yes" } else { "no" }).to_owned())],
        });
    }
    let d = &s.slow_disks;
    let may_wait = if d.kept {
        olo_kit::tr!("{} for each", size(tuning::SLOW_DISK_BYTES))
    } else if d.may_wait > 0 {
        // (The size alone: "at most" says it's a limit.)
        size(d.may_wait)
    } else {
        olo_kit::words::tr("no limit").to_owned()
    };
    // (What may wait in memory to be written: "May wait" read as the disk
    // being let wait. Both reviews.)
    let mut slow_facts = vec![("Unwritten at most", may_wait)];
    // (When Writeback is shown above on the same Disks tab, it already
    // reports "Waiting now" for all disks; avoid repeating the same line.)
    if s.dirty_writeback.is_none() {
        slow_facts.push(("Waiting now", olo_kit::tr!("{}, all disks", size(d.waiting))));
    }
    slow_facts.push((
        "Disks plugged in",
        match d.disks.as_slice() {
            [] => olo_kit::words::tr("none").to_owned(),
            disks => disks
                .iter()
                .map(|k| format!("{}, {}", if k.model.is_empty() { &k.name } else { &k.model }, olo_kit::words::tr(if k.limit.is_some() { "limited" } else { "not limited" })))
                .collect::<Vec<_>>()
                .join("; "),
        },
    ));
    slow_facts.push(("Kept after restart", olo_kit::words::tr(if d.kept { "yes" } else { "no" }).to_owned()));
    boxes.push(if d.can {
        KernelBox {
            title: "Removable Disks",
            setting: Setting::SlowDisks,
            label: "Limit what waits to be written to them",
            on: Some(d.on()),
            locked: false,
            doctor: false,
            about: olo_kit::words::tr("A copy to a stick or a card goes at the disk’s own pace, so its progress is true and ejecting is quick.").into(),
            facts: slow_facts,
        }
    } else {
        KernelBox {
            title: "Removable Disks",
            setting: Setting::SlowDisks,
            label: "",
            on: None,
            locked: false,
            doctor: false,
            about: olo_kit::words::tr("This kernel can’t hold a disk to a limit of its own (Linux 6.2 and later can).").into(),
            facts: Vec::new(),
        }
    });
    if let Some(w) = &s.dirty_writeback {
        let starts = if w.bg_bytes > 0 { size(w.bg_bytes) } else { format!("{}% ({})", w.bg_ratio, size(w.bg_now_bytes)) };
        let limit = if w.dirty_bytes > 0 { size(w.dirty_bytes) } else { format!("{}% ({})", w.dirty_ratio, size(w.limit_now_bytes)) };
        boxes.push(KernelBox {
            title: "Writeback",
            setting: Setting::DirtyWriteback,
            label: "Cap unwritten data in memory",
            on: Some(w.on()),
            locked: false,
            doctor: false,
            about: olo_kit::words::tr("Starts flushing writes at 256 MB and caps them at 1 GB, instead of letting gigabytes pile up and stall reads or Btrfs commits (vm.dirty_bytes).").into(),
            facts: vec![
                ("Starts flushing", starts),
                ("Limit", limit),
                ("Waiting now", size(w.waiting_bytes)),
                ("Kept after restart", olo_kit::words::tr(if w.kept { "yes" } else { "no" }).to_owned()),
            ],
        });
    }
    if let Some(n) = &s.nvme_scheduler {
        let shared_sched = n.disks.first().map(|d| d.scheduler.as_str()).filter(|first| n.disks.iter().all(|d| d.scheduler == *first));
        let mut nvme_facts = Vec::new();
        match (n.disks.as_slice(), shared_sched) {
            ([], _) => nvme_facts.push(("Drives", "none".to_owned())),
            (disks, Some(sched)) => {
                let label = if disks.len() == 1 { "Drive" } else { "Drives" };
                let names = disks.iter().map(|d| if d.model.is_empty() { d.name.as_str() } else { d.model.as_str() }).collect::<Vec<_>>().join(", ");
                nvme_facts.push((label, names));
                nvme_facts.push(("Scheduler now", sched.to_owned()));
            }
            (disks, None) => {
                let names = disks
                    .iter()
                    .map(|d| {
                        let name = if d.model.is_empty() { d.name.as_str() } else { d.model.as_str() };
                        format!("{name} — {}", d.scheduler)
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                nvme_facts.push(("Drives", names));
            }
        }
        nvme_facts.push(("Kept after restart", olo_kit::words::tr(if n.kept { "yes" } else { "no" }).to_owned()));
        boxes.push(if n.can() {
            KernelBox {
                title: "NVMe Scheduler",
                setting: Setting::NvmeScheduler,
                label: "Use the kyber I/O scheduler on NVMe drives",
                on: Some(n.on()),
                locked: false,
                doctor: false,
                about: olo_kit::words::tr(
                    "Keeps read latency bounded when heavy synchronous writes or discards flood an NVMe drive, whereas Linux’s default \"none\" only throttles background writeback (queue/scheduler).",
                )
                .into(),
                facts: nvme_facts,
            }
        } else {
            KernelBox {
                title: "NVMe Scheduler",
                setting: Setting::NvmeScheduler,
                label: "",
                on: None,
                locked: false,
                doctor: false,
                about: olo_kit::words::tr("This kernel doesn’t offer the kyber I/O scheduler on this computer’s NVMe drives.").into(),
                facts: Vec::new(),
            }
        });
    }
    if let Some(b) = &s.bbr3 {
        let o = b.on_it.clone();
        boxes.push(KernelBox {
            title: "Network",
            setting: Setting::Bbr3,
            // (Named for what it does: "Send with BBRv3" was the only
            // switch named in jargon. Both reviews.)
            label: "Send at the pace the network can carry",
            on: Some(b.on()),
            locked: false,
            doctor: false,
            about: olo_kit::words::tr(
                "Linux’s usual way (cubic) sends until the queues along the path fill, which adds delay; this one measures the path and stays under it (Olo’s module, tcp_bbr3).",
            )
            .into(),
            facts: {
                let mut facts = vec![
                    ("New connections", b.control.clone()),
                    ("On it now", o.as_ref().map_or("—".to_owned(), |o| olo_kit::tr!("{} of {} connections", count(o.connections as u64), count(o.of as u64)).to_string())),
                ];
                // (How they go, while some go this way: none, two rows of
                // bare dashes read as broken. Opus's look.)
                if let Some(o) = o.as_ref().filter(|o| o.connections > 0) {
                    facts.push(("Usual round trip", o.round_trip_ms.map_or("—".to_owned(), |ms| olo_kit::tr!("{} ms", if ms < 10.0 { format!("{ms:.1}") } else { format!("{ms:.0}") }).to_string())));
                    facts.push((
                        "Sent again",
                        if o.sent > 0 { olo_kit::tr!("{}% of {} packets", format!("{:.2}", o.sent_again as f64 * 100.0 / o.sent as f64), count(o.sent)).to_string() } else { "—".to_owned() },
                    ));
                }
                // (Built for whatever kernel an update brings; whether it
                // has passed its self-check on that kernel's series.)
                facts.push((
                    "Tried with this kernel",
                    if b.series.is_empty() {
                        "—".to_owned()
                    } else if b.checked {
                        olo_kit::tr!("yes ({})", b.series).to_string()
                    } else {
                        olo_kit::tr!("not yet ({})", b.series).to_string()
                    },
                ));
                facts
            },
        });
    }
    if let Some(g) = &s.graphics_memory {
        // (Named for what it keeps safe, as the box under it is: both
        // are of Intel's graphics memory, and "Graphics" over "Graphics
        // Memory" told no one which did what. Both reviewers' looks,
        // 2026-11-21.)
        boxes.push(KernelBox {
            title: "Window Buffers",
            setting: Setting::GraphicsMemory,
            label: "Keep windows' graphics memory out of swap",
            on: Some(g.on()),
            locked: false,
            doctor: false,
            // ("Windows' buffers" read as Microsoft's: both reviews.)
            about: olo_kit::words::tr("What windows draw into stays out of swap, so the desktop never waits for it (Olo’s live patch of Intel’s driver).").into(),
            facts: vec![
                ("The patch", olo_kit::words::tr(if g.patched { "in the running kernel" } else { "not in the running kernel" }).to_owned()),
                ("Kept after restart", olo_kit::words::tr(if g.kept { "yes" } else { "no" }).to_owned()),
            ],
        });
    }
    if let Some(g) = &s.graphics_pages {
        let kernel = g.kernel.split('-').next().unwrap_or_default().to_owned();
        // (Where the module isn't in the kernel and can't be, the box
        // keeps its switch, its rows and its shape, and its paragraph
        // says why in place of what it does: a new kernel whose build
        // it wasn't checked on yet; a kernel whose pool it found, as it
        // loaded, not to be the one it was written for, of which Olo
        // Doctor has the module's own words. Both looks, twice.)
        let (unchecked, kept_out) = (!g.in_force && !g.checked, !g.in_force && g.checked && g.kept_out().is_some());
        let about: String = if unchecked {
            olo_kit::words::tr("This kernel’s build hasn’t been checked yet: Olo’s module stays out until an Olo update checks it.").into()
        } else if kept_out {
            olo_kit::words::tr("Olo’s module checks the kernel as it loads, and it stayed out of this one. Olo Doctor says why.").into()
        } else {
            olo_kit::words::tr("When no large piece is free, Intel’s driver takes smaller ones and windows keep drawing (Olo’s module, olo_gpu_pages).").into()
        };
        // (In the kernel and switched off is neither in force nor out of
        // it: a trial between its phases, a load switched off by hand.
        // The third review with Astra.)
        let mut facts = vec![(
            "The module",
            olo_kit::words::tr(if g.in_force {
                "in the running kernel"
            } else if g.loaded {
                "in the running kernel, switched off"
            } else {
                "not in the running kernel"
            })
            .to_owned(),
        )];
        match g.changed.filter(|_| g.in_force) {
            // (What it counts, since the module loaded: large pieces asked
            // for with no waiting allowed, given or refused, and whether
            // or not one would have been waited for: "asked for, none
            // waited for" and no more. In the kernel, it was checked: no
            // row need say so.)
            Some(n) => facts.push(("Large pieces", olo_kit::tr!("{} asked for, none waited for", count(n)))),
            None if g.in_force => {}
            // (Checked on this build, and out of it all the same: the
            // row would belie the paragraph over it. Opus's look.)
            None if kept_out => {}
            None if g.checked => facts.push(("Checked", olo_kit::tr!("on this kernel’s build, {}", kernel))),
            None => facts.push(("Checked", olo_kit::tr!("not yet on this kernel’s build, {}", kernel))),
        }
        facts.push(("Kept after restart", olo_kit::words::tr(if g.kept { "yes" } else { "no" }).to_owned()));
        boxes.push(KernelBox {
            title: "Drawing",
            setting: Setting::GraphicsPages,
            label: "Never wait for large pieces of graphics memory",
            // (In the kernel: on now and from every start. Out of it: the
            // person's choice, its service, which they can take back.
            // What isn't offered yet, or can't work here, can't be
            // chosen: not even while a trial has it in the kernel.)
            on: Some(if g.in_force { g.on() } else { g.kept }),
            locked: !g.kept && (!g.offered || unchecked || kept_out),
            doctor: kept_out,
            about,
            facts,
        });
    }
    boxes
}

/// Render either the Kernel tab (processors on the left, Olo's kernel pieces
/// on the right) or the Disks tab (writeback, NVMe scheduler and removable
/// disks stacked cleanly in one column so everything fits 1280 × 800).
/// When a program woken while the processors are busy runs, by the kernel's
/// preemption mode, in words; one it doesn't know, as it says it.
fn preemption_words(mode: &str) -> String {
    match mode {
        "full" => olo_kit::words::tr("at once").to_owned(),
        "lazy" => olo_kit::words::tr("after a tick").to_owned(),
        "voluntary" => olo_kit::words::tr("when it yields").to_owned(),
        "none" => olo_kit::words::tr("when its turn ends").to_owned(),
        other => other.to_owned(),
    }
}

fn kernel_tab(ui: &mut Ui, shared: &Arc<Mutex<Kernel>>, scheduled_by: Option<&str>, disks_only: bool) {
    let k = shared.lock().unwrap().clone();
    let Some(state) = k.state else { return ui.note("Reading…") };
    let busy = k.applying.is_some();
    ui.note("Changes affect the whole computer and require administrator approval.");
    let mut boxes = kernel_boxes(&state, scheduled_by);
    boxes.retain(|b| matches!(b.setting, Setting::DirtyWriteback | Setting::NvmeScheduler | Setting::SlowDisks) == disks_only);
    if disks_only {
        boxes.sort_by_key(|b| match b.setting {
            Setting::DirtyWriteback => 0,
            Setting::NvmeScheduler => 1,
            _ => 2,
        });
    }
    for b in boxes {
        ui.settings_section(b.title, |ui| {
            let Some(on) = b.on else { return ui.note(b.about) };
            let shown = k.applying.filter(|(s, _)| *s == b.setting).map_or(on, |(_, to)| to);
            let (shared, proxy, setting) = (shared.clone(), olo_kit::proxy(), b.setting);
            let switch = CheckBox::new(b.label, shown)
                .id(format!("kernel-{}", setting.word()))
                .wrap()
                .enabled(!busy && !b.locked)
                .on_toggle(move |on, _| set_kernel(shared.clone(), proxy.clone(), setting, *on));

            // Keep the current value under the switch. Details includes
            // drive names, counters and what will change on restart.
            let fact = |(label, value): &(&'static str, String)| format!("{}: {value}", olo_kit::words::tr(label));
            let count = if matches!(setting, Setting::Preemption | Setting::ShortTurns) { 2 } else { 1 };
            let summary = b.facts.iter().filter(|(label, _)| !matches!(*label, "Drive" | "Drives" | "Disks plugged in")).take(count).map(fact).collect::<Vec<_>>().join("    ");
            let mut setting_column = div().flex_1().min_w_0().flex().flex_col().child(switch);
            if !summary.is_empty() {
                setting_column = setting_column.child(div().pl(px(m::MARK_SIZE + m::MARK_GAP)).child(StringView::new(summary).dim(true).size(style::DETAIL_SIZE).wrap(true)));
            }
            let mut row = div().flex().flex_row().gap(px(m::SPACING)).items_center().child(setting_column);
            if b.doctor {
                row = row.child(Button::new("Open Olo Doctor").on_click(|_, _| {
                    let _ = olo_xdg::open::spawn_app(&["olo-doctor".into()], "olo.doctor");
                }));
            }
            let title = b.title;
            let more = format!("{}\n\n{}", b.about, b.facts.iter().map(fact).collect::<Vec<_>>().join("\n"));
            let label = match setting {
                Setting::Bbr3 => "Connection Details…",
                Setting::NvmeScheduler => "Drive Details…",
                _ => "Details…",
            };
            ui.add(row.child(Button::new(label).on_click(move |_, cx| {
                open_alert(cx, title, "info", &more, &["Close"], |_, _| {});
            })));
        });
    }
    match (&k.applying, &k.said) {
        (Some(_), _) => ui.note("Setting it: an administrator’s password is asked…"),
        (None, Some(Err(why))) => ui.add(StringView::new(olo_kit::tr!("Not changed. {}", why)).wrap(true).color(crate::form::problem_ink())),
        (None, Some(Ok(text))) => ui.note(text.clone()),
        _ => {}
    }
}

/// Put `choice` in force: Olo Doctor does it (`olo-doctor --scheduler`:
/// its helper, as root through polkit, which asks for the password), on
/// a thread; how it went is said under the choices.
fn set_scheduler(shared: Arc<Mutex<Scheduler>>, proxy: olo_kit::Proxy, choice: Choice) {
    {
        let mut s = shared.lock().unwrap();
        if s.applying.is_some() || s.state.as_ref().and_then(|s| s.as_ref()).is_some_and(|s| s.chosen == choice) {
            return;
        }
        s.applying = Some(choice);
        s.said = None;
    }
    proxy.send(Msg::Redraw);
    std::thread::Builder::new()
        .name("scheduler-apply".into())
        .spawn(move || {
            let said = crate::ask_doctor(&["--scheduler", choice.word()]);
            // (A moment for it to load, so "now" says so.)
            if said.is_ok() {
                std::thread::sleep(Duration::from_millis(1500));
            }
            let now = scheduler::look(&scheduler::Places::here());
            let mut s = shared.lock().unwrap();
            s.applying = None;
            s.said = Some(said);
            s.state = Some(now);
            drop(s);
            proxy.send(Msg::Redraw);
        })
        .expect("thread");
}

/// The Scheduler tab: which scheduler the computer starts with, what
/// each is for, and what is scheduling now.
fn scheduler_tab(ui: &mut Ui, shared: &Arc<Mutex<Scheduler>>) {
    let sch = shared.lock().unwrap().clone();
    ui.settings_section("Scheduler", |ui| {
        let state = match sch.state {
            None => return ui.note("Reading…"),
            Some(None) => return ui.note("This computer’s kernel can’t load another scheduler (sched_ext: Linux 6.12 and later have it), so the kernel’s own schedules."),
            Some(Some(state)) => state,
        };
        let shown = sch.applying.unwrap_or(state.chosen);
        for choice in Choice::ALL {
            let (shared, proxy) = (shared.clone(), olo_kit::proxy());
            ui.add(
                RadioButton::new(choice.label(), shown == choice)
                    .id(format!("scheduler-{}", choice.word()))
                    .enabled(sch.applying.is_none())
                    .on_select(move |_, _| set_scheduler(shared.clone(), proxy.clone(), choice)),
            );
        }
        ui.note("LAVD favors short waits but may slow the desktop during heavy builds.");
        match (&sch.applying, &sch.said) {
            (Some(_), _) => ui.note("Setting it: an administrator’s password is asked…"),
            (None, Some(Err(why))) => ui.add(StringView::new(olo_kit::tr!("Not changed. {}", why)).wrap(true).color(crate::form::problem_ink())),
            _ => ui.note(olo_kit::words::of_said(&state.now())),
        }
        ui.note("Changes affect the whole computer and require administrator approval.");
    });
}

/// The system's part of the kept core put as `on`: Olo Doctor does it
/// (`olo-doctor --keep-core`: its helper, as root through polkit), on a
/// thread; how it went is said in the box.
fn set_system_kept(shared: Arc<Mutex<Scheduler>>, proxy: olo_kit::Proxy, on: bool) {
    {
        let mut s = shared.lock().unwrap();
        if s.keeping || !matches!(s.services.as_deref(), Some(SystemConf::Missing | SystemConf::Managed { .. })) {
            return;
        }
        s.keeping = true;
        s.keep_said = None;
    }
    proxy.send(Msg::Redraw);
    std::thread::Builder::new()
        .name("kept-core-apply".into())
        .spawn(move || {
            let said = crate::ask_doctor(&["--keep-core", if on { "on" } else { "off" }]);
            let services = cores::system_conf_state(Path::new(cores::SYSTEM_CONF));
            let mut s = shared.lock().unwrap();
            (s.keeping, s.keep_said, s.services) = (false, Some(said), Some(Arc::new(services)));
            drop(s);
            proxy.send(Msg::Redraw);
        })
        .expect("thread");
}

/// `cpus` as Activity Monitor names them, in the person's language.
fn activity_names(cpus: &[usize]) -> String {
    match olo_system::cores::activity_numbers(cpus).as_slice() {
        [] => String::new(),
        [one] => olo_kit::tr!("CPU {}", one),
        [rest @ .., last] => olo_kit::tr!("CPUs {} and {}", rest.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "), last),
    }
}

/// The kept core (app_server's `keep_core`, through the form like any
/// other): which processor, and the system's services kept off it too,
/// which is root's (Olo Doctor).
fn kept_core_box(ui: &mut Ui, shared: &Arc<Mutex<Scheduler>>) {
    let sch = shared.lock().unwrap().clone();
    let Some(kept) = sch.kept.clone() else { return };
    ui.settings_section("Kept Core", |ui| {
        let on = ui.s.keep_core;
        ui.check("Keep a core for the window server", on, |s, v| s.keep_core = v);
        if on {
            ui.note(olo_kit::tr!("One core is kept. Activity Monitor shows it as {}.", activity_names(&kept)));
        } else {
            ui.note("Your programs can use every core.");
        }
        let Some(services) = sch.services.as_deref() else { return };
        let (text, button) = match (on, services) {
            (_, SystemConf::Custom | SystemConf::Unavailable) => ("Olo can’t verify the Kept Core settings for system services. It will leave them unchanged.", None),
            _ if sch.online.as_deref().is_some_and(|online| services.outdated(&kept, online)) => {
                ("The processor list for system services is out of date.", Some((if on { "Update" } else { "Let Them Back" }, on)))
            }
            (true, SystemConf::Managed { kept: reserved, .. }) if reserved == &kept => ("The system’s services are kept off it too.", None),
            (true, _) => ("The system’s services (updates, indexing) can still run there.", Some(("Keep Them Off", true))),
            (false, SystemConf::Managed { .. }) => ("The system’s services are still kept off one core.", Some(("Let Them Back", false))),
            (false, SystemConf::Missing) => ("", None),
        };
        if !text.is_empty() {
            let mut row = div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(StringView::new(text).dim(true).size(style::DETAIL_SIZE).wrap(true)));
            if let Some((label, want)) = button {
                let (shared, proxy) = (shared.clone(), olo_kit::proxy());
                row = row.child(Button::new(label).enabled(!sch.keeping).on_click(move |_, _| set_system_kept(shared.clone(), proxy.clone(), want)));
            }
            ui.indented(|ui| ui.add(row));
        }
        if matches!(services, SystemConf::Custom | SystemConf::Unavailable) {
            return;
        }
        match (&sch.keeping, &sch.keep_said) {
            (true, _) => ui.note("Setting it: an administrator’s password is asked…"),
            (false, Some(Err(why))) => ui.add(StringView::new(olo_kit::tr!("Not changed. {}", why)).wrap(true).color(crate::form::problem_ink())),
            _ => {}
        }
    });
}

/// The pointer on a thread of its own (app_server's `input_thread`):
/// moved while app_server is busy, every motion kept.
fn pointer_box(ui: &mut Ui) {
    ui.settings_section("Pointer", |ui| {
        let on = ui.s.input_thread;
        ui.check("Move the pointer on a thread of its own", on, |s, v| s.input_thread = v);
        ui.note("Turn this off if the pointer or keyboard stops responding.");
    });
}

fn state_of(v: &mut PanelView) -> Option<&mut State> {
    match &mut v.state {
        panel::State::Performance(st) => Some(st),
        _ => None,
    }
}

/// A change to the settings, saved (off the UI thread).
fn change(v: &mut PanelView, edit: impl Fn(&mut PerformanceSettings) + Send + Sync + 'static) {
    if let Some(st) = state_of(v) {
        st.file.change(Arc::new(edit));
    }
}

/// A control's change to the settings.
fn set<T: Clone + Send + Sync + 'static>(ui: &Ui, f: impl Fn(&mut PerformanceSettings, T) + Send + Sync + 'static) -> impl Fn(&T, &mut WindowCx) + 'static {
    let f = Arc::new(f);
    ui.on_view(move |v, value: &T, cx| {
        let (f, value) = (f.clone(), value.clone());
        change(v, move |s| f(s, value.clone()));
        cx.notify();
    })
}

/// Whether this session has a background group to keep
/// (`olo_system::session_groups`: Olo's login made it), found once: it
/// can't change while the session lasts. (`OLO_BACKGROUND_DEMO`: as if
/// it had, for a picture.)
fn divided() -> bool {
    static DIVIDED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DIVIDED.get_or_init(|| {
        use olo_system::session_groups as groups;
        // (Not asked in a test: the lint's windows are the same whatever
        // session they are drawn in. Its index of settings came out
        // different the first time it ran in a divided session.)
        std::env::var_os("OLO_BACKGROUND_DEMO").is_some() || (!cfg!(test) && groups::own().is_some_and(|own| groups::find(std::path::Path::new(groups::MOUNT), &own).is_some()))
    })
}

fn check_box(ui: &Ui, label: &str, on: bool, f: impl Fn(&mut PerformanceSettings, bool) + Send + Sync + 'static) -> CheckBox {
    CheckBox::new(olo_kit::words::of_text(label), on).enabled(ui.enabled()).on_toggle(set(ui, f))
}

fn check(ui: &mut Ui, label: &str, on: bool, f: impl Fn(&mut PerformanceSettings, bool) + Send + Sync + 'static) {
    let c = check_box(ui, label, on, f);
    ui.add(c);
}

/// A check box with a setting of its own to it, further from what is
/// above than from what is said under it.
fn choice(ui: &mut Ui, label: &str, on: bool, f: impl Fn(&mut PerformanceSettings, bool) + Send + Sync + 'static) {
    let c = check_box(ui, label, on, f).wrap();
    ui.add_mark(div().mt(px(SETTING_GAP - m::STACK)).child(c));
}

/// A slider labelled with its value.
type Knob<'a> = (&'a str, f32, std::ops::RangeInclusive<f32>, f32, String, fn(&mut Thresholds, f32));

fn slider(ui: &mut Ui, (label, value, range, step, text, apply): Knob) {
    let on = set(ui, move |s, v: f32| apply(&mut s.thresholds, v));
    ui.add(Slider::new(format!("perf-{label}"), value, range).label(olo_kit::words::of_text(label)).value_text(text).step(step).enabled(ui.enabled()).on_change(on));
}

/// Which programs are background work: the list, behind its button.
fn background_list(ui: &mut Ui, st: &State) {
    let (editing, enabled) = (st.editing, ui.enabled());
    let toggle = ui.on_click_view(move |v, cx| {
        if let Some(st) = state_of(v) {
            if editing {
                st.close_list();
            } else {
                st.editing = true;
            }
        }
        cx.notify();
    });
    let field = if editing {
        st.background.update(ui.cx, |f, cx| f.set_enabled(enabled, cx));
        ui.collect(|ui| ui.add(TextControl::new(ui.cx, &st.background).label("Background:")))
    } else {
        ui.collect(|ui| ui.label("Background programs"))
    };
    ui.add(
        div()
            .flex()
            .flex_row()
            .gap(px(m::SPACING))
            .items_center()
            .child(div().flex_1().min_w_0().children(field))
            .child(Button::new(if editing { "Done" } else { "Edit List…" }).enabled(enabled || editing).on_click(toggle)),
    );
    ui.note("Programs they start count too. You can also add one in Activity Monitor.");
}

/// The cores background programs may use: a slider for each kind there
/// is (`Cores`), of those programs may use now (`kept`: one is kept for
/// the window server). Nothing where there is one core in all.
fn core_limit(ui: &mut Ui, s: &PerformanceSettings, cores: &Arc<[Cores; 2]>, kept: bool) {
    let here = &cores[usize::from(kept)];
    if here.len() < 2 {
        return;
    }
    choice(ui, "Limit background programs to some of the cores", s.background_limit, |s, v| s.background_limit = v);
    ui.enabled_if(s.background_limit, |ui| {
        ui.indented(|ui| {
            let taken = here.taken(&s.background_cores);
            let shown: Vec<_> = CORE_SLIDERS.into_iter().filter(|(kind, _)| !here.of(*kind).is_empty()).collect();
            // (Alone, a slider has one core at least to begin with; beside
            // another it goes to none, and stops at one while that one is
            // at none.)
            let least = if shown.len() > 1 { 0.0 } else { 1.0 };
            for (kind, label) in shown {
                let now = match kind {
                    Kind::Performance => taken.performance,
                    Kind::Efficiency => taken.efficiency,
                    Kind::Same => taken.same,
                };
                let there = here.of(kind).len();
                let cores = cores.clone();
                let on = set(ui, move |s, v: f32| cores[usize::from(kept)].choose(&mut s.background_cores, kind, v.round() as usize));
                ui.add(
                    Slider::new(format!("perf-cores-{label}"), now as f32, least..=there as f32)
                        .label(olo_kit::words::of_text(label))
                        .value_text(olo_kit::tr!("{} of {}", now, there))
                        .step(1.0)
                        .enabled(ui.enabled())
                        .on_change(on),
                );
            }
            let performance = here.performance.len() < cores[0].performance.len();
            ui.note(match (taken.performance + taken.efficiency + taken.same, kept && cores[0] != cores[1]) {
                (1, _) => "Background programs need at least one core.",
                (_, false) => "Other programs can use these cores too.",
                (_, true) if performance => "Other programs can use these cores too. One more performance core is kept for the window server.",
                (_, true) => "Other programs can use these cores too. One more core is kept for the window server.",
            });
        });
    });
}

/// Background programs in the session's background group, kept to the
/// memory that is to be had for nothing (`olo_system::background`): by
/// the person's own choice, and only in a session Olo's login divided
/// (said, where it isn't).
fn background_memory(ui: &mut Ui, s: &PerformanceSettings) {
    let divided = divided();
    ui.enabled_if(divided, |ui| {
        choice(ui, "Background programs give up their memory first", s.background_memory && divided, |s, v| s.background_memory = v);
    });
    if divided {
        ui.note(
            "Background programs slow down when memory runs short. When a program changes groups, new allocations count toward its new group. Existing memory counts toward the original group until freed.",
        );
        return;
    }
    // The way out, which stays to be read and pressed whatever the group
    // above is: a line and Olo Doctor beside it, as the tab's first row
    // has Power.
    ui.indented(|ui| {
        ui.add(
            div()
                .mt(px(m::TIGHT - m::STACK))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().flex_1().min_w_0().child(StringView::new("Unavailable in this session. Olo Doctor sets this up; then log out and back in.").dim(true).size(style::DETAIL_SIZE).wrap(true)))
                .child(Button::new("Open Olo Doctor").on_click(|_, _| {
                    let _ = olo_xdg::open::spawn_app(&["olo-doctor".into()], "olo.doctor");
                })),
        );
    });
}

/// What is shown in place of the settings while their file can't be read:
/// that it can't, and the way to it. (Their controls would show what isn't
/// so, and change nothing.)
fn unreadable(ui: &mut Ui) {
    let path = PerformanceSettings::path();
    let text = olo_kit::tr!("These settings can’t be read or changed. Repair or remove {}.", olo_xdg::display_path(&path));
    let show = Button::new("Show in Tracker").on_click(move |_, _| {
        // (Tracker may have to be started: not on the window's thread.)
        let paths = [path.clone()];
        std::thread::spawn(move || {
            if let Err(e) = olo_kit::tracker::reveal(&paths) {
                tracing::warn!("{}: Tracker can't show it: {e}", paths[0].display());
            }
        });
    });
    let said = StringView::new(text).color(crate::form::problem_ink()).size(style::DETAIL_SIZE).wrap(true);
    ui.add(div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(said)).child(show));
}

pub fn ui(ui: &mut Ui, st: &mut State) {
    st.file.follow();
    let cores = st.scheduler.lock().unwrap().cores.clone();
    let trouble = st.file.trouble;
    let settings = st.file.settings.clone();
    let Some(cores) = cores.filter(|_| settings.is_some() || trouble == Some(Trouble::Unreadable)) else {
        ui.note("Reading…");
        return;
    };
    if st.editing
        && st.list.is_none()
        && let Some(s) = &settings
    {
        let text = list_text(&s.background);
        st.background.update(ui.cx, |f, cx| f.set_text(text.clone(), cx));
        st.list = Some(ListEdit { before: s.background.clone(), text });
    }
    ui.small_notes(true);
    // Tabs, so it fits a laptop's screen: what the supervisor does, the
    // watchdog's thresholds, and the computer's scheduler.
    let tab = st.tab;
    let scheduler = st.scheduler.clone();
    let kernel = st.kernel.shared.clone();
    st.kernel.show(is_kernel_tab(tab));
    let items = ui.collect(|ui| {
        if is_kernel_tab(tab) {
            // (What's loaded over the kernel's scheduler, as the
            // Scheduler tab's reader last saw it: "LAVD" for Olo's.)
            let loaded = scheduler.lock().unwrap().state.clone().flatten().and_then(|s| s.loaded);
            let by = loaded.map(|ops| if ops.starts_with("lavd") { "LAVD".to_owned() } else { ops });
            return kernel_tab(ui, &kernel, by.as_deref(), tab == DISKS_TAB);
        }
        if tab == 2 {
            scheduler_tab(ui, &scheduler);
            kept_core_box(ui, &scheduler);
            return pointer_box(ui);
        }
        if settings.is_none() {
            unreadable(ui);
        } else if trouble == Some(Trouble::Unsaved) {
            ui.problem_note("The change could not be saved.");
        }
        if tab == 0 {
            // The power mode is Power's; found from here too.
            let open = ui.on_view(|v, _: &(), cx| v.show_panel(crate::panel::Panel::Power, cx));
            ui.add(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(div().flex_1().min_w_0().child(StringView::new("Power mode").wrap(true)))
                    .child(Button::new("Open Power").on_click(move |_, cx| open(&(), cx))),
            );
        }
        let Some(s) = settings else { return };
        if tab == 0 {
            ui.settings_section("Supervisor", |ui| {
                let on = check_box(ui, "Keep the desktop responsive", s.enabled, |s, v| s.enabled = v);
                ui.add_mark(on);
                ui.note("Activity Monitor shows which processes the supervisor flags.");
            });
        }
        ui.enabled_if(s.enabled, |ui| {
            if tab == 0 {
                ui.settings_section("Priorities", |ui| {
                    check(ui, "Lower background work", s.priorities, |s, v| s.priorities = v);
                    ui.enabled_if(s.priorities, |ui| {
                        ui.indented(|ui| {
                            background_list(ui, st);
                            let nice = s.background_nice as f32;
                            let on = set(ui, |s, v: f32| s.background_nice = v as i32);
                            let enabled = ui.enabled();
                            let slider = Slider::new("perf-nice", nice, 1.0..=19.0).label("Lower to nice").value_text(format!("{nice:.0}")).step(1.0).enabled(enabled).on_change(on);
                            ui.add(div().mt(px(SETTING_GAP - m::STACK)).child(slider));
                            ui.note("The nice value lasts until each program exits.");
                            core_limit(ui, &s, &cores, ui.s.keep_core);
                            background_memory(ui, &s);
                        });
                    });
                });
                ui.apart_last(m::SECTION, m::SPACING);
                return;
            }
            ui.settings_section("Watchdog", |ui| {
                check(ui, "Watch for stuck processes, leaks and memory hogs", s.watchdog, |s, v| s.watchdog = v);
                check(ui, "Ask what to do about urgent ones", s.alerts, |s, v| s.alerts = v);
                ui.note("Each is judged from several signals together; a finding says how sure it is and why.");
                let th = &s.thresholds;
                let minutes = |v: f32| olo_kit::tr!("{} min", style::fixed(f64::from(v), usize::from(v.fract() != 0.0)));
                let choose = ui.on_view(|v, i: &usize, cx| {
                    if let Some(st) = state_of(v) {
                        st.condition = *i;
                    }
                    cx.notify();
                });
                let names = CONDITIONS.into_iter().map(SharedString::from).collect();
                ui.add(MenuField::new("watchdog-condition", names, st.condition).label("Condition:").on_change(choose));
                ui.settings_section(CONDITIONS[st.condition], |ui| match st.condition {
                    0 => {
                        slider(ui, ("Busy at least", th.spin_cpu, 50.0..=400.0, 5.0, olo_kit::tr!("{}% of a core", format!("{:.0}", th.spin_cpu)), |t, v| t.spin_cpu = v));
                        slider(ui, ("For", th.spin_minutes, 0.5..=30.0, 0.5, minutes(th.spin_minutes), |t, v| t.spin_minutes = v));
                        slider(ui, ("Waits less than", th.spin_switches, 0.0..=50.0, 0.5, olo_kit::tr!("{} a second", style::decimal(f64::from(th.spin_switches))), |t, v| t.spin_switches = v));
                        slider(ui, ("And I/O under", th.spin_io_kb, 0.0..=256.0, 1.0, olo_kit::tr!("{} KB/s", style::fixed(f64::from(th.spin_io_kb), 0)), |t, v| t.spin_io_kb = v));
                    }
                    1 => {
                        slider(ui, ("Growing for", th.leak_minutes, 5.0..=240.0, 5.0, minutes(th.leak_minutes), |t, v| t.leak_minutes = v));
                        slider(ui, ("At least", th.leak_rate_mb, 0.5..=50.0, 0.5, olo_kit::tr!("{} MB/min", style::decimal(f64::from(th.leak_rate_mb))), |t, v| t.leak_rate_mb = v));
                        slider(ui, ("By at least", th.leak_growth_mb, 50.0..=4000.0, 50.0, olo_kit::files::SizeUnit::Megabyte.format(f64::from(th.leak_growth_mb), 0), |t, v| t.leak_growth_mb = v));
                        slider(ui, ("Steadily (fit)", th.leak_fit, 0.5..=0.99, 0.01, format!("R² {}", style::fixed(f64::from(th.leak_fit), 2)), |t, v| t.leak_fit = v));
                    }
                    2 => {
                        slider(ui, ("Holding at least", th.memory_share, 5.0..=90.0, 1.0, olo_kit::tr!("{}% of RAM", format!("{:.0}", th.memory_share)), |t, v| t.memory_share = v));
                        slider(ui, ("While less is free than", th.memory_available, 2.0..=50.0, 1.0, style::percent(f64::from(th.memory_available), 0), |t, v| t.memory_available = v));
                        slider(ui, ("Or stalls over", th.memory_stall, 1.0..=80.0, 1.0, olo_kit::tr!("{}% of the time", format!("{:.0}", th.memory_stall)), |t, v| t.memory_stall = v));
                    }
                    _ => {
                        slider(ui, ("Unreaped for", th.zombie_minutes, 0.5..=60.0, 0.5, minutes(th.zombie_minutes), |t, v| t.zombie_minutes = v));
                        slider(ui, ("By a parent leaving", th.zombie_least as f32, 1.0..=20.0, 1.0, olo_kit::tr!("{} of them", th.zombie_least), |t, v| t.zombie_least = v as u32));
                        slider(ui, ("Urgent at", th.zombie_count as f32, 5.0..=500.0, 5.0, olo_kit::tr!("{} of them", th.zombie_count), |t, v| t.zombie_count = v as u32));
                    }
                });
                ui.space(m::TIGHT);
                let changed = *th != Thresholds::default();
                let reset = set(ui, |s, _: ()| s.thresholds = Thresholds::default());
                let enabled = ui.enabled();
                ui.add(Button::new("Reset Thresholds").enabled(changed && enabled).on_click(move |_, cx| reset(&(), cx)));
            });
            ui.settings_section("Never Warned About", |ui| {
                if s.ignored.is_empty() {
                    return ui.note("None. An alert’s Ignore This Process adds one here.");
                }
                let at = s.ignored.iter().position(|name| Some(name) == st.ignored.as_ref()).unwrap_or(0);
                let ignored = s.ignored.clone();
                let name = ignored[at].clone();
                let names = ignored.iter().cloned().map(SharedString::from).collect();
                let select = ui.on_view(move |v, i: &usize, cx| {
                    if let Some(st) = state_of(v) {
                        st.ignored = ignored.get(*i).cloned();
                    }
                    cx.notify();
                });
                let remove = set(ui, move |s, _: ()| s.ignored.retain(|n| n != &name));
                ui.add(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(m::SPACING))
                        .child(div().flex_1().min_w_0().child(MenuField::new("ignored", names, at).name("Never Warned About").on_change(select)))
                        .child(Button::new("Remove").enabled(ui.enabled()).on_click(move |_, cx| remove(&(), cx))),
                );
            });
            ui.apart_last(m::SECTION, m::SPACING);
        });
    });
    let pick = ui.on_view(|v, i: &usize, cx| {
        if let Some(st) = state_of(v) {
            st.tab = *i;
            st.kernel.show(is_kernel_tab(*i));
        }
        cx.notify();
    });
    let tabs: Vec<SharedString> = TABS.into_iter().map(SharedString::from).collect();
    crate::windows::tabbed(ui, TabView::new("performance-tabs", tabs, tab).on_select(pick), items, WIDTH);
}

#[test]
fn scheduler_names_the_running_version_and_the_reserved_core_action_in_german() {
    use olo_kit::{WindowOptions, lint::Lint};

    crate::test_language::in_language("de", || {
        let mut lint = Lint::new();
        // Starting the headless window reads the language from the environment.
        olo_kit::words::set("de");
        let panel = panel::Panel::Performance;
        let (w, h) = panel.design();
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        for (chosen, loaded, expected) in [
            (Choice::Lavd, Some("lavd_1.1.4_x86_64_unknown_linux_gnu"), "Aktiver Scheduler: LAVD 1.1.4"),
            (Choice::Kernel, Some("scx_sample"), "Ein anderer Scheduler ist aktiv (scx_sample). Olo hat ihn nicht geladen."),
            (Choice::Lavd, Some("scx_sample"), "Anstelle von LAVD ist ein anderer Scheduler aktiv (scx_sample)."),
            (Choice::Kernel, None, "Der Scheduler des Kernels ist aktiv."),
            (Choice::Lavd, None, "LAVD ist ausgewählt, aber der Scheduler des Kernels ist aktiv. LAVD wurde beendet oder vom Kernel abgeschaltet. Den Grund finden Sie in Logs unter olo-scheduler."),
        ] {
            let keep_core = loaded.is_some();
            // (A core of two threads the second time, by Activity
            // Monitor's numbers: the kernel's are 3 and 7.)
            let two_threads = chosen == Choice::Kernel;
            let settings = olo_protocol::Settings { keep_core, ..Default::default() };
            crate::set_for_tests(crate::Prefs { settings: Some(settings.clone()), ..crate::lint::fresh_prefs() });
            let open = move |cx: &mut Cx<PanelView>| {
                let mut view = PanelView::new(panel, settings.clone(), cx);
                let st = state_of(&mut view).unwrap();
                let mut sch = st.scheduler.lock().unwrap();
                sch.state = Some(Some(scheduler::State { chosen, installed: true, loaded: loaded.map(String::from) }));
                if two_threads {
                    sch.kept = Some(vec![3, 7]);
                }
                if !keep_core {
                    let online = (0..16).collect::<Vec<_>>();
                    sch.services = Some(Arc::new(SystemConf::Managed { content: cores::system_conf(&online, &[2]), kept: vec![2], online }));
                }
                drop(sch);
                show_tab(st, "Scheduler");
                view
            };
            let nodes = lint.tree_after(&options, open.clone(), |_, _| {});
            let names: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).collect();
            assert!(names.contains(&expected), "{names:?}");
            let action = if keep_core { "Vom Kern fernhalten" } else { "Kern wieder freigeben" };
            assert!(nodes.iter().any(|n| n.enabled && n.name.as_deref() == Some(action)), "{names:?}");
            let kept = match (keep_core, two_threads) {
                (true, false) => "Ein Kern ist reserviert. In der Aktivitätsanzeige heißt er CPU 3.",
                (true, true) => "Ein Kern ist reserviert. In der Aktivitätsanzeige heißt er CPUs 4 und 8.",
                (false, _) => "Ihre Programme können alle Kerne nutzen.",
            };
            assert!(names.contains(&kept), "{names:?}");
            if !keep_core {
                assert!(names.contains(&"Systemdienste dürfen einen Kern noch nicht verwenden."), "{names:?}");
            }
            if two_threads {
                // The earlier list allowed CPUs 0 through 2. Both 3 and 7 are
                // excluded, even though the earlier file only named 3.
                let online = (0..4).collect::<Vec<_>>();
                let old = SystemConf::Managed { content: cores::system_conf(&online, &[3]), kept: vec![3], online };
                let protected = if keep_core { SystemConf::Custom } else { SystemConf::Unavailable };
                for (service, note, button) in [
                    (protected, "Olo kann die Einstellungen der Systemdienste für den reservierten Kern nicht prüfen. Sie bleiben unverändert.", None),
                    (old, "Die Prozessorliste für Systemdienste ist veraltet.", Some(if keep_core { "Aktualisieren" } else { "Kern wieder freigeben" })),
                ] {
                    let nodes = lint.tree_after(&options, open.clone(), move |v, cx| {
                        state_of(v).unwrap().scheduler.lock().unwrap().services = Some(Arc::new(service));
                        cx.notify();
                    });
                    let names: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).collect();
                    assert_eq!(names.iter().filter(|&&n| n == note).count(), 1, "{names:?}");
                    for action in ["Vom Kern fernhalten", "Kern wieder freigeben", "Aktualisieren"] {
                        let shown = nodes.iter().find(|n| n.name.as_deref() == Some(action));
                        assert_eq!(shown.map(|n| n.enabled), (button == Some(action)).then_some(true), "{names:?}");
                    }
                    let check = nodes.iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some("Einen Kern für den Fensterserver freihalten")).unwrap();
                    assert!(check.enabled && check.checked == Some(keep_core));
                }
            }
        }
    });
}

#[test]
fn the_watchdog_lists_ignored_processes_below_its_thresholds() {
    use olo_kit::{WindowOptions, lint::Lint};

    let mut lint = Lint::new();
    let panel = panel::Panel::Performance;
    let (w, h) = panel.design();
    let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
    crate::set_for_tests(crate::Prefs { settings: Some(Default::default()), ..crate::lint::fresh_prefs() });
    for (tab, next) in [("Watchdog", "Never Warned About"), ("Supervisor", "Priorities")] {
        let nodes = lint.tree_after(
            &options,
            move |cx| PanelView::new(panel, Default::default(), cx),
            move |v, cx| {
                let st = state_of(v).unwrap();
                show_tab(st, tab);
                st.file.settings.as_mut().unwrap().ignored = vec!["reader".into()];
                cx.notify();
            },
        );
        let group = |title| nodes.iter().find(|n| n.role == "Group" && n.name.as_deref() == Some(olo_kit::words::tr(title)));
        assert_eq!(group("Never Warned About").is_some(), tab == "Watchdog", "{tab}");
        let (first, last) = (group(tab).unwrap(), group(next).unwrap());
        let gap = last.y - (first.y + first.height);
        assert!(gap >= m::SECTION - 1.0, "{tab} has only {gap} points before {next}");
        if tab == "Watchdog" {
            assert!(nodes.iter().any(|n| n.role == "ComboBox" && n.value.as_deref() == Some("reader") && n.y >= last.y));
        }
    }
}

#[test]
fn watchdog_shows_a_decimal_only_for_half_minutes() {
    use olo_kit::{WindowOptions, lint::Lint};

    crate::test_language::in_language("de", || {
        let mut lint = Lint::new();
        let panel = panel::Panel::Performance;
        let (w, h) = panel.design();
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        crate::set_for_tests(crate::Prefs { settings: Some(Default::default()), ..crate::lint::fresh_prefs() });
        for (language, condition, expected) in [("de", "Stuck in a loop", "3 min"), ("de", "Leaking memory", "30 min"), ("de", "Leaving zombies", "2,5 min"), ("ru", "Leaking memory", "300 МБ")] {
            olo_kit::words::set(language);
            let nodes = lint.tree_after(
                &options,
                move |cx| PanelView::new(panel, Default::default(), cx),
                move |v, cx| {
                    let st = state_of(v).unwrap();
                    show_tab(st, "Watchdog");
                    st.reveal(Some(condition), None);
                    st.file.settings.as_mut().unwrap().thresholds.zombie_minutes = 2.5;
                    cx.notify();
                },
            );
            let shown: Vec<_> = nodes.iter().filter(|n| n.role == "Slider").filter_map(|n| n.value.as_deref()).collect();
            assert!(shown.contains(&expected), "{shown:?}");
            if language == "ru" {
                assert!(shown.contains(&"30 мин") && shown.contains(&"2,0 МБ/мин"), "{shown:?}");
            }
        }
    });
}

/// The panel's settings and the file under them: another program's change
/// stays, the panel's own is shown while it waits to be saved, and a file
/// that can't be read isn't written over.
#[test]
fn a_change_here_keeps_what_another_program_changed_meanwhile() {
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("performance.json");
    let (redraw, redrawn) = channel();
    let mut file = File::open(path.clone(), move || _ = redraw.send(()));
    // (Its own writes are heard by the file's watch too.)
    let until = |file: &mut File, why: &str, so: fn(&File) -> bool| {
        while !so(file) {
            redrawn.recv_timeout(HANG_GUARD).unwrap_or_else(|e| panic!("performance hang guard waiting for {why}: {e}"));
            file.follow();
        }
    };
    until(&mut file, "the first read", |file| file.settings.is_some());
    file.change(Arc::new(|s| s.background_nice = 12));
    until(&mut file, "the first change", |file| file.unsaved.is_empty());
    // Activity Monitor adds a program right after, and the panel changes
    // something else before it has heard of it.
    PerformanceSettings::change_in(&path, |s| s.background.push("train.py".into())).unwrap();
    file.change(Arc::new(|s| s.background_nice = 13));
    assert_eq!(file.settings.as_ref().unwrap().background_nice, 13, "shown at once");
    until(&mut file, "the second change", |file| file.unsaved.is_empty());
    for s in [file.settings.clone().unwrap(), PerformanceSettings::read_from(&path).unwrap()] {
        assert_eq!((s.background_nice, s.background.last().map(String::as_str)), (13, Some("train.py")));
    }
    // The list edited here from before that: only what was done to it.
    let before = PerformanceSettings::default().background;
    let text = [&before[1..], &["render.py".to_owned()]].concat().join(", ");
    file.change(ListEdit { before: before.clone(), text }.edit().unwrap());
    until(&mut file, "the list", |file| file.unsaved.is_empty());
    let now = PerformanceSettings::read_from(&path).unwrap().background;
    assert_eq!(now, [&before[1..], &["train.py".to_owned(), "render.py".to_owned()]].concat());
    // Damaged by hand: said, with no settings to show, and left for the
    // person to mend.
    std::fs::write(&path, "{ \"enabled\": tru").unwrap();
    file.change(Arc::new(|s| s.background_nice = 14));
    until(&mut file, "the damaged file", |file| file.trouble == Some(Trouble::Unreadable));
    assert!(file.settings.is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ \"enabled\": tru");
}

/// Whatever a program is called, the list's field shows it so that it is
/// read back whole: opened and closed, the field changes nothing, and what
/// is taken out of it is the one name.
#[test]
fn a_name_with_a_comma_stays_one_name_through_the_field() {
    let names: Vec<String> = ["cargo", "build,python3", " edge ", "say \"when\"", "\"", "python3"].map(str::to_owned).to_vec();
    let text = list_text(&names);
    assert_eq!(text, r#"cargo, "build,python3", " edge ", "say ""when""", """", python3"#);
    assert_eq!(names_in(&text), names);
    assert!(ListEdit { before: names.clone(), text: text.clone() }.edit().is_none(), "opened and closed");
    let edit = ListEdit { before: names.clone(), text: text.replace("\"build,python3\", ", "") }.edit().unwrap();
    let mut s = PerformanceSettings { background: names.clone(), ..Default::default() };
    edit(&mut s);
    assert_eq!(s.background, [&names[..1], &names[2..]].concat());
    // As people type one, a quote left open and one inside a word too.
    assert_eq!(names_in("go,  rustc ,, make,"), ["go", "rustc", "make"]);
    assert_eq!(names_in("\"go, 5\"disk, \"a\" b"), ["\"go", "5\"disk", "\"a\" b"]);
}

/// Where the kernel doesn't say which processors are online, the panel
/// still comes to show its settings.
#[test]
fn a_computer_whose_cores_arent_known_is_not_read_for_ever() {
    let shared = Mutex::new(Scheduler::default());
    assert!(look_at_cores(&shared, Vec::new()));
    assert!(shared.lock().unwrap().cores.is_some());
    assert!(!look_at_cores(&shared, Vec::new()), "read once");
}

/// The last core of all stays, whichever way its slider is taken to the
/// end: dragged past it, by Home from the keyboard, and by Home in the
/// control as an agent finds and focuses it. The panel shows and the file
/// has the same number each time.
#[ignore = "live: rendering, headless windows"]
#[test]
fn ui_lint_the_last_core_stays_whatever_moves_its_slider() {
    use olo_kit::{MouseButton, WindowCx, WindowHandle, WindowOptions, lint, point};

    const HANG_GUARD: Duration = Duration::from_secs(75);
    /// What `act` sends the window has reached it, and what it changed is
    /// saved and drawn.
    fn done(window: &WindowHandle<PanelView>, act: impl FnOnce(&mut WindowCx) -> Vec<Receiver<()>> + Send + 'static) {
        for reached in lint::drawn(window, act) {
            reached.recv_timeout(HANG_GUARD).unwrap();
        }
        lint::until_drawn(window, "the change to be saved", |v, _| state_of(v).unwrap().file.unsaved.is_empty());
    }
    /// The slider `name` as agents find it: which node, what it shows, and
    /// where it is.
    fn slider(cx: &mut WindowCx, name: &'static str) -> (usize, String, olo_kit::Bounds<olo_kit::Pixels>) {
        let nodes = cx.agent_nodes();
        let at = nodes.iter().position(|n| n.role == "Slider" && n.name.as_ref().is_some_and(|n| n.as_ref() == olo_kit::words::tr(name))).expect("the slider");
        (at, nodes[at].value.clone().unwrap_or_default().to_string(), nodes[at].bounds)
    }

    let _lint = lint::Lint::new();
    let panel = panel::Panel::Performance;
    crate::set_for_tests(crate::Prefs { settings: Some(Default::default()), ..crate::lint::fresh_prefs() });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("performance.json");
    let (w, h) = panel.design();
    let of = path.clone();
    let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| {
        let mut view = PanelView::new(panel, Default::default(), cx);
        let again = cx.invalidator();
        state_of(&mut view).unwrap().file = File::open(of.clone(), move || again.invalidate());
        view
    });
    // (The ThinkPad's cores: one of its four performance ones is kept.)
    for (name, there) in [("Efficiency cores", 12), ("Performance cores", 3)] {
        for way in ["dragged", "Home", "an agent"] {
            let efficiency = name == "Efficiency cores";
            PerformanceSettings::change_in(&path, |s| {
                (s.enabled, s.background_limit) = (true, true);
                let (two, none) = (olo_protocol::performance::Share::Count(2), olo_protocol::performance::Share::Count(0));
                (s.background_cores.performance, s.background_cores.efficiency) = if efficiency { (none, two) } else { (two, none) };
            })
            .unwrap();
            let two = move |v: &mut PanelView, _: &mut Cx<PanelView>| {
                let cores = state_of(v).unwrap().file.settings.as_ref().map(|s| s.background_cores).unwrap_or_default();
                (if efficiency { cores.efficiency } else { cores.performance }) == olo_protocol::performance::Share::Count(2)
            };
            lint::until_drawn(&window, "the two cores set", two);
            done(&window, move |cx| {
                let (at, shown, b) = slider(cx, name);
                assert_eq!(shown, olo_kit::tr!("{} of {}", 2, there).to_string());
                let thumb = point(b.left() + b.size.width * (2.0 / there as f32), b.bottom() - px(8.0));
                let past = point(b.left() - px(40.0), thumb.y);
                let press = |cx: &WindowCx| vec![cx.headless_move(thumb, None, Default::default()), cx.headless_button(thumb, MouseButton::Left, true)];
                match way {
                    "dragged" => {
                        [press(cx), vec![cx.headless_move(past, Some(MouseButton::Left), Default::default()), cx.headless_button(past, MouseButton::Left, false)]].into_iter().flatten().collect()
                    }
                    "Home" => [press(cx), vec![cx.headless_button(thumb, MouseButton::Left, false), cx.headless_key("home")]].into_iter().flatten().collect(),
                    _ => {
                        assert!(cx.focus_agent_node(at));
                        vec![cx.headless_key("home")]
                    }
                }
            });
            let shown = lint::drawn(&window, move |cx| slider(cx, name).1);
            assert_eq!(shown, olo_kit::tr!("{} of {}", 1, there).to_string(), "{name}, {way}");
            let saved = PerformanceSettings::read_from(&path).unwrap().background_cores;
            let (its, other) = if efficiency { (saved.efficiency, saved.performance) } else { (saved.performance, saved.efficiency) };
            assert_eq!((its, other), (olo_protocol::performance::Share::Count(1), olo_protocol::performance::Share::Count(0)), "{name}, {way}");
        }
    }
    window.close();
}

#[test]
fn the_core_note_agrees_with_the_performance_slider() {
    use olo_kit::{WindowOptions, lint::Lint};

    let mut lint = Lint::new();
    let panel = panel::Panel::Performance;
    let (w, h) = panel.design();
    let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
    let settings = olo_protocol::Settings { keep_core: true, ..Default::default() };
    crate::set_for_tests(crate::Prefs { settings: Some(settings.clone()), ..crate::lint::fresh_prefs() });
    for (kept, left, note) in [
        (2, 3, "Other programs can use these cores too. One more performance core is kept for the window server."),
        (15, 4, "Other programs can use these cores too. One more core is kept for the window server."),
    ] {
        let settings = settings.clone();
        let nodes = lint.tree_after(
            &options,
            move |cx| PanelView::new(panel, settings.clone(), cx),
            move |v, cx| {
                let st = state_of(v).unwrap();
                let s = st.file.settings.as_mut().unwrap();
                (s.enabled, s.background_limit) = (true, true);
                let mut sch = st.scheduler.lock().unwrap();
                sch.kept = Some(vec![kept]);
                sch.cores = Some(Arc::new([thinkpads_cores(&[]), thinkpads_cores(&[kept])]));
                drop(sch);
                cx.notify();
            },
        );
        let slider = nodes.iter().find(|n| n.role == "Slider" && n.name.as_deref() == Some(olo_kit::words::tr("Performance cores"))).unwrap();
        let shown = olo_kit::tr!("{} of {}", 0, left).to_string();
        assert_eq!(slider.value.as_deref(), Some(shown.as_str()));
        assert!(nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(olo_kit::words::tr(note))), "CPU {kept}: {note}");
    }
}

/// Search lists the core limit's sliders for every kind of core. Each leads
/// to one this computer has.
#[test]
fn search_leads_to_the_core_slider_this_computer_has() {
    use olo_kit::{WindowOptions, lint::Lint};

    let mut lint = Lint::new();
    let panel = panel::Panel::Performance;
    crate::set_for_tests(crate::Prefs { settings: Some(Default::default()), ..crate::lint::fresh_prefs() });
    let cores = |n: usize| (0..n).map(|c| vec![c]).collect::<Vec<_>>();
    let (two, same, one) = (thinkpads_cores(&[]), Cores { same: cores(8), ..Default::default() }, Cores { same: cores(1), ..Default::default() });
    for (here, leads) in [
        (two, [("Performance cores", "Performance cores"), ("Efficiency cores", "Efficiency cores"), ("Cores", "Performance cores")]),
        (same, [("Performance cores", "Cores"), ("Efficiency cores", "Cores"), ("Cores", "Cores")]),
        (one, [("Performance cores", "Lower background work"), ("Efficiency cores", "Lower background work"), ("Cores", "Lower background work")]),
    ] {
        let (tell, told) = channel();
        let nodes = lint.tree_after(
            &WindowOptions::new(panel.window_title(), panel.design().0, panel.design().1).fits_content(),
            move |cx| PanelView::new(panel, Default::default(), cx),
            move |v, cx| {
                let st = state_of(v).unwrap();
                let mut sch = st.scheduler.lock().unwrap();
                (sch.kept, sch.cores) = (None, Some(Arc::new([here.clone(), here])));
                drop(sch);
                tell.send(leads.map(|(name, _)| control_here(st, olo_kit::words::tr(name)))).unwrap();
                cx.notify();
            },
        );
        let expected = leads.map(|(_, leads)| olo_kit::words::tr(leads).to_owned());
        assert_eq!(told.recv().unwrap(), expected);
        for name in expected {
            assert!(nodes.iter().any(|n| matches!(n.role.as_str(), "Slider" | "CheckBox") && n.name.as_deref() == Some(name.as_str())), "{name} isn't there");
        }
    }
}

/// A file that can't be read: the two tabs of its settings show that and the
/// way to it, and no setting that would be made up.
#[test]
fn a_damaged_file_shows_the_way_to_it_and_no_settings() {
    use olo_kit::{WindowOptions, lint::Lint};

    let mut lint = Lint::new();
    let panel = panel::Panel::Performance;
    crate::set_for_tests(crate::Prefs { settings: Some(Default::default()), ..crate::lint::fresh_prefs() });
    // (Close is the panel's own, under every tab.)
    for (tab, buttons) in [("Supervisor", vec!["Show in Tracker", "Open Power", "Close"]), ("Watchdog", vec!["Show in Tracker", "Close"])] {
        let nodes = lint.tree_after(
            &WindowOptions::new(panel.window_title(), panel.design().0, panel.design().1).fits_content(),
            move |cx| PanelView::new(panel, Default::default(), cx),
            move |v, cx| {
                let st = state_of(v).unwrap();
                show_tab(st, tab);
                (st.file.settings, st.file.trouble) = (None, Some(Trouble::Unreadable));
                cx.notify();
            },
        );
        let shown: Vec<_> = nodes.iter().filter(|n| matches!(n.role.as_str(), "Button" | "CheckBox" | "Slider" | "ComboBox" | "TextInput")).filter_map(|n| n.name.clone()).collect();
        assert_eq!(shown, buttons.iter().map(|b| olo_kit::words::tr(b)).collect::<Vec<_>>(), "{tab}");
    }
}
