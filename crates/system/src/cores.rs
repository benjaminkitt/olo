//! A core kept for Olo's most important threads (Ben, 2026-11-15: "an
//! option -- enabled by default -- to reserve a cpu core just for olo's
//! most important threads"): app_server's loop (every input event, every
//! frame) and its input thread run there alone, and nothing else of the
//! person's does: builds, agents, browsers and services run on the other
//! cores. Realtime already puts those threads first wherever they wake;
//! the kept core is what they find free, at its full clock and with its
//! caches theirs, whatever else is running.
//!
//! Which one ([`kept`]): the fastest (ACPI CPPC's `highest_perf`, else the
//! highest clock), all of its hardware threads, never CPU 0 (the boot
//! processor, with the most of the kernel's own work), and only where at
//! least four are online. On the ThinkPad: CPU 2, the favoured P-core.
//!
//! How, with no privilege for the person's own programs: each thread's
//! CPU affinity, which a program's children inherit ([`sweep`], once
//! when it's turned on, of every thread of the person's: from then on
//! every program starts from a parent kept off it). Threads already
//! realtime are left as they are (PipeWire's, Olo's other realtime
//! threads: what they are for is never waiting), as is an affinity a
//! program chose for itself, unless it's the kept core alone: that's
//! inherited from a thread homed there. The homed threads' own children
//! would inherit the kept core alone (the kernel copies a thread's
//! affinity to the threads and programs it starts), so every program
//! app_server starts begins where the person's run ([`start_off`]), and
//! its other threads are swept off it as it goes. Before, Palette,
//! started by app_server, started Terminal, whose shells and every build
//! and agent in them ran on the kept core alone: one processor for all
//! of it, the desktop's own (Ben, 2026-11-15: "wait why is the shell
//! limited to one [cpu]???? that should never happen!"). The system's services (root's) through
//! systemd's own `CPUAffinity=` ([`SYSTEM_CONF`]: what systemd starts
//! inherits it) and a sweep of what runs already, which Olo Doctor does
//! as root. Affinity, not a cgroup's cpuset: Intel's low-power daemon
//! (intel_lpmd) moves the slices' cpusets itself, and the two combine
//! (a thread runs where both allow).
//!
//! Background programs are limited to some of the other cores by the same
//! means ([`Cores`], [`Limit`]): the supervisor sets each of their threads'
//! affinity (Preferences ▸ Performance ▸ Supervisor, "Limit background
//! programs to some of the cores"), and what they start inherits it. The
//! cores aren't reserved: every other program can use them too.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
};

use olo_protocol::performance::{BackgroundCores, Share};

use crate::background::{started_after, ticks};

/// Where the processors are described.
pub const CPU_DIR: &str = "/sys/devices/system/cpu";
/// systemd's drop-in for its own affinity, and every service's: written
/// by Olo Doctor (`olo-doctor --keep-core`).
pub const SYSTEM_CONF: &str = "/etc/systemd/system.conf.d/50-olo-kept-core.conf";
/// At least this many processors online for one to be kept.
pub const FEWEST: usize = 4;

/// A list of processors as the kernel and systemd write it ("0-1,3-15").
pub fn parse_list(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in text.trim().split([',', ' ']).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>())
                    && a <= b
                {
                    out.extend(a..=b);
                }
            }
            None => out.extend(part.parse::<usize>().ok()),
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// `cpus` (sorted) as the kernel writes a list: runs as ranges.
pub fn format_list(cpus: &[usize]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < cpus.len() {
        let mut j = i;
        while j + 1 < cpus.len() && cpus[j + 1] == cpus[j] + 1 {
            j += 1;
        }
        parts.push(if i == j { cpus[i].to_string() } else { format!("{}-{}", cpus[i], cpus[j]) });
        i = j + 1;
    }
    parts.join(",")
}

/// The processors online, from `dir` (`CPU_DIR`, or a test's tree).
pub fn online_in(dir: &Path) -> Vec<usize> {
    std::fs::read_to_string(dir.join("online")).map(|t| parse_list(&t)).unwrap_or_default()
}

pub fn online() -> Vec<usize> {
    online_in(&cpu_dir())
}

/// Where this computer's processors are described: `CPU_DIR`, or in the
/// copy of another computer's `/sys/devices` that `OLO_SYS_DEVICES` names
/// (tests, and pictures of windows on a computer with two kinds of core).
fn cpu_dir() -> PathBuf {
    std::env::var_os("OLO_SYS_DEVICES").map_or_else(|| PathBuf::from(CPU_DIR), |devices| PathBuf::from(devices).join("system/cpu"))
}

fn read_u64(path: PathBuf) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// How fast processor `cpu` can go: CPPC's highest performance (what
/// Intel's favoured cores are told apart by), else its highest clock.
fn speed(dir: &Path, cpu: usize) -> (u64, u64) {
    let at = dir.join(format!("cpu{cpu}"));
    (read_u64(at.join("acpi_cppc/highest_perf")).unwrap_or(0), read_u64(at.join("cpufreq/cpuinfo_max_freq")).unwrap_or(0))
}

/// The processors kept, from `dir`: the fastest core's hardware threads
/// (ties: the highest numbered), never one with CPU 0; None with fewer
/// than [`FEWEST`] online. `OLO_KEPT_CORE` (a list) chooses instead.
pub fn kept_in(dir: &Path) -> Option<Vec<usize>> {
    kept_among(dir, &online_in(dir))
}

fn kept_among(dir: &Path, online: &[usize]) -> Option<Vec<usize>> {
    if online.len() < FEWEST {
        return None;
    }
    if let Ok(chosen) = std::env::var("OLO_KEPT_CORE") {
        let chosen: Vec<usize> = parse_list(&chosen).into_iter().filter(|c| online.contains(c) && *c != 0).collect();
        return (!chosen.is_empty() && chosen.len() < online.len()).then_some(chosen);
    }
    let mut best: Option<((u64, u64), Vec<usize>)> = None;
    for &cpu in online {
        let siblings = std::fs::read_to_string(dir.join(format!("cpu{cpu}/topology/thread_siblings_list"))).map(|t| parse_list(&t)).unwrap_or_else(|_| vec![cpu]);
        let siblings: Vec<usize> = siblings.into_iter().filter(|s| online.contains(s)).collect();
        // (Each core once: from its first thread.)
        if siblings.first() != Some(&cpu) || siblings.contains(&0) {
            continue;
        }
        let fastest = siblings.iter().map(|&s| speed(dir, s)).max().unwrap_or_default();
        if best.as_ref().is_none_or(|(b, _)| fastest >= *b) {
            best = Some((fastest, siblings));
        }
    }
    best.map(|(_, cpus)| cpus).filter(|c| c.len() < online.len())
}

pub fn kept() -> Option<Vec<usize>> {
    kept_in(&cpu_dir())
}

/// `cpus` by the numbers Activity Monitor has for them: the kernel counts
/// processors from 0 and Activity Monitor from 1.
pub fn activity_numbers(cpus: &[usize]) -> Vec<usize> {
    cpus.iter().map(|c| c + 1).collect()
}

/// `cpus` by the names Activity Monitor has for them, for a log or a
/// command's output (a window puts [`activity_numbers`] in the person's
/// language): "CPU 3", "CPUs 4 and 8", "CPUs 5-16".
pub fn activity_names(cpus: &[usize]) -> String {
    let shown = activity_numbers(cpus);
    match shown.as_slice() {
        [one] => format!("CPU {one}"),
        [a, b] => format!("CPUs {a} and {b}"),
        _ => format!("CPUs {}", format_list(&shown).replace(',', ", ")),
    }
}

/// One core: its hardware threads.
pub type Core = Vec<usize>;

/// The cores programs may use (those online but the kept one), by kind,
/// each kind in the order background programs are given them: the slowest
/// first; of equal ones, all that share a cache before the next; then the
/// highest numbered, so that CPU 0, with the most of the kernel's own
/// work, comes last.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cores {
    pub performance: Vec<Core>,
    pub efficiency: Vec<Core>,
    /// All of them, on a computer with one kind of core, or that doesn't
    /// say (then the other two are empty).
    pub same: Vec<Core>,
}

/// The kinds of core ([`Cores`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Performance,
    Efficiency,
    Same,
}

/// How many cores of each kind background programs get.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Taken {
    pub performance: usize,
    pub efficiency: usize,
    pub same: usize,
}

impl Cores {
    /// Use one reading of the online list for the reserved core and the
    /// processors left to background work. A CPU can go offline between reads.
    pub fn for_online(online: &[usize], keep: bool) -> (Vec<usize>, Cores) {
        let cpu = cpu_dir();
        let devices = cpu.ancestors().nth(2).unwrap_or(Path::new("/sys/devices"));
        let kept = if keep { kept_among(&cpu, online).unwrap_or_default() } else { Vec::new() };
        let cores = Self::read_online(devices, &kept, online, &amd_types);
        (kept, cores)
    }

    /// This computer's, with `kept` kept.
    pub fn now(kept: &[usize]) -> Cores {
        let cpu = cpu_dir();
        let devices = cpu.ancestors().nth(2).unwrap_or(Path::new("/sys/devices"));
        Cores::read(devices, kept, &amd_types)
    }

    /// Those that `devices` (`/sys/devices`, or a copy of another
    /// computer's) describes. `amd_types` says each processor's type by
    /// AMD's own instruction, which no file has.
    pub fn read(devices: &Path, kept: &[usize], amd_types: &dyn Fn(&[usize]) -> Option<Vec<u32>>) -> Cores {
        Self::read_online(devices, kept, &online_in(&devices.join("system/cpu")), amd_types)
    }

    fn read_online(devices: &Path, kept: &[usize], online: &[usize], amd_types: &dyn Fn(&[usize]) -> Option<Vec<u32>>) -> Cores {
        let cpu = devices.join("system/cpu");
        let fast = performance_cpus(devices, &cpu, online, amd_types).filter(|fast| !fast.is_empty() && fast.len() < online.len());
        let mut cores: Vec<Core> = Vec::new();
        for &c in online.iter().filter(|c| !kept.contains(c)) {
            let siblings = std::fs::read_to_string(cpu.join(format!("cpu{c}/topology/thread_siblings_list"))).map(|t| parse_list(&t)).unwrap_or_default();
            // (Each core once: from its first thread.)
            let threads: Core = online.iter().copied().filter(|s| !kept.contains(s) && (*s == c || siblings.contains(s))).collect();
            if threads.first() == Some(&c) {
                cores.push(threads);
            }
        }
        cores.sort_by_cached_key(|core| {
            let speed = core.iter().map(|&c| (speed(&cpu, c).0, read_u64(cpu.join(format!("cpu{c}/cpu_capacity"))), speed(&cpu, c).1)).max();
            (speed, Reverse(shared_cache(&cpu, core[0])), Reverse(core[0]))
        });
        match fast {
            None => Cores { same: cores, ..Cores::default() },
            Some(fast) => {
                let (performance, efficiency) = cores.into_iter().partition(|core| core.iter().any(|c| fast.contains(c)));
                Cores { performance, efficiency, same: Vec::new() }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.performance.len() + self.efficiency.len() + self.same.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn of(&self, kind: Kind) -> &[Core] {
        match kind {
            Kind::Performance => &self.performance,
            Kind::Efficiency => &self.efficiency,
            Kind::Same => &self.same,
        }
    }

    /// `n` cores of `kind` chosen in `want`; every one there is stays
    /// every one when there are more. The last core of all can't be taken
    /// away (one is left), and the other kind's stays as it was.
    pub fn choose(&self, want: &mut BackgroundCores, kind: Kind, n: usize) {
        let there = self.of(kind).len();
        let share = |n: usize, there: usize| if n >= there { Share::All } else { Share::Count(n as u32) };
        let taken = self.taken(want);
        let (other, left, all) = match kind {
            Kind::Performance => (Some(&mut want.efficiency), taken.efficiency, self.efficiency.len()),
            Kind::Efficiency => (Some(&mut want.performance), taken.performance, self.performance.len()),
            Kind::Same => (None, 0, 0),
        };
        // (Where the file says none at all, one is what there is.)
        if let Some(other) = other
            && other.of(all) != left
        {
            *other = share(left, all);
        }
        let n = share(n.max(usize::from(left == 0)), there);
        match kind {
            Kind::Performance => want.performance = n,
            Kind::Efficiency => want.efficiency = n,
            Kind::Same => want.same = Some(n),
        }
    }

    /// How many of each kind `want` comes to here: no more than there are,
    /// and never none in all (the slowest, where the settings say none).
    pub fn taken(&self, want: &BackgroundCores) -> Taken {
        let (performance, efficiency, same) = (self.performance.len(), self.efficiency.len(), self.same.len());
        // (Three quarters, and not all of a few: a limit just turned on
        // leaves something out wherever it can.)
        let as_it_comes = (same * 3).div_ceil(4).min(same.saturating_sub(1));
        let mut taken = Taken { performance: want.performance.of(performance), efficiency: want.efficiency.of(efficiency), same: want.same.map_or(as_it_comes, |s| s.of(same)) };
        if taken == Taken::default() {
            match (same, efficiency) {
                (1.., _) => taken.same = 1,
                (0, 1..) => taken.efficiency = 1,
                (0, 0) => taken.performance = performance.min(1),
            }
        }
        taken
    }

    /// The processors background programs get by `want`; None where that
    /// is every one there is, which is no limit.
    pub fn chosen(&self, want: &BackgroundCores) -> Option<Vec<usize>> {
        let taken = self.taken(want);
        if taken.performance + taken.efficiency + taken.same >= self.len() {
            return None;
        }
        let of = |cores: &[Core], n: usize| cores[..n].concat();
        let mut cpus = [of(&self.performance, taken.performance), of(&self.efficiency, taken.efficiency), of(&self.same, taken.same)].concat();
        cpus.sort_unstable();
        Some(cpus)
    }
}

/// The first processor of those `cpu` shares its last cache with (its
/// own number where it shares none).
fn shared_cache(dir: &Path, cpu: usize) -> usize {
    let caches = dir.join(format!("cpu{cpu}/cache"));
    (0..8)
        .map(|n| caches.join(format!("index{n}")))
        .find(|at| read_u64(at.join("level")) == Some(3))
        .and_then(|at| parse_list(&std::fs::read_to_string(at.join("shared_cpu_list")).ok()?).first().copied())
        .unwrap_or(cpu)
}

/// The processors that are performance cores, where the computer says it
/// has more than one kind. Never told by speed: cores of one kind differ a
/// little (CPU 2 on the ThinkPad is 53 where the other three are 52), and
/// a guess would split them.
fn performance_cpus(devices: &Path, dir: &Path, online: &[usize], amd_types: &dyn Fn(&[usize]) -> Option<Vec<u32>>) -> Option<Vec<usize>> {
    // Intel's: a list for each kind, `cpu_core` and the others beside it
    // (`cpu_atom`, `cpu_lowpower`).
    let list = |name: &str| std::fs::read_to_string(devices.join(name).join("cpus")).map(|t| parse_list(&t)).unwrap_or_default();
    let core = list("cpu_core");
    if !core.is_empty() {
        return Some(online.iter().copied().filter(|c| core.contains(c)).collect());
    }
    // ARM's: each processor's model, the one with the least capacity being
    // the efficiency cores'. (Its maker and part alone: two of one model
    // may be of different revisions.) Two models of the least capacity
    // don't say which that is: all are taken to be of one kind.
    let hex = |path: PathBuf| u64::from_str_radix(std::fs::read_to_string(path).ok()?.trim().trim_start_matches("0x"), 16).ok();
    let model = |c: usize| {
        let at = dir.join(format!("cpu{c}"));
        Some((hex(at.join("regs/identification/midr_el1"))? & 0xff00_fff0, read_u64(at.join("cpu_capacity"))?))
    };
    if let Some(models) = online.iter().map(|&c| model(c)).collect::<Option<Vec<_>>>()
        && let Some(&(slowest, least)) = models.iter().min_by_key(|(_, capacity)| capacity)
    {
        if models.iter().any(|&(model, capacity)| capacity == least && model != slowest) {
            return None;
        }
        return Some(online.iter().zip(&models).filter(|(_, (m, _))| *m != slowest).map(|(c, _)| *c).collect());
    }
    // AMD's: type 0 is a performance core.
    let types = amd_types(online)?;
    Some(online.iter().zip(types).filter(|(_, t)| *t == 0).map(|(c, _)| *c).collect())
}

/// Each of `online`'s core type as AMD's processors say it (CPUID leaf
/// 0x80000026, which answers for the processor it is asked on: a thread
/// goes to each in turn). None where they are all of one, or can't be
/// asked. Asked once: it doesn't change while the computer runs.
#[cfg(target_arch = "x86_64")]
fn amd_types(online: &[usize]) -> Option<Vec<u32>> {
    use std::{
        arch::x86_64::{__cpuid, __cpuid_count},
        collections::HashMap,
        sync::Mutex,
    };
    const TOPOLOGY: u32 = 0x8000_0026;
    /// In its EAX: this computer's cores aren't all of one type.
    const MIXED: u32 = 1 << 30;
    static ASKED: Mutex<Option<HashMap<usize, u32>>> = Mutex::new(None);
    if std::env::var_os("OLO_SYS_DEVICES").is_some() || __cpuid(0x8000_0000).eax < TOPOLOGY || __cpuid_count(TOPOLOGY, 0).eax & MIXED == 0 {
        return None;
    }
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    let known = asked.get_or_insert_default();
    let new: Vec<usize> = online.iter().copied().filter(|c| !known.contains_key(c)).collect();
    if !new.is_empty() {
        let ask = move || new.into_iter().filter_map(|c| set_affinity(0, &[c]).ok().map(|()| (c, __cpuid_count(TOPOLOGY, 0).ebx >> 28))).collect::<Vec<_>>();
        known.extend(std::thread::Builder::new().name("core types".into()).spawn(ask).ok()?.join().ok()?);
    }
    online.iter().map(|c| known.get(c).copied()).collect()
}

#[cfg(not(target_arch = "x86_64"))]
fn amd_types(_: &[usize]) -> Option<Vec<u32>> {
    None
}

/// The threads of a limited program that had processors of their own
/// before, and which: those the limit cut, and those already inside it,
/// which are where they were (known, so that none is taken for one that
/// was cut).
pub type Own = BTreeMap<i32, Vec<usize>>;

/// The record of what the core limit did to one program, kept as long as any
/// of it is there. Each program has its own, so a thread that couldn't be
/// moved for a while is still known, however many limits there have been
/// since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Held {
    /// The limits its threads are at, each as it was set, the newest first.
    /// More than one only where a thread couldn't be moved to the next; none
    /// where nothing was done to it.
    pub to: Vec<Vec<usize>>,
    /// Processors that its threads may have lost since they were set to
    /// those: ones kept for the window server since, and ones that were
    /// offline as that changed.
    pub less: Vec<usize>,
    /// What its threads had chosen for themselves.
    pub own: Own,
    /// What was chosen besides, by threads that have ended and by the
    /// program that started this one. A thread that isn't known here may have
    /// been born with that, cut by a limit.
    pub born: Vec<Vec<usize>>,
    /// Some thread of it, or of the program that started it, had chosen
    /// nothing.
    pub none: bool,
    /// The threads that were at a limit before anybody had a record of them,
    /// and what each ran on. It isn't known whether they had chosen anything,
    /// so they are taken not to have, until a record says more
    /// ([`Held::add`]).
    pub found: Own,
    /// The threads that run where they chose to: no limit has moved them, or
    /// they have their own processors back.
    pub back: BTreeSet<i32>,
    /// Every thread does, since then: when giving them theirs back began and
    /// was over ([`ticks`]). The rest still says what was
    /// done until then.
    pub over: Option<(u64, u64)>,
    /// The limits that its threads were at before and aren't any more, the
    /// last one left at the end. What the program started until then may
    /// still be there.
    pub past: Vec<Past>,
}

/// A limit that a program's threads were at before.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Past {
    pub to: Vec<usize>,
    /// What they may have lost of it ([`Held::less`]).
    pub less: Vec<usize>,
    /// When the last of them left it ([`ticks`]).
    pub until: u64,
}

/// How many choices of threads that have ended are remembered
/// ([`Held::born`]).
const CHOICES_KEPT: usize = 64;

/// What threads set to one of `limits` may have lost since, where `kept` is
/// kept for the window server and `online` is there: threads are moved off a
/// kept core, and what is offline just then goes with it.
fn lost(limits: &[Vec<usize>], kept: &[usize], online: &[usize]) -> impl Iterator<Item = usize> {
    limits.iter().filter(|to| to.iter().any(|c| kept.contains(c))).flatten().copied().filter(|c| kept.contains(c) || !online.contains(c))
}

/// Adds those of `more` to `cpus` that aren't there.
fn add_to(cpus: &mut Vec<usize>, more: impl IntoIterator<Item = usize>) {
    for c in more {
        if !cpus.contains(&c) {
            cpus.push(c);
        }
    }
}

impl Held {
    /// Whether any thread is at a limit.
    pub fn any(&self) -> bool {
        self.over.is_none() && !self.to.is_empty()
    }

    /// The limit is `next` from now on. Where another core is kept for the
    /// window server, the threads at an earlier limit are moved off it too.
    pub fn follow(&mut self, next: &Limit) {
        add_to(&mut self.less, lost(&self.to, &next.kept, &next.online).collect::<Vec<_>>());
        for past in &mut self.past {
            add_to(&mut past.less, lost(std::slice::from_ref(&past.to), &next.kept, &next.online).collect::<Vec<_>>());
        }
    }

    /// No thread is at the limit `to` any more, since `until`.
    fn left(&mut self, to: Vec<usize>, until: u64) {
        let less = self.less.iter().copied().filter(|c| to.contains(c)).collect();
        self.past.retain(|past| past.to != to);
        self.past.push(Past { to, less, until });
        if self.past.len() > EARLIER_KEPT {
            self.past.remove(0);
        }
    }

    /// The record of a program that is limited again after all its threads
    /// had theirs back: only the limits it was at until then are left of this
    /// one.
    fn begun_again(&self) -> Held {
        let mut again = Held { less: self.less.clone(), past: self.past.clone(), ..Default::default() };
        if let Some((_, until)) = self.over {
            for to in &self.to {
                again.left(to.clone(), until);
            }
        }
        again.less.clear();
        again
    }

    /// Whether some thread is taken to have chosen nothing.
    fn some_chose_nothing(&self) -> bool {
        self.none || !self.found.is_empty()
    }

    /// The record of a program whose threads all run where they chose to:
    /// nothing is left of what a limit did to it, or to the program that
    /// started it.
    pub fn nothing_left() -> Held {
        Held { over: Some((0, 0)), ..Default::default() }
    }

    /// What a thread that isn't known here may have been born with: every
    /// choice there was.
    fn choices(&self) -> Vec<Vec<usize>> {
        let mut choices: Vec<Vec<usize>> = self.own.values().chain(&self.born).cloned().collect();
        choices.sort_unstable();
        choices.dedup();
        choices
    }

    /// Thread `tid` has chosen `own` (None: nothing).
    fn chose(&mut self, tid: i32, own: Option<Vec<usize>>) {
        self.none |= own.is_none();
        self.found.remove(&tid);
        let before = match own.clone() {
            Some(own) => self.own.insert(tid, own),
            None => self.own.remove(&tid),
        };
        self.remember(before.filter(|before| Some(before) != own.as_ref()));
    }

    /// Thread `tid` was found at a limit, on `now`, and nobody knows whether
    /// it had chosen anything.
    fn found_at(&mut self, tid: i32, now: &[usize]) {
        let before = self.own.remove(&tid);
        self.remember(before);
        self.found.entry(tid).or_insert_with(|| now.to_vec());
    }

    /// Remembers a choice that is no thread's any more.
    fn remember(&mut self, choice: Option<Vec<usize>>) {
        if let Some(choice) = choice
            && !self.born.contains(&choice)
        {
            self.born.push(choice);
            if self.born.len() > CHOICES_KEPT {
                self.born.remove(0);
            }
        }
    }

    /// Takes the threads of process `pid` out that are seen to have ended,
    /// but for what they had chosen. (`listed`: those that were there just
    /// now. A listing cut short, or one that couldn't be made, says nothing
    /// of those it leaves out.) The number of one may be another thread's
    /// before long.
    fn forget_ended(&mut self, pid: i32, listed: &HashSet<i32>) {
        let ended = |tid: &i32| !listed.contains(tid) && thread_gone(pid, *tid);
        self.back.retain(|tid| !ended(tid));
        for tid in self.own.keys().copied().filter(ended).collect::<Vec<_>>() {
            let choice = self.own.remove(&tid);
            self.remember(choice);
        }
        // (One of these stays, which says that there were any.)
        for tid in self.found.keys().copied().filter(ended).collect::<Vec<_>>() {
            if self.found.len() > 1 {
                self.found.remove(&tid);
            }
        }
    }

    /// Adds what was done to the program, process `pid`, as it started
    /// (`first`), by a thread that didn't know of this record. (Where both
    /// say what a thread chose, the wider choice is right, since the other
    /// saw it cut already. A thread that isn't known here may have been born
    /// with another thread's choice, cut by a limit: then it gets that whole
    /// choice. One that ran where it chose to has been limited again, and
    /// what the other saw was its choice, even where that is all of a limit.
    /// For any other, the other can't say that it chose nothing because it
    /// found it at a limit.)
    pub fn add(&mut self, pid: i32, mut first: Held) {
        if !first.any() {
            return;
        }
        if !self.any() {
            let chosen = |tid: &i32| self.over.is_some() || self.back.contains(tid);
            for (tid, now) in first.found.clone().into_iter().filter(|(tid, _)| chosen(tid)) {
                first.chose(tid, Some(now));
            }
            first.past = self.begun_again().past;
            *self = first;
            return;
        }
        for tid in self.back.difference(&first.back).copied().filter(|tid| !thread_gone(pid, *tid)).collect::<Vec<_>>() {
            self.back.remove(&tid);
            self.chose(tid, first.own.get(&tid).or_else(|| first.found.get(&tid)).cloned());
        }
        let choices = self.choices();
        for (tid, own) in first.own {
            let left_of = |its: &&Vec<usize>| self.to.iter().chain(&first.to).any(|to| Limit::cut(to, its) == own);
            let known = match self.own.get(&tid) {
                Some(known) => Some(known),
                None if choices.contains(&own) => None,
                None => choices.iter().find(left_of),
            };
            let own = known.filter(|known| known.len() > own.len()).cloned().unwrap_or(own);
            self.found.remove(&tid);
            self.own.insert(tid, own);
        }
        for choice in first.born {
            self.remember(Some(choice));
        }
        self.none |= first.none;
        for to in first.to {
            if !self.to.contains(&to) {
                self.to.push(to);
            }
        }
        add_to(&mut self.less, first.less);
    }
}

/// How many sets of processors from limits before this one are looked
/// for ([`Limit::earlier`]).
const EARLIER_KEPT: usize = 16;

/// Where background programs are held, and what the rest of the person's
/// programs run on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Limit {
    /// The processors they may use; empty while there is no limit.
    pub to: Vec<usize>,
    /// Where a program with no limit runs.
    pub free: Vec<usize>,
    /// Where their group lets programs run now (`plain`): Intel's
    /// low-power daemon moves it, and what a thread was set to is seen
    /// through it.
    pub plain: Vec<usize>,
    /// Every processor online.
    pub online: Vec<usize>,
    /// The core kept for the window server: nothing is given back to it.
    pub kept: Vec<usize>,
    /// Limits before this one, which some threads may still have, each as it
    /// was. (Of programs nobody has a record of: [`Held`].)
    pub earlier: Vec<Vec<usize>>,
    /// What those threads may have lost since ([`Held::less`]).
    pub less: Vec<usize>,
}

/// What a thread has of the processors it may run on.
enum Has {
    /// They are its own choice.
    Its,
    /// They are what a limit left it: of what it had chosen, if it had.
    Limited(Option<Vec<usize>>),
}

/// What is known of a thread besides where it may run now.
struct Known<'a> {
    /// It runs where it chose to.
    back: bool,
    /// What it had chosen.
    own: Option<&'a Vec<usize>>,
    /// What it may have been born with, and whether that may be nothing.
    choices: &'a [Vec<usize>],
    none: bool,
    /// The limits it may be at, and what it may have lost since.
    limits: &'a [Vec<usize>],
    less: &'a [usize],
}

impl Limit {
    /// The limit that follows this one: `to` (None: no limit any more),
    /// where the processors `online` are there, `kept` of them kept, and
    /// `plain` those the person's group allows. Where threads may still be
    /// from before goes with it.
    pub fn then(&self, to: Option<Vec<usize>>, kept: &[usize], online: Vec<usize>, plain: Vec<usize>) -> Limit {
        let (to, free) = (to.unwrap_or_default(), others(&online, kept));
        let mut earlier: Vec<Vec<usize>> = Vec::new();
        for was in std::iter::once(&self.to).chain(&self.earlier) {
            if !was.is_empty() && *was != to && !earlier.contains(was) {
                earlier.push(was.clone());
            }
        }
        earlier.truncate(EARLIER_KEPT);
        let mut less = self.less.clone();
        add_to(&mut less, lost(&earlier, kept, &online));
        less.retain(|c| earlier.iter().any(|was| was.contains(c)));
        Limit { to, free, plain, online, kept: kept.to_vec(), earlier, less }
    }

    /// Whether a thread that may run on `now` was set to `cpus`: it has all
    /// of those, but for ones that are offline and ones it may have lost
    /// since (`less`).
    fn set_to(&self, now: &[usize], cpus: &[usize], less: &[usize]) -> bool {
        now.iter().all(|c| cpus.contains(c)) && cpus.iter().all(|c| now.contains(c) || less.contains(c) || !self.online.contains(c))
    }

    /// [`Limit::set_to`], or as that is seen while the person's group allows
    /// only some processors.
    fn is(&self, now: &[usize], cpus: &[usize], less: &[usize]) -> bool {
        let seen = || cpus.iter().copied().filter(|c| self.plain.contains(c)).collect::<Vec<_>>();
        self.set_to(now, cpus, less) || self.plain.len() < self.online.len() && self.set_to(now, &seen(), less)
    }

    /// What a thread that chose `own` gets under the limit `to`: its
    /// choice, less what the limit leaves out; the limit where the two
    /// have nothing in common.
    fn cut(to: &[usize], own: &[usize]) -> Vec<usize> {
        let both: Vec<usize> = own.iter().copied().filter(|c| to.contains(c)).collect();
        if both.is_empty() { to.to_vec() } else { both }
    }

    /// Whether a program with no limit runs on `now`.
    fn unlimited(&self, now: &[usize]) -> bool {
        [&self.free, &self.online, &self.plain].into_iter().any(|set| set == now)
    }

    /// The limits a thread of the program whose record is `held` may be at:
    /// this one and its record's. Where there is no record, nobody knows
    /// whether something limited it, and those before this one count too.
    fn limits(&self, held: &Held) -> Vec<Vec<usize>> {
        let earlier = if *held == Held::default() { &self.earlier[..] } else { &[] };
        let mut limits: Vec<Vec<usize>> = Vec::new();
        for to in std::iter::once(&self.to).chain(&held.to).chain(earlier) {
            if !to.is_empty() && !limits.contains(to) {
                limits.push(to.clone());
            }
        }
        limits
    }

    /// The record for process `pid` that started at `start` and that nobody
    /// has looked at, started by process `parent` whose record is `by`. If
    /// that one was limited then, this one may be at any limit that one was
    /// at, also one that it has left since, and its threads may have been
    /// born with that one's choices.
    pub fn born(by: &Held, parent: i32, pid: i32, start: u64) -> Held {
        if *by == Held::default() {
            Held::default()
        } else {
            let mut held = Held { none: by.some_chose_nothing(), ..Default::default() };
            // Prefer the parent's own choice, then live threads and then
            // recent choices. Keep the strongest candidates at the end,
            // where remember() will retain them longest.
            for choice in by.own.get(&parent).into_iter().chain(by.own.values()).chain(by.born.iter().rev()) {
                if !held.born.contains(choice) {
                    held.born.push(choice.clone());
                    if held.born.len() == CHOICES_KEPT {
                        break;
                    }
                }
            }
            held.born.reverse();
            if !by.over.is_some_and(|over| started_after(over, start, || runs_as(parent, pid))) {
                (held.to, held.less) = (by.to.clone(), by.less.clone());
            }
            for past in by.past.iter().rev().filter(|past| start <= past.until) {
                if !held.to.contains(&past.to) {
                    held.to.push(past.to.clone());
                }
                add_to(&mut held.less, past.less.iter().copied());
            }
            if held.to.is_empty() { Held::nothing_left() } else { held }
        }
    }

    /// The record for a program that nobody knows anything of: it may be at
    /// any limit.
    pub fn left_behind(&self) -> Held {
        Held { to: self.limits(&Held::default()), less: self.less.clone(), ..Default::default() }
    }

    /// What a thread that may run on `now` has.
    fn has_now(&self, now: &[usize], known: &Known) -> Has {
        if known.back {
            return Has::Its;
        }
        let cut = |own: &&Vec<usize>| known.limits.iter().any(|to| self.is(now, &Limit::cut(to, own), known.less));
        // Its own choice first, as one limit or another cut it.
        if let Some(own) = known.own.filter(cut) {
            return Has::Limited(Some(own.clone()));
        }
        // (At a limit exactly, it is taken for one that chose nothing where
        // there was such a thread: what another chose, cut, may look the
        // same.)
        let at = known.limits.iter().any(|to| self.is(now, to, known.less));
        if at && known.none {
            return Has::Limited(None);
        }
        // (One that has exactly what another of them chose has that: it was
        // never cut. Where two choices look the same, it gets the wider.)
        let own = known.choices.iter().filter(cut).max_by_key(|own| (own.as_slice() == now, own.len()));
        if at || own.is_some() { Has::Limited(own.cloned()) } else { Has::Its }
    }

    /// Where a thread that may run on `now` and has that as `has` says is to
    /// run instead, if anywhere, and the choice of its own to remember.
    fn held(&self, now: &[usize], has: &Has) -> (Option<Vec<usize>>, Option<Vec<usize>>) {
        let (to, own) = match has {
            Has::Its if [&self.free, &self.online, &self.plain].into_iter().any(|set| self.is(now, set, &[])) => return (Some(self.to.clone()), None),
            Has::Its => {
                let to = Limit::cut(&self.to, now);
                return ((now != to).then_some(to), Some(now.to_vec()));
            }
            Has::Limited(Some(own)) => (Limit::cut(&self.to, own), Some(own.clone())),
            Has::Limited(None) => (self.to.clone(), None),
        };
        ((!self.is(now, &to, &[])).then_some(to), own)
    }

    /// Hold every thread of `pid` to the limit: those that aren't (new
    /// ones, one that widened itself again) set to it, a stricter choice
    /// of a thread's own left, and one that reaches past it cut. `held` is
    /// the program's record: which limits its threads are at then, this one
    /// only if one of them is, and what they had chosen. Realtime threads
    /// are never touched. How many threads were set, and how many the
    /// kernel refused.
    pub fn hold(&self, pid: i32, held: &mut Held) -> Swept {
        let mut swept = Swept::default();
        // (The record of a program whose threads all ran where they chose to,
        // up to now.)
        let over = held.over.is_some().then(|| {
            let again = held.begun_again();
            std::mem::replace(held, again)
        });
        let limits = if over.is_some() { vec![self.to.clone()] } else { self.limits(held) };
        // (What is known of where they were: by this record, or of any
        // program that has none.)
        let was_at = held.to.clone();
        let before = if over.is_none() && *held == Held::default() {
            held.less.clone_from(&self.less);
            self.earlier.clone()
        } else {
            was_at.clone()
        };
        let (choices, none) = (held.choices(), held.some_chose_nothing());
        let mut at: Vec<Vec<usize>> = Vec::new();
        // (Whether it is known where each thread is, and each is where this
        // limit puts it.)
        let (mut known, mut there) = (true, true);
        let (listed, all) = each_thread(pid, |tid, new| {
            // Those that were there before any was moved run where they chose
            // to. That is noted first, because one that can't be moved or
            // read now is known by it later.
            if over.is_some() && !new {
                held.back.insert(tid);
            }
            let now = match affinity_of(tid) {
                Ok(now) => now,
                Err(e) => {
                    known &= gone(&e);
                    return false;
                }
            };
            // (One started since the first listing may have been born with
            // what was found out in this pass.)
            let (choices, none) = if new { (&held.choices(), held.some_chose_nothing()) } else { (&choices, none) };
            let has = self.has_now(&now, &Known { back: held.back.contains(&tid), own: held.own.get(&tid), choices, none, limits: &limits, less: &held.less });
            let (to, choice) = self.held(&now, &has);
            // (At a limit already, by nobody's record.)
            let found = matches!(has, Has::Limited(None)) && !held.none;
            let mut set = false;
            if let Some(to) = to {
                let refused = realtime(tid)
                    || match set_affinity(tid, &to) {
                        Ok(()) => {
                            (swept.threads, set) = (swept.threads + 1, true);
                            false
                        }
                        Err(e) if gone(&e) => return false,
                        // (Nothing its group allows is in the limit: looked
                        // at again at the next look.)
                        Err(_) => {
                            swept.failed += 1;
                            true
                        }
                    };
                if refused {
                    there = false;
                    // It stays where it is, by its own choice or at an
                    // earlier limit.
                    match has {
                        Has::Its => {
                            held.back.insert(tid);
                        }
                        Has::Limited(own) => {
                            let to = limits.iter().find(|to| self.is(&now, &own.as_ref().map_or_else(|| to.to_vec(), |own| Limit::cut(to, own)), &held.less));
                            at.extend(to.filter(|to| !at.contains(to)).cloned());
                            if found { held.found_at(tid, &now) } else { held.chose(tid, own) }
                        }
                    }
                    return false;
                }
            }
            if !at.contains(&self.to) {
                at.push(self.to.clone());
            }
            held.back.remove(&tid);
            if found {
                held.found_at(tid, &now)
            } else {
                held.chose(tid, choice)
            }
            set
        });
        if let Some(over) = over
            && listed.is_empty()
        {
            // (None could be listed, so nothing was done.)
            *held = over;
            swept.failed += usize::from(!all);
            return swept;
        }
        held.forget_ended(pid, &listed);
        // (This one first, whichever thread was looked at first.)
        at.sort_by_key(|to| *to != self.to);
        held.to = at;
        if !(known && all) {
            for to in before {
                if !held.to.contains(&to) {
                    held.to.push(to);
                }
            }
        }
        let until = ticks();
        for to in was_at {
            if !held.to.contains(&to) {
                held.left(to, until);
            }
        }
        if known && all && there {
            held.less.clear();
        }
        swept.failed += usize::from(!all);
        swept.processes = (swept.threads > 0) as usize;
        swept
    }

    /// Let `pid` go: its threads that are where the limit put them get what
    /// they had chosen (`held`), less the kept core, else all that the
    /// person's programs run on. One that has gone elsewhere since stays
    /// there, and a realtime one where it is. After that `held` says which
    /// threads have theirs back, or that all do. What couldn't be given back
    /// now counts as failed, and is to be tried again.
    pub fn release(&self, pid: i32, held: &mut Held) -> Swept {
        let mut swept = Swept::default();
        if held.to.is_empty() && !held.back.is_empty() {
            *held = Held { past: std::mem::take(&mut held.past), ..Held::nothing_left() };
        }
        if !held.any() || self.free.is_empty() {
            return swept;
        }
        let (choices, none, from) = (held.choices(), held.some_chose_nothing(), ticks());
        let (listed, all) = each_thread(pid, |tid, _| {
            if held.back.contains(&tid) {
                return false;
            }
            let now = match affinity_of(tid) {
                Ok(now) => now,
                Err(e) => {
                    swept.failed += usize::from(!gone(&e));
                    return false;
                }
            };
            let known = Known { back: false, own: held.own.get(&tid), choices: &choices, none, limits: &held.to, less: &held.less };
            let mut set = false;
            if let Has::Limited(own) = self.has_now(&now, &known) {
                let back = own.map(|own| others(&own, &self.kept)).filter(|own| !own.is_empty()).unwrap_or_else(|| self.free.clone());
                set = now != back;
                // (A program's sound isn't moved while it plays: later.)
                if set && (realtime(tid) || set_affinity(tid, &back).is_err_and(|e| !gone(&e))) {
                    swept.failed += 1;
                    return false;
                }
            }
            swept.threads += usize::from(set);
            held.back.insert(tid);
            set
        });
        held.forget_ended(pid, &listed);
        swept.failed += usize::from(!all);
        if swept.failed == 0 {
            held.over = Some((from, ticks()));
            held.back.clear();
        }
        swept.processes = (swept.threads > 0) as usize;
        swept
    }

    /// What a background program left running, followed by nobody: found by
    /// its processors, exactly an earlier limit's, and given this one's
    /// (or, with no limit now, all that the person's programs run on).
    pub fn pass_on(&self, pid: i32) -> Swept {
        if self.to.is_empty() {
            return self.release(pid, &mut self.left_behind());
        }
        let mut swept = Swept::default();
        let (_, all) = each_thread(pid, |tid, _| {
            // (Exactly: while the person's group allows only some
            // processors, a limit seen through it can look like no limit, and
            // one that was never limited must not be now.)
            let now = match affinity_of(tid) {
                Ok(now) => now,
                Err(e) => {
                    swept.failed += usize::from(!gone(&e));
                    return false;
                }
            };
            if !self.left_at(&now, &self.earlier) {
                return false;
            }
            if realtime(tid) {
                swept.failed += 1;
                return false;
            }
            match set_affinity(tid, &self.to) {
                Ok(()) => {
                    swept.threads += 1;
                    true
                }
                Err(e) => {
                    swept.failed += usize::from(!gone(&e));
                    false
                }
            }
        });
        swept.failed += usize::from(!all);
        swept.processes = (swept.threads > 0) as usize;
        swept
    }

    /// Whether a thread that may run on `now` was left at one of `limits`.
    fn left_at(&self, now: &[usize], limits: &[Vec<usize>]) -> bool {
        !self.unlimited(now) && limits.iter().any(|to| self.set_to(now, to, &self.less))
    }
}

/// Whether every thread of process `pid` runs on the same processors as some
/// thread of process `parent`.
fn runs_as(parent: i32, pid: i32) -> bool {
    alike(parent, pid, affinity)
}

/// Whether what `has` says of each thread of process `pid` is what it says of
/// some thread of process `parent`.
pub fn alike<T: PartialEq>(parent: i32, pid: i32, has: impl Fn(i32) -> Option<T>) -> bool {
    let ((theirs, _), (its, all)) = (threads(parent), threads(pid));
    let theirs: Vec<T> = theirs.into_iter().filter_map(&has).collect();
    all && its.into_iter().all(|tid| has(tid).is_some_and(|has| theirs.contains(&has)))
}

/// How often the threads of a process are listed in one go. A program can
/// start another thread for each one that is moved, for as long as it likes:
/// what is left then waits for the next look.
const LISTINGS: usize = 4;

/// Calls `f` for every thread of `pid`. `f` is told whether the thread is
/// one started since the first listing, and returns whether it changed the
/// thread. After a pass that changed any, the threads are listed again,
/// because one started meanwhile was born with what its starter had until
/// then. Returns the threads seen, and whether those were all.
pub fn each_thread(pid: i32, f: impl FnMut(i32, bool) -> bool) -> (HashSet<i32>, bool) {
    each_listed(|| threads(pid), f)
}

/// [`each_thread`], of the threads that `list` says there are ([`threads`]).
/// Where that isn't all of them, nothing more is done.
pub fn each_listed(mut list: impl FnMut() -> (Vec<i32>, bool), mut f: impl FnMut(i32, bool) -> bool) -> (HashSet<i32>, bool) {
    let mut seen = HashSet::new();
    for pass in 0..LISTINGS {
        let (tids, all) = list();
        if !all {
            return (seen, false);
        }
        let mut did = false;
        for tid in tids {
            if seen.insert(tid) {
                did |= f(tid, pass > 0);
            }
        }
        if !did {
            return (seen, true);
        }
    }
    (seen, false)
}

/// The threads of `pid`, and whether the kernel listed them all (none of
/// one that has ended).
pub fn threads(pid: i32) -> (Vec<i32>, bool) {
    #[cfg(test)]
    if tests::UNLISTED.lock().unwrap().contains(&pid) {
        return (Vec::new(), false);
    }
    let listing = match std::fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(listing) => listing,
        Err(e) => return (Vec::new(), gone(&e)),
    };
    let mut all = true;
    let tids = listing.filter_map(|t| t.inspect_err(|_| all = false).ok()?.file_name().to_str()?.parse().ok()).collect();
    (tids, all)
}

/// Whether thread `tid` is a realtime one.
fn realtime(tid: i32) -> bool {
    #[cfg(test)]
    if tests::PLAYING.lock().unwrap().contains(&tid) {
        return true;
    }
    crate::realtime::is_realtime(tid as u32)
}

/// Whether thread `tid` of `pid` has ended.
fn thread_gone(pid: i32, tid: i32) -> bool {
    std::fs::symlink_metadata(format!("/proc/{pid}/task/{tid}")).is_err_and(|e| gone(&e))
}

/// Whether `e` says that the thread or process asked about has ended.
fn gone(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ESRCH | libc::ENOENT))
}

/// The processors online but `kept`.
pub fn others(online: &[usize], kept: &[usize]) -> Vec<usize> {
    online.iter().copied().filter(|c| !kept.contains(c)).collect()
}

/// Where thread `tid` may run (any process's, as anyone may read it).
pub fn affinity(tid: i32) -> Option<Vec<usize>> {
    affinity_of(tid).ok()
}

/// [`affinity`], or why it can't be told.
fn affinity_of(tid: i32) -> std::io::Result<Vec<usize>> {
    #[cfg(test)]
    if tests::UNREADABLE.lock().unwrap().contains(&tid) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    // SAFETY: a zeroed cpu_set_t is an empty set; sched_getaffinity
    // writes at most its size.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(tid, size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((0..libc::CPU_SETSIZE as usize).filter(|&c| libc::CPU_ISSET(c, &set)).collect())
    }
}

/// Thread `tid` to run on `cpus` alone (one of the caller's user's; any,
/// as root). The kernel keeps it as asked and runs it where that and its
/// cgroup's cpuset both allow.
pub fn set_affinity(tid: i32, cpus: &[usize]) -> std::io::Result<()> {
    // SAFETY: as in `affinity`; sched_setaffinity reads the set.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &c in cpus.iter().filter(|&&c| c < libc::CPU_SETSIZE as usize) {
            libc::CPU_SET(c, &mut set);
        }
        if libc::sched_setaffinity(tid, size_of::<libc::cpu_set_t>(), &set) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// What a sweep does to each thread.
#[derive(Clone, Copy, Debug)]
pub enum Sweep<'a> {
    /// Keep it off these processors: taken out of where it may run (an
    /// affinity of its program's own included, unless it was these
    /// alone); one that can run only where its cgroup allows (`plain`,
    /// all of those: under intel_lpmd's low-power mode the kept core
    /// isn't among them, and no affinity can be told from none) is given
    /// every processor online but these.
    KeepOff { kept: &'a [usize], plain: &'a [usize], online: &'a [usize] },
    /// Let it back on: one kept off them (running everywhere else, or
    /// where its cgroup allows) is given every processor online.
    GiveBack { kept: &'a [usize], plain: &'a [usize], online: &'a [usize] },
}

impl Sweep<'_> {
    /// Thread `tid`'s affinity, `now`, as this sweep wants it; None:
    /// left as it is.
    pub fn wanted(&self, now: &[usize]) -> Option<Vec<usize>> {
        match *self {
            Sweep::KeepOff { kept, plain, online } => {
                if now.iter().any(|c| kept.contains(c)) {
                    let rest = others(now, kept);
                    // (The kept core alone: inherited from a thread homed
                    // there, so given where the person's programs run.)
                    Some(if rest.is_empty() { off(kept, plain, online) } else { rest })
                } else if now == plain && plain != others(online, kept) {
                    Some(others(online, kept))
                } else {
                    None
                }
            }
            Sweep::GiveBack { kept, plain, online } => (now == others(online, kept) || (now == plain && now != online)).then(|| online.to_vec()),
        }
    }
}

/// Where the person's programs run while `kept` is kept: where their
/// cgroup lets them (`plain`) but the kept core, else every processor
/// online but it.
pub fn off(kept: &[usize], plain: &[usize], online: &[usize]) -> Vec<usize> {
    let rest = others(plain, kept);
    if rest.is_empty() { others(online, kept) } else { rest }
}

/// `cmd`'s program begins on `cpus` (where the person's programs run),
/// whatever the thread starting it may run on: the kernel copies a
/// thread's affinity to what it starts, and app_server's loop is homed
/// on the kept core alone.
pub fn start_off(cmd: &mut std::process::Command, cpus: &[usize]) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: a zeroed cpu_set_t is an empty set, filled here, before the
    // fork; the child only makes the one system call with it, which is
    // async-signal-safe.
    let set = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &c in cpus.iter().filter(|&&c| c < libc::CPU_SETSIZE as usize) {
            libc::CPU_SET(c, &mut set);
        }
        set
    };
    if cpus.is_empty() {
        return;
    }
    // SAFETY: as above.
    unsafe {
        cmd.pre_exec(move || {
            // (Where it may not, it starts where it would have.)
            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set);
            Ok(())
        });
    }
}

/// The processes of the caller's user (their /proc directories its).
pub fn mine() -> Vec<i32> {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok().filter(|_| e.metadata().is_ok_and(|m| m.uid() == me))).collect()
}

/// Whether process `pid` is one of the kernel's own threads (PF_KTHREAD:
/// their affinity is the kernel's).
pub fn kernel_thread(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return true };
    kernel_thread_stat(&stat)
}

/// Whether a `/proc/PID/stat` line is a kernel thread's: PF_KTHREAD in its
/// flags. A line that doesn't parse is taken for one (left alone).
fn kernel_thread_stat(stat: &str) -> bool {
    // (After the name, which may hold spaces and parentheses: its flags
    // are the seventh field on.)
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { return true };
    rest.split_whitespace().nth(6).and_then(kernel_thread_flag).unwrap_or(true)
}

/// PF_KTHREAD in the flags field of /proc/PID/stat.
pub(crate) fn kernel_thread_flag(field: &str) -> Option<bool> {
    field.parse::<u64>().ok().map(|flags| flags & 0x0020_0000 != 0)
}

/// What a sweep did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub processes: usize,
    pub threads: usize,
    /// Threads it couldn't change (they went, or aren't ours).
    pub failed: usize,
}

/// Every thread of `pids` as `how` wants it, but threads `spare` (the
/// kept core's own) and those already realtime. Kernel threads never.
pub fn sweep(pids: &[i32], how: Sweep, spare: &[i32]) -> Swept {
    let mut swept = Swept::default();
    for &pid in pids {
        if kernel_thread(pid) {
            continue;
        }
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { continue };
        let mut any = false;
        for tid in tasks.flatten().filter_map(|t| t.file_name().to_str()?.parse::<i32>().ok()) {
            if spare.contains(&tid) || crate::realtime::is_realtime(tid as u32) {
                continue;
            }
            let Some(now) = affinity(tid) else { continue };
            if let Some(want) = how.wanted(&now) {
                match set_affinity(tid, &want) {
                    Ok(()) => {
                        swept.threads += 1;
                        any = true;
                    }
                    Err(_) => swept.failed += 1,
                }
            }
        }
        swept.processes += any as usize;
    }
    swept
}

/// Where a thread may run with no affinity of its own: its cgroup's
/// cpuset as it is now (intel_lpmd changes it), read through the calling
/// thread's own (`plain` for [`Sweep`]); every processor online without
/// one.
pub fn plain() -> Vec<usize> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::").map(str::to_owned)));
    if let Some(path) = cgroup {
        let mut at = PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/'));
        loop {
            if let Ok(t) = std::fs::read_to_string(at.join("cpuset.cpus.effective")) {
                let cpus = parse_list(&t);
                if !cpus.is_empty() {
                    return cpus;
                }
            }
            if !at.pop() || at == Path::new("/sys/fs") {
                break;
            }
        }
    }
    online()
}

/// The systemd drop-in that keeps the system's services off `kept`
/// (`online` the rest), as Olo Doctor writes it.
pub fn system_conf(online: &[usize], kept: &[usize]) -> String {
    format!(
        "# Olo: processor {} kept for Olo's most important threads (Preferences ▸ Performance ▸ Scheduler; olo-doctor --keep-core).\n# What systemd starts runs on the others.\n[Manager]\nCPUAffinity={}\n",
        format_list(kept),
        format_list(&others(online, kept)).replace(',', " ")
    )
}

/// What is installed at the systemd drop-in path. Only an unmodified Olo
/// file can be updated or removed. Its CPU lists describe the computer
/// when Doctor wrote the file, which can differ from today's layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemConf {
    Missing,
    Managed { kept: Vec<usize>, online: Vec<usize>, content: String },
    Custom,
    Unavailable,
}

impl SystemConf {
    /// An older processor list can already exclude every CPU kept today.
    /// With the same online CPUs, a different core usually needs a new
    /// reservation. A broader reservation already covers the current one.
    pub fn outdated(&self, kept: &[usize], online: &[usize]) -> bool {
        let Self::Managed { kept: reserved, online: previous, .. } = self else { return false };
        previous.as_slice() != online || (reserved.len() > kept.len() && kept.iter().all(|cpu| reserved.binary_search(cpu).is_ok()))
    }
}

const CONF_BYTES: usize = 64 * 1024;
const CONF_CPUS: usize = 8192;

/// Check a saved copy too, before Undo puts it back.
pub fn managed_system_conf(text: &str) -> bool {
    system_layout(text).is_some()
}

fn system_layout(text: &str) -> Option<(Vec<usize>, Vec<usize>)> {
    // Don't expand an arbitrary range from an administrator's file.
    // Each CPU can appear only once in the two lists combined.
    fn list(text: &str, sep: char) -> Option<Vec<usize>> {
        let mut cpus = Vec::new();
        for part in text.split(sep) {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let first = first.parse::<usize>().ok()?;
            let last = last.parse::<usize>().ok()?;
            if first > last || last >= CONF_CPUS || cpus.last().is_some_and(|&prev| prev >= first) {
                return None;
            }
            cpus.extend(first..=last);
        }
        Some(cpus)
    }

    if text.len() > CONF_BYTES {
        return None;
    }
    let (header, _) = text.strip_prefix("# Olo: processor ")?.split_once(' ')?;
    let kept = list(header, ',')?;
    let mut online = list(text.lines().last()?.strip_prefix("CPUAffinity=")?, ' ')?;
    online.extend_from_slice(&kept);
    online.sort_unstable();
    if kept.contains(&0) || online.len() < FEWEST || online.windows(2).any(|pair| pair[0] == pair[1]) || system_conf(&online, &kept) != text {
        return None;
    }
    Some((kept, online))
}

/// Read the exact file Doctor would replace. A link anywhere on the path,
/// including a dangling one, must never look like a missing drop-in.
pub fn system_conf_state(path: &Path) -> SystemConf {
    use std::{
        fs::File,
        io::Read,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{ffi::OsStrExt, fs::MetadataExt},
        },
    };

    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return SystemConf::Unavailable };
    // SAFETY: open_how uses zero for unused fields. O_PATH lets us check
    // the file type before opening anything for I/O, including a FIFO.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_CLOEXEC | libc::O_PATH) as _;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: name and how stay valid throughout the call.
    let fd = unsafe { libc::syscall(libc::SYS_openat2, libc::AT_FDCWD, name.as_ptr(), &how, size_of::<libc::open_how>()) };
    if fd < 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT) => SystemConf::Missing,
            Some(libc::ELOOP) => SystemConf::Custom,
            _ => SystemConf::Unavailable,
        };
    }
    // SAFETY: openat2 returned a new descriptor, owned here once.
    let file = unsafe { File::from_raw_fd(fd as i32) };
    let Ok(meta) = file.metadata() else { return SystemConf::Unavailable };
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > CONF_BYTES as u64 {
        return SystemConf::Custom;
    }
    if meta.mode() & 0o444 == 0 {
        return SystemConf::Unavailable;
    }
    // Doctor always sets 0644. A privileged check can only accept
    // a root-owned file.
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    if meta.mode() & 0o7777 != 0o644 || (meta.uid() != 0 && meta.uid() != uid) {
        return SystemConf::Custom;
    }
    let mut bytes = Vec::new();
    let read = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).and_then(|f| f.take(CONF_BYTES as u64 + 1).read_to_end(&mut bytes));
    if read.ok() != Some(meta.len() as usize) {
        return SystemConf::Unavailable;
    }
    let Ok(content) = String::from_utf8(bytes) else { return SystemConf::Custom };
    let Some((kept, online)) = system_layout(&content) else { return SystemConf::Custom };
    SystemConf::Managed { kept, online, content }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_read_and_write_as_the_kernel_does() {
        assert_eq!(parse_list("0-1,3-15\n"), [0, 1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        assert_eq!(parse_list("0 2 4-5"), [0, 2, 4, 5]);
        assert_eq!(format_list(&[0, 1, 3, 4, 5, 9]), "0-1,3-5,9");
        assert_eq!(format_list(&[2]), "2");
        assert_eq!(format_list(&[]), "");
    }

    fn put(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The ThinkPad's: four P-cores (CPU 2 favoured), eight E-cores, four
    /// low-power ones; no SMT.
    #[test]
    fn the_fastest_core_is_kept_never_cpu_0() {
        let scratch = crate::test_dir::new("cores-");
        let dir = scratch.path();
        put(dir.join("online"), "0-15\n");
        for c in 0..16 {
            let perf = match c {
                2 => 53,
                0..=3 => 52,
                4..=11 => 37,
                _ => 33,
            };
            put(dir.join(format!("cpu{c}/acpi_cppc/highest_perf")), &format!("{perf}\n"));
            put(dir.join(format!("cpu{c}/topology/thread_siblings_list")), &format!("{c}\n"));
        }
        assert_eq!(kept_in(dir), Some(vec![2]));
        // CPU 0 the fastest: the next.
        put(dir.join("cpu0/acpi_cppc/highest_perf"), "60\n");
        put(dir.join("cpu2/acpi_cppc/highest_perf"), "52\n");
        assert_eq!(kept_in(dir), Some(vec![3]), "ties: the highest numbered");
        // SMT: a core's two threads together.
        put(dir.join("cpu3/topology/thread_siblings_list"), "3,7\n");
        put(dir.join("cpu7/topology/thread_siblings_list"), "3,7\n");
        assert_eq!(kept_in(dir), Some(vec![3, 7]));
        // Too few to keep one.
        put(dir.join("online"), "0-2\n");
        assert_eq!(kept_in(dir), None);
    }

    /// A program started from a thread pinned to one processor (as
    /// app_server's loop is, on the kept core) begins where it's told,
    /// not on that one processor (it did: Terminal's shells and every
    /// build in them ran on the kept core alone, 2026-11-15).
    #[test]
    fn a_program_started_from_a_pinned_thread_begins_off_it() {
        let mine = affinity(0).unwrap();
        if mine.len() < 2 {
            eprintln!("one processor here: nothing to tell apart");
            return;
        }
        let (pin, rest) = (mine[0], mine[1..].to_vec());
        let child = |start: bool| {
            let rest = rest.clone();
            std::thread::spawn(move || {
                set_affinity(0, &[pin]).unwrap();
                // (Read in one go: the kernel writes the file anew for each
                // read, and a line read by itself can be missed.)
                let mut cmd = std::process::Command::new("/usr/bin/cat");
                cmd.arg("/proc/self/status");
                if start {
                    start_off(&mut cmd, &rest);
                }
                let status = String::from_utf8(cmd.output().unwrap().stdout).unwrap();
                status.lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:")).unwrap().trim().to_owned()
            })
            .join()
            .unwrap()
        };
        assert_eq!(child(false), pin.to_string(), "inherited, without it");
        assert_eq!(parse_list(&child(true)), rest);
    }

    #[test]
    fn a_sweep_keeps_off_and_gives_back_only_what_it_should() {
        let online: Vec<usize> = (0..16).collect();
        let (kept, rest) = (vec![2], others(&online, &[2]));
        let off = Sweep::KeepOff { kept: &kept, plain: &online, online: &online };
        assert_eq!(off.wanted(&online), Some(rest.clone()), "no affinity of its own");
        assert_eq!(off.wanted(&rest), None, "already off");
        assert_eq!(off.wanted(&[0, 1, 2, 3]), Some(vec![0, 1, 3]), "its own, less the kept core");
        assert_eq!(off.wanted(&[2]), Some(rest.clone()), "the kept core alone, inherited: moved off");
        assert_eq!(off.wanted(&[5]), None);
        // Under intel_lpmd's low-power mode: the cgroup allows 12–15.
        let lp: Vec<usize> = (12..16).collect();
        let off_lp = Sweep::KeepOff { kept: &kept, plain: &lp, online: &online };
        assert_eq!(off_lp.wanted(&lp), Some(rest.clone()));
        let back = Sweep::GiveBack { kept: &kept, plain: &online, online: &online };
        assert_eq!(back.wanted(&rest), Some(online.clone()));
        assert_eq!(back.wanted(&online), None);
        assert_eq!(back.wanted(&[0, 1, 3]), None, "its program's own");
    }

    /// On a child of this test's (never anyone else's processes).
    #[test]
    fn a_child_is_kept_off_and_given_back() {
        let online = online();
        let Some(kept) = kept().or_else(|| (online.len() >= 2).then(|| vec![*online.last().unwrap()])) else { return };
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        // (Every processor, whatever this test was started on: a shell
        // kept off the kept core starts its children off it already.)
        set_affinity(pid, &online).unwrap();
        let plain = online.clone();
        let swept = sweep(&[pid], Sweep::KeepOff { kept: &kept, plain: &plain, online: &online }, &[]);
        assert_eq!(swept, Swept { processes: 1, threads: 1, failed: 0 });
        assert!(!affinity(pid).unwrap().iter().any(|c| kept.contains(c)));
        let back = sweep(&[pid], Sweep::GiveBack { kept: &kept, plain: &plain, online: &online }, &[]);
        assert_eq!(back.threads, 1);
        assert_eq!(affinity(pid).unwrap(), plain);
        let _ = child.kill();
        let _ = child.wait();
        // (Where PID 2 is the kernel's kthreadd, it is told for a kernel
        // thread. In a PID namespace of its own, as every agent's session
        // on this host, PID 2 is a program's: the literal lines of
        // `a_kernel_thread_is_told_by_its_stat_line` carry it there.)
        if std::fs::read_to_string("/proc/2/comm").is_ok_and(|comm| comm.trim_end() == "kthreadd") {
            assert!(kernel_thread(2), "kthreadd");
        } else {
            eprintln!("PID 2 isn't kthreadd here (a PID namespace of its own): a kernel thread is told on literal stat lines alone");
        }
        assert!(!kernel_thread(std::process::id() as i32));
    }

    /// A kernel thread is told by the flags in its stat line (PF_KTHREAD),
    /// read after the name's last ")" whatever the name holds; a line that
    /// doesn't parse is taken for one, and left alone.
    #[test]
    fn a_kernel_thread_is_told_by_its_stat_line() {
        // (kthreadd's line, its name given spaces and a ")": flags 0x208040.)
        let kthread = "2 (kthreadd (a) b) S 0 0 0 0 -1 2129984 0 0 0 0 0 1 0 0 20 0 1 0 1 0 0 18446744073709551615 0 0 0 0 0 0 0 2147483647 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
        assert!(kernel_thread_stat(kthread), "a kernel thread whose name has spaces and a \")\"");
        // (A shell's, flags 0x400100, its name holding a kernel thread's
        // fields and a ")": a parse from the name's first ")" takes it
        // for a kernel thread.)
        let shell = "4242 (sh) S 0 0 0 0 -1 2129984) S 1 4242 4242 34816 4242 4194560 1043 0 0 0 1 0 0 0 20 0 1 0 98765 8949760 1024 18446744073709551615 1 1 0 0 0 0 0 0 65536 0 0 0 17 5 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
        assert!(!kernel_thread_stat(shell), "a process whose name holds a kernel thread's flags");
        assert!(kernel_thread_stat("4242 (sh"), "a line that ends in its name");
        assert!(kernel_thread_stat("4242 (sh) S 1 4242"), "a line with no flags");
    }

    #[test]
    fn the_system_drop_in_says_the_others() {
        let online: Vec<usize> = (0..16).collect();
        let conf = system_conf(&online, &[2]);
        assert!(conf.contains("CPUAffinity=0-1 3-15\n"), "{conf}");
    }

    #[test]
    fn the_system_drop_in_preserves_old_topology_and_protects_local_changes() {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
        };

        let scratch = crate::test_dir::new("cores-");
        let dir = scratch.path().canonicalize().unwrap();
        let path = dir.join("50-olo-kept-core.conf");
        assert_eq!(system_conf_state(&path), SystemConf::Missing);

        // A previous installation had two threads on the kept core
        // and a gap in the online list.
        let kept = vec![2, 10];
        let online = parse_list("0-5,8-13");
        let content = concat!(
            "# Olo: processor 2,10 kept for Olo's most important threads (Preferences ▸ Performance ▸ Scheduler; olo-doctor --keep-core).\n",
            "# What systemd starts runs on the others.\n[Manager]\nCPUAffinity=0-1 3-5 8-9 11-13\n",
        );
        assert_eq!(system_conf(&online, &kept), content);
        fs::write(&path, content).unwrap();
        let mode = |bits| fs::set_permissions(&path, fs::Permissions::from_mode(bits)).unwrap();
        mode(0o644);
        assert_eq!(system_conf_state(&path), SystemConf::Managed { kept, online, content: content.to_owned() });
        assert!(managed_system_conf(content));

        let link = dir.join("also.conf");
        symlink(&path, &link).unwrap();
        assert_eq!(system_conf_state(&link), SystemConf::Custom);
        fs::remove_file(&path).unwrap();
        assert_eq!(system_conf_state(&link), SystemConf::Custom);
        fs::remove_file(&link).unwrap();
        symlink(&dir, &link).unwrap();
        assert_eq!(system_conf_state(&link.join("missing.conf")), SystemConf::Custom);
        fs::remove_file(&link).unwrap();
        fs::write(&path, content).unwrap();
        mode(0o600);
        assert_eq!(system_conf_state(&path), SystemConf::Custom);
        mode(0);
        assert_eq!(system_conf_state(&path), SystemConf::Unavailable);
        mode(0o644);
        fs::hard_link(&path, &link).unwrap();
        assert_eq!(system_conf_state(&path), SystemConf::Custom);
        fs::remove_file(&link).unwrap();

        for changed in [format!("{content}DefaultEnvironment=EXAMPLE=7\n"), content.replace("0-1 3-5", "0-5"), content.replace("0-1", "0-9999999999"), format!("{content}{}", " ".repeat(CONF_BYTES))] {
            fs::write(&path, &changed).unwrap();
            assert_eq!(system_conf_state(&path), SystemConf::Custom);
            assert!(!managed_system_conf(&changed));
        }
    }

    /// A made-up computer's `/sys/devices`: for each processor its
    /// performance figure, the threads of its core and those it shares a
    /// last cache with ("" for none).
    fn computer(devices: &Path, cpus: &[(u64, &str, &str)]) {
        let dir = devices.join("system/cpu");
        put(dir.join("online"), &format!("0-{}\n", cpus.len() - 1));
        for (c, (speed, threads, cache)) in cpus.iter().enumerate() {
            put(dir.join(format!("cpu{c}/acpi_cppc/highest_perf")), &format!("{speed}\n"));
            put(dir.join(format!("cpu{c}/topology/thread_siblings_list")), &format!("{threads}\n"));
            if !cache.is_empty() {
                put(dir.join(format!("cpu{c}/cache/index3/level")), "3\n");
                put(dir.join(format!("cpu{c}/cache/index3/shared_cpu_list")), &format!("{cache}\n"));
            }
        }
    }

    /// No AMD processor to ask.
    fn not_amd(_: &[usize]) -> Option<Vec<u32>> {
        None
    }

    /// The ThinkPad, as its own files say: four performance cores (2 the
    /// fastest), eight efficiency ones and four slower still, with a cache
    /// apart.
    fn thinkpad(devices: &Path) {
        let numbers: Vec<String> = (0..16).map(|c| c.to_string()).collect();
        let cpus: Vec<(u64, &str, &str)> = (0..16)
            .map(|c| match c {
                2 => (53, numbers[c].as_str(), "0-11"),
                0..=3 => (52, numbers[c].as_str(), "0-11"),
                4..=11 => (37, numbers[c].as_str(), "0-11"),
                _ => (33, numbers[c].as_str(), ""),
            })
            .collect();
        computer(devices, &cpus);
        put(devices.join("cpu_core/cpus"), "0-3\n");
        put(devices.join("cpu_atom/cpus"), "4-15\n");
    }

    fn firsts(cores: &[Core]) -> Vec<usize> {
        cores.iter().map(|c| c[0]).collect()
    }

    /// Ben's own computer: the limit as it comes leaves background
    /// programs every efficiency core and no performance core.
    #[test]
    fn the_thinkpads_background_programs_get_its_efficiency_cores() {
        use Share::{All, Count};
        let scratch = crate::test_dir::new("cores-");
        let devices = scratch.path();
        thinkpad(devices);
        let want = |performance, efficiency| BackgroundCores { performance, efficiency, same: None };
        let cores = Cores::read(devices, &[2], &not_amd);
        assert_eq!((firsts(&cores.performance), firsts(&cores.efficiency)), (vec![3, 1, 0], (4..16).rev().collect()));
        assert_eq!(cores.chosen(&BackgroundCores::default()), Some((4..16).collect()));
        assert_eq!(cores.chosen(&want(Count(0), Count(4))), Some(vec![12, 13, 14, 15]), "the slowest first");
        assert_eq!(cores.chosen(&want(Count(1), All)), Some((3..16).collect()), "CPU 0 last");
        assert_eq!(cores.chosen(&want(Count(3), Count(12))), None, "all of them: no limit");
        // None at all, in a file: one core, and never the kept one.
        assert_eq!(cores.chosen(&want(Count(0), Count(0))), Some(vec![15]));
        assert_eq!(cores.taken(&want(Count(0), Count(0))).efficiency, 1);
        // Preferences' sliders: the last core stays whichever is moved,
        // the other kind's never moves by itself, and the top is "all".
        let mut moved = BackgroundCores::default();
        for (kind, n, now) in [(Kind::Efficiency, 0, (0, 1)), (Kind::Performance, 3, (3, 1)), (Kind::Efficiency, 0, (3, 0)), (Kind::Performance, 0, (1, 0)), (Kind::Efficiency, 12, (1, 12))] {
            cores.choose(&mut moved, kind, n);
            let taken = cores.taken(&moved);
            assert_eq!((taken.performance, taken.efficiency), now);
        }
        assert_eq!((moved.performance, moved.efficiency), (Count(1), All));
        let mut none = want(Count(0), Count(0));
        cores.choose(&mut none, Kind::Performance, 1);
        assert_eq!((none.performance, none.efficiency), (Count(1), Count(1)), "the one shown stays");
        // Kept Core turned off: "all" is one more, a number is the same.
        let every = Cores::read(devices, &[], &not_amd);
        assert_eq!((cores.taken(&want(All, All)).performance, every.taken(&want(All, All)).performance), (3, 4));
        assert_eq!(every.taken(&want(Count(3), All)).performance, 3);
        // Two cores gone offline: what is there.
        put(devices.join("system/cpu/online"), "0-13\n");
        let fewer = Cores::read(devices, &[2], &not_amd);
        assert_eq!(fewer.chosen(&want(Count(0), Count(12))), Some((4..14).collect()));
    }

    /// Eight cores of one kind, two threads each, every other one on the
    /// same cache (as some servers count them): whole cores, one cache
    /// filled before the next, and three quarters of them as it comes.
    #[test]
    fn cores_of_one_kind_are_taken_whole_and_a_cache_at_a_time() {
        let scratch = crate::test_dir::new("cores-");
        let threads: Vec<String> = (0..16).map(|c| format!("{},{}", c % 8, c % 8 + 8)).collect();
        let cpus: Vec<(u64, &str, &str)> = (0..16).map(|c| (100, threads[c].as_str(), if c % 2 == 0 { "0,2,4,6,8,10,12,14" } else { "1,3,5,7,9,11,13,15" })).collect();
        computer(scratch.path(), &cpus);
        let cores = Cores::read(scratch.path(), &[3, 11], &not_amd);
        assert_eq!(cores.same, [[7, 15], [5, 13], [1, 9], [6, 14], [4, 12], [2, 10], [0, 8]]);
        assert_eq!(cores.chosen(&BackgroundCores::default()), Some(vec![1, 2, 4, 5, 6, 7, 9, 10, 12, 13, 14, 15]));
        // The same computer, its cores of two kinds: AMD's say
        // so by an instruction.
        let types = |online: &[usize]| Some(online.iter().map(|c| u32::from(c % 8 >= 4)).collect());
        let mixed = Cores::read(scratch.path(), &[], &types);
        assert_eq!((firsts(&mixed.performance), firsts(&mixed.efficiency)), (vec![3, 1, 2, 0], vec![7, 5, 6, 4]));
        // And all of one type is one kind.
        assert_eq!(Cores::read(scratch.path(), &[], &|online| Some(vec![0; online.len()])).same.len(), 8);
    }

    /// ARM's: the model with the least capacity is the efficiency cores',
    /// whatever revision each is, and every other a performance core.
    #[test]
    fn arm_cores_are_told_apart_by_their_model() {
        let scratch = crate::test_dir::new("cores-");
        let cpus: Vec<(u64, &str, &str)> = ["0", "1", "2", "3", "4", "5"].map(|c| (0, c, "")).to_vec();
        computer(scratch.path(), &cpus);
        let models = [("0x410fd801", 286), ("0x411fd801", 286), ("0x410fd811", 803), ("0x410fd811", 803), ("0x410fd811", 803), ("0x410fd821", 1024)];
        for (c, (model, capacity)) in models.iter().enumerate() {
            let at = scratch.path().join(format!("system/cpu/cpu{c}"));
            put(at.join("regs/identification/midr_el1"), &format!("{model}\n"));
            put(at.join("cpu_capacity"), &format!("{capacity}\n"));
        }
        let cores = Cores::read(scratch.path(), &[], &not_amd);
        assert_eq!((firsts(&cores.performance), firsts(&cores.efficiency)), (vec![4, 3, 2, 5], vec![1, 0]));
        // Two models of the least capacity: neither is the slow kind.
        put(scratch.path().join("system/cpu/cpu2/cpu_capacity"), "286\n");
        assert_eq!(Cores::read(scratch.path(), &[], &not_amd).same.len(), 6);
        put(scratch.path().join("system/cpu/cpu2/cpu_capacity"), "803\n");
        // One of them doesn't say: no guess is made.
        std::fs::remove_file(scratch.path().join("system/cpu/cpu5/cpu_capacity")).unwrap();
        assert_eq!(Cores::read(scratch.path(), &[], &not_amd).same.len(), 6);
    }

    /// What Preferences and Olo Doctor call the kept core is what Activity
    /// Monitor calls it, which counts from 1.
    #[test]
    fn processors_have_activity_monitors_names() {
        assert_eq!(activity_names(&[2]), "CPU 3");
        assert_eq!(activity_names(&[3, 7]), "CPUs 4 and 8");
        assert_eq!(activity_names(&(4..16).collect::<Vec<_>>()), "CPUs 5-16");
    }

    /// Threads a test has taken for realtime ones (a program's sound:
    /// making one needs a limit this account may not have).
    pub(super) static PLAYING: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

    /// Threads whose processors can't be read for now.
    pub(super) static UNREADABLE: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

    /// Processes whose threads can't all be listed for now.
    pub(super) static UNLISTED: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

    /// `f` with thread `tid` on `list`.
    fn while_on<T>(list: &std::sync::Mutex<Vec<i32>>, tid: i32, f: impl FnOnce() -> T) -> T {
        list.lock().unwrap().push(tid);
        let out = f();
        list.lock().unwrap().retain(|t| *t != tid);
        out
    }

    /// The program `threads_to_hold`, and its first four threads. The second
    /// starts any others.
    struct Program {
        child: std::process::Child,
        said: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
        tids: Vec<i32>,
    }

    impl Program {
        /// None where there are too few processors to choose from, or they
        /// aren't all this test's.
        fn start() -> Option<Program> {
            use std::io::BufRead as _;
            let mine = affinity(0).unwrap();
            if mine.len() < 6 || mine != online() {
                eprintln!("too few processors here, or not all of them ours: nothing to limit");
                return None;
            }
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cores::tests::threads_to_hold", "--ignored", "--nocapture"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut said = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
            assert!(said.by_ref().map_while(Result::ok).any(|l| l.contains("ready")), "the program ended first");
            let (tids, all) = threads(child.id() as i32);
            assert!(tids.len() >= 4 && all, "{tids:?}");
            Some(Program { child, said, tids })
        }

        /// It starts another thread: that one.
        fn start_another(&mut self) -> i32 {
            self.told("start")
        }

        /// The child replies after joining the worker. Linux can still
        /// list it in /proc when the parent gets that reply.
        fn end_last(&mut self, worker: i32) {
            use std::time::{Duration, Instant};

            self.told("end");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !thread_gone(self.pid(), worker) {
                assert!(Instant::now() < deadline, "joined thread {worker} still listed for process {}", self.pid());
                std::thread::yield_now();
            }
        }

        fn told(&mut self, what: &str) -> i32 {
            use std::io::Write as _;
            writeln!(self.child.stdin.as_mut().unwrap(), "{what}").unwrap();
            self.said.by_ref().map(Result::unwrap).find_map(|l| l.rsplit_once("thread ")?.1.parse().ok()).expect("the program ended")
        }

        fn pid(&self) -> i32 {
            self.child.id() as i32
        }

        /// Its first threads choose `chose`.
        fn choose(&self, chose: &[Vec<usize>]) {
            for (&tid, chose) in self.tids.iter().zip(chose) {
                set_affinity(tid, chose).unwrap();
            }
        }

        fn runs(&self) -> Vec<Vec<usize>> {
            self.tids[..4].iter().map(|&t| affinity(t).unwrap()).collect()
        }
    }

    impl Drop for Program {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Not a test: the program `a_programs_threads_are_held_and_let_go`
    /// starts (this one again), with threads to hold.
    #[test]
    #[ignore = "a program another test starts"]
    fn threads_to_hold() {
        for _ in 0..3 {
            std::thread::spawn(|| {
                loop {
                    std::thread::park()
                }
            });
        }
        println!("ready");
        // (Each line starts another thread, or ends the last one.)
        let mut workers = Vec::new();
        for line in std::io::stdin().lines() {
            if line.unwrap() == "start" {
                let (end, ends) = std::sync::mpsc::channel::<()>();
                let worker = std::thread::spawn(move || {
                    // SAFETY: plain gettid.
                    println!("thread {}", unsafe { libc::gettid() });
                    let _ = ends.recv();
                });
                workers.push((end, worker));
            } else if let Some((end, worker)) = workers.pop() {
                drop(end);
                worker.join().unwrap();
                println!("thread 0");
            }
        }
    }

    /// A running program is limited, every thread of it, a thread that
    /// widens itself is limited again, and when it is let go each thread
    /// has what it had, one that chose its own processors those.
    #[test]
    fn a_programs_threads_are_held_and_let_go() {
        let Some(program) = Program::start() else { return };
        let (pid, tids, online) = (program.pid(), &program.tids, online());
        let runs = || program.runs();
        // One reaches past the limit by its own choice, one chose exactly
        // what the limit leaves that one, one has nothing in common with
        // the limit.
        let to = online[2..5].to_vec();
        let chose = [online.clone(), online[1..4].to_vec(), online[2..4].to_vec(), online[..1].to_vec()];
        program.choose(&chose);
        let limit = Limit::default().then(Some(to.clone()), &[], online.clone(), online.clone());
        let mut held = Held::default();
        limit.hold(pid, &mut held);
        assert_eq!(runs(), [to.clone(), online[2..4].to_vec(), online[2..4].to_vec(), to.clone()]);
        assert_eq!(limit.hold(pid, &mut held).threads, 0, "nothing to do again");
        // It widens itself: held again.
        set_affinity(tids[0], &online).unwrap();
        assert_eq!(limit.hold(pid, &mut held).threads, 1);
        assert_eq!(runs()[0], to);
        // Fewer cores allowed.
        let fewer = limit.then(Some(online[3..5].to_vec()), &[], online.clone(), online.clone());
        fewer.hold(pid, &mut held);
        assert_eq!(runs(), [online[3..5].to_vec(), online[3..4].to_vec(), online[3..4].to_vec(), online[3..5].to_vec()]);
        // Let go while one plays sound: that one stays where it is, and is
        // said to be left.
        assert_eq!(while_on(&PLAYING, tids[1], || fewer.release(pid, &mut held)), Swept { processes: 1, threads: tids.len() - 1, failed: 1 });
        assert_eq!(runs(), [online.clone(), online[3..4].to_vec(), online[2..4].to_vec(), online[..1].to_vec()]);
        assert_eq!(fewer.release(pid, &mut held), Swept { processes: 1, threads: 1, failed: 0 });
        assert!(held.over.is_some() && !held.any(), "nothing is owed any more");
        assert_eq!(runs(), chose);
        // A core kept for the window server while they were held isn't
        // given back.
        limit.hold(pid, &mut held);
        limit.then(Some(to.clone()), &online[1..2], online.clone(), online.clone()).release(pid, &mut held);
        assert_eq!(runs(), [others(&online, &online[1..2]), online[2..4].to_vec(), online[2..4].to_vec(), online[..1].to_vec()]);
        // One started since by the thread that chose two of the limit's
        // processors has those. They look like what the limit left of
        // another thread's three: it doesn't get that one's third.
        program.choose(&chose);
        limit.hold(pid, &mut held);
        set_affinity(tids[0], &chose[2]).unwrap();
        limit.hold(pid, &mut held);
        limit.release(pid, &mut held);
        assert_eq!(runs(), [&chose[2], &chose[1], &chose[2], &chose[3]].map(Clone::clone));
        // What was left at the first limit by a program nobody follows is
        // found by it, once there is none.
        set_affinity(tids[0], &to).unwrap();
        fewer.then(None, &[], online.clone(), online.clone()).pass_on(pid);
        assert_eq!(runs()[0], online);
    }

    /// What a thread can't be given back now is known for as long as that
    /// lasts: while one plays sound the limit changes more often than the
    /// last ones are remembered, and what another has can't be read for a
    /// while. So it is where the program is limited again after that.
    #[test]
    fn what_a_thread_had_is_known_until_it_has_it_back() {
        for again in [false, true] {
            let Some(program) = Program::start() else { return };
            let (pid, tids, online) = (program.pid(), &program.tids, online());
            let chose = [online[1..4].to_vec(), online[2..6].to_vec(), online.clone(), online[..1].to_vec()];
            program.choose(&chose);
            let mut limit = Limit::default().then(Some(online[2..5].to_vec()), &[], online.clone(), online.clone());
            let mut held = Held::default();
            limit.hold(pid, &mut held);
            let limited = program.runs();
            let refused = while_on(&PLAYING, tids[0], || while_on(&UNREADABLE, tids[1], || limit.release(pid, &mut held)));
            assert_eq!((refused.failed, program.runs()), (2, vec![limited[0].clone(), limited[1].clone(), online.clone(), online[..1].to_vec()]));
            let first = &online[..6];
            for (n, c) in first.iter().enumerate() {
                for d in &first[n..] {
                    let mut to = vec![*c, *d];
                    to.dedup();
                    limit = limit.then(Some(to), &[], online.clone(), online.clone());
                }
            }
            if again {
                limit.hold(pid, &mut held);
            }
            assert_eq!(limit.release(pid, &mut held).failed, 0);
            assert_eq!((program.runs(), held.any()), (chose.to_vec(), false), "{again}");
        }
    }

    /// The limit is turned off while one thread can't be moved. Another,
    /// let go by then, chooses for itself exactly the processors the limit
    /// had: those are its own from then on, when the first is let go and
    /// when the limit is turned on and off again.
    #[test]
    fn what_a_thread_chooses_once_it_is_let_go_is_its_own() {
        let Some(program) = Program::start() else { return };
        let (pid, tids, online) = (program.pid(), &program.tids, online());
        let to = online[2..5].to_vec();
        let limit = Limit::default().then(Some(to.clone()), &[], online.clone(), online.clone());
        let mut held = Held::default();
        for again in [false, true] {
            program.choose(&[(); 4].map(|()| online.clone()));
            limit.hold(pid, &mut held);
            assert_eq!(while_on(&PLAYING, tids[0], || limit.release(pid, &mut held)).failed, 1);
            set_affinity(tids[1], &to).unwrap();
            if again {
                limit.hold(pid, &mut held);
            }
            limit.release(pid, &mut held);
            assert_eq!(program.runs(), [online.clone(), to.clone(), online.clone(), online.clone()], "{again}");
        }
        // (And where it can't be moved to the next limit at first.)
        let next = limit.then(Some(online[..2].to_vec()), &[], online.clone(), online.clone());
        while_on(&PLAYING, tids[1], || next.hold(pid, &mut held));
        next.hold(pid, &mut held);
        assert_eq!(program.runs()[1], online[..2]);
        next.release(pid, &mut held);
        assert_eq!(program.runs()[1], to);
        // (Nor is the choice forgotten where the thread can't be moved to one
        // limit, and the next one is exactly that choice.)
        let (first, mut held) = (Limit::default().then(Some(online[..2].to_vec()), &[], online.clone(), online.clone()), Held::default());
        while_on(&PLAYING, tids[1], || first.hold(pid, &mut held));
        let next = first.then(Some(to.clone()), &[], online.clone(), online.clone());
        next.hold(pid, &mut held);
        next.release(pid, &mut held);
        assert_eq!(program.runs()[1], to);
    }

    /// A program is being let go: its first thread has its processors back,
    /// and has chosen others since, while another still plays sound. Then it
    /// starts a program in its place, which is limited as it starts by one
    /// that doesn't know of the first record. The two records together say
    /// what the first thread is to get back.
    #[test]
    fn a_thread_limited_again_gets_back_what_it_had_by_then() {
        let Some(program) = Program::start() else { return };
        let (pid, tids, online) = (program.pid(), &program.tids, online());
        let limit = Limit::default().then(Some(online[2..5].to_vec()), &[], online.clone(), online.clone());
        // (The last choice is just what the limit has.)
        for (chose, whole) in [(online[3..6].to_vec(), false), (online.clone(), false), (limit.to.clone(), false), (limit.to.clone(), true)] {
            program.choose(&[online[1..4].to_vec(), online.clone(), online.clone(), online.clone()]);
            let (mut held, mut again) = (Held::default(), Held::default());
            limit.hold(pid, &mut held);
            if whole {
                limit.release(pid, &mut held);
            } else {
                while_on(&PLAYING, tids[1], || limit.release(pid, &mut held));
            }
            assert_eq!(program.runs()[..2], [online[1..4].to_vec(), if whole { online.clone() } else { limit.to.clone() }]);
            set_affinity(tids[0], &chose).unwrap();
            limit.hold(pid, &mut again);
            held.add(pid, again);
            assert_eq!(limit.release(pid, &mut held).failed, 0);
            assert_eq!(program.runs(), [chose, online.clone(), online.clone(), online.clone()]);
        }
    }

    /// A program was let go, and one of its threads then chose just what the
    /// limit had. As it is limited again, that thread can't be read at first,
    /// or none can be listed. The choice is still known for the thread's own.
    #[test]
    fn a_choice_that_cant_be_read_at_first_is_still_its_own() {
        for (missed, thread) in [(&UNREADABLE, true), (&UNLISTED, false)] {
            let Some(program) = Program::start() else { return };
            let (pid, tids, online) = (program.pid(), &program.tids, online());
            let limit = Limit::default().then(Some(online[2..5].to_vec()), &[], online.clone(), online.clone());
            let mut held = Held::default();
            limit.hold(pid, &mut held);
            limit.release(pid, &mut held);
            set_affinity(tids[1], &limit.to).unwrap();
            while_on(missed, if thread { tids[1] } else { pid }, || limit.hold(pid, &mut held));
            limit.hold(pid, &mut held);
            assert_eq!(program.runs(), [(); 4].map(|()| limit.to.clone()));
            limit.release(pid, &mut held);
            assert_eq!(program.runs(), [&online, &limit.to, &online, &online].map(Clone::clone), "{thread}");
        }
    }

    /// While one thread plays sound the program is let go bit by bit, and
    /// starts and ends threads meanwhile. The record keeps none of those that
    /// have ended.
    #[test]
    fn a_thread_that_has_ended_leaves_the_record() {
        let Some(mut program) = Program::start() else { return };
        let (pid, online) = (program.pid(), online());
        let limit = Limit::default().then(Some(online[2..5].to_vec()), &[], online.clone(), online.clone());
        let mut held = Held::default();
        limit.hold(pid, &mut held);
        for _ in 0..3 {
            let worker = program.start_another();
            while_on(&PLAYING, program.tids[0], || limit.release(pid, &mut held));
            assert!(held.back.contains(&worker) && held.any());
            program.end_last(worker);
        }
        while_on(&PLAYING, program.tids[0], || limit.release(pid, &mut held));
        let there = threads(pid).0;
        assert!(held.back.iter().all(|tid| there.contains(tid)), "{:?} of {there:?}", held.back);
        limit.release(pid, &mut held);
        assert_eq!(program.runs(), [(); 4].map(|()| online.clone()));
    }

    /// What a program chose is what it gives to a program it starts, also
    /// where the limit leaves both exactly as many processors as it has, and
    /// where the thread that chose has ended since. Where some thread had
    /// chosen nothing, the new program may have been started by that one.
    #[test]
    fn a_mask_change_reports_an_unreadable_live_thread_for_retry() {
        let mut child = std::process::Command::new("/usr/bin/cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        let pid = child.id() as i32;
        let previous = affinity(pid).unwrap();
        let limit = Limit { to: vec![previous[0]], earlier: vec![previous], ..Default::default() };
        let result = while_on(&UNREADABLE, pid, || limit.pass_on(pid));
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(result, Swept { processes: 0, threads: 0, failed: 1 });
    }

    #[test]
    fn a_child_inherits_a_bounded_set_of_choices_including_its_parents() {
        let own = (1..=96).map(|tid| (tid, vec![tid as usize])).collect();
        let parent = Held { own, to: vec![vec![0]], ..Default::default() };
        let child = Limit::born(&parent, 1, 100, 30);
        assert_eq!(child.born.len(), 64);
        assert!(child.born.contains(&vec![1]));
        assert_eq!(parent.own.len(), 96);
    }

    #[test]
    fn a_program_is_born_with_what_the_one_that_started_it_chose() {
        let Some(mut program) = Program::start() else { return };
        let online = online();
        let limit = Limit::default().then(Some(online[2..3].to_vec()), &[], online.clone(), online.clone());
        let cat = || std::process::Command::new("/usr/bin/cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        let (mut one, mut other) = (cat(), cat());
        let (parent, child) = (one.id() as i32, other.id() as i32);
        // (As one is that `by` has started while it was limited.)
        let let_go = |by: &Held, parent: i32| {
            set_affinity(child, &limit.to).unwrap();
            let mut its = Limit::born(by, parent, child, 0);
            limit.hold(child, &mut its);
            assert_eq!(limit.release(child, &mut its).failed, 0);
            affinity(child).unwrap()
        };
        set_affinity(parent, &online[2..4]).unwrap();
        let mut held = Held::default();
        limit.hold(parent, &mut held);
        assert_eq!(affinity(parent), Some(limit.to.clone()));
        assert_eq!(let_go(&held, parent), online[2..4]);
        // One with many threads, the last of which chose, and has ended.
        let mine: Vec<Vec<usize>> = [(); 4].map(|()| online[1..4].to_vec()).to_vec();
        for tid in threads(program.pid()).0 {
            set_affinity(tid, &mine[0]).unwrap();
        }
        let worker = program.start_another();
        set_affinity(worker, &online[2..5]).unwrap();
        let mut held = Held::default();
        limit.hold(program.pid(), &mut held);
        program.end_last(worker);
        limit.hold(program.pid(), &mut held);
        assert!(!held.own.contains_key(&worker));
        let wider = limit.then(Some(online[4..5].to_vec()), &[], online.clone(), online.clone());
        set_affinity(child, &wider.to).unwrap();
        let mut its = Limit::born(&Held { to: vec![wider.to.clone()], ..held.clone() }, program.pid(), child, 0);
        wider.release(child, &mut its);
        assert_eq!(affinity(child).unwrap(), online[2..5]);
        // One of its threads chooses nothing.
        set_affinity(program.tids[2], &online).unwrap();
        limit.hold(program.pid(), &mut held);
        assert_eq!(let_go(&held, program.pid()), online);
        for cat in [&mut one, &mut other] {
            let _ = cat.kill();
            let _ = cat.wait();
        }
    }

    /// While a thread plays sound and can't be let go, each processor of its
    /// limit is offline for a while, one after another. The record doesn't
    /// grow with each. Another core is kept for the window server then, and
    /// the thread is moved off it while one processor is offline: what it is
    /// left with is still known for the limit's, also after a hold that
    /// couldn't move it.
    #[test]
    fn a_record_says_only_what_was_set() {
        let Some(program) = Program::start() else { return };
        let (pid, tids, online) = (program.pid(), &program.tids, online());
        let to = online[1..6].to_vec();
        let mut limit = Limit::default().then(Some(to.clone()), &[], online.clone(), online.clone());
        let mut held = Held::default();
        limit.hold(pid, &mut held);
        while_on(&PLAYING, tids[0], || {
            limit.release(pid, &mut held);
            let mut follow = |kept: &[usize], offline: &[usize]| {
                let there = others(&online, offline);
                limit = limit.then(None, kept, there.clone(), there);
                held.follow(&limit);
                limit.release(pid, &mut held);
            };
            for c in &to {
                follow(&[], &[*c]);
                follow(&[], &[]);
            }
            follow(&to[..1], &to[1..2]);
            follow(&to[..1], &[]);
        });
        assert_eq!((held.to.len(), held.less.len()), (1, 2));
        set_affinity(tids[0], &to[2..]).unwrap();
        let mut again = held.clone();
        let next = limit.then(Some(to[..3].to_vec()), &to[..1], online.clone(), online.clone());
        while_on(&PLAYING, tids[0], || next.hold(pid, &mut again));
        for mut held in [held, again] {
            set_affinity(tids[0], &to[2..]).unwrap();
            next.release(pid, &mut held);
            assert_eq!(program.runs()[0], others(&online, &to[..1]));
        }
    }

    /// A program that starts another thread for every one that is moved
    /// doesn't keep the one that moves them: what is left waits.
    #[test]
    fn a_program_that_never_stops_starting_threads_is_left_for_later() {
        let mut there = vec![1];
        let mut listed = 0;
        let list = || {
            listed += 1;
            // (Until the hundredth time, so that a test of a loop that
            // doesn't end does.)
            if listed < 100 {
                there.push(listed + 1);
            }
            (there.clone(), true)
        };
        let (_, all) = each_listed(list, |_, _| true);
        assert!(!all && listed < 100, "{listed}");
    }

    /// A program starts another thread while something is done to those it
    /// has. The new one is gone over too.
    #[test]
    fn a_thread_started_meanwhile_is_seen_to() {
        let (say, said) = std::sync::mpsc::channel();
        let mut started: Option<(i32, std::sync::mpsc::Sender<()>)> = None;
        let (seen, all) = each_thread(std::process::id() as i32, |_, _| {
            let first = started.is_none();
            if first {
                let (end, ends) = std::sync::mpsc::channel();
                let say = say.clone();
                std::thread::spawn(move || {
                    // SAFETY: plain gettid.
                    say.send(unsafe { libc::gettid() }).unwrap();
                    let _ = ends.recv();
                });
                started = Some((said.recv_timeout(std::time::Duration::from_secs(75)).expect("hang guard waiting for a thread"), end));
            }
            first
        });
        assert!(all && seen.contains(&started.unwrap().0));
    }

    /// As the limit is turned off, the person's programs are let run on
    /// just the processors it had. A thread that had chosen others besides
    /// has those back.
    #[test]
    fn a_limit_that_is_where_programs_run_by_now_is_undone() {
        let Some(program) = Program::start() else { return };
        let (pid, online) = (program.pid(), online());
        let to = online[2..4].to_vec();
        let chose = [vec![online[0], online[2]], online.clone(), online.clone(), online.clone()];
        program.choose(&chose);
        let limit = Limit::default().then(Some(to.clone()), &[], online.clone(), online.clone());
        let mut held = Held::default();
        limit.hold(pid, &mut held);
        assert_eq!(program.runs()[0], online[2..3]);
        let off = limit.then(None, &[], online.clone(), to);
        held.follow(&off);
        off.release(pid, &mut held);
        assert_eq!(program.runs(), chose);
    }

    /// The limit is widened. A thread it had put on all of its processors
    /// (it had chosen others alone) looks then like one that had chosen
    /// more than those: it keeps its own choice, not the other's.
    #[test]
    fn a_threads_own_choice_is_not_anothers() {
        let Some(program) = Program::start() else { return };
        let (pid, online) = (program.pid(), online());
        let chose = [vec![online[0], online[1], online[3]], vec![online[3]], online.clone(), online.clone()];
        program.choose(&chose);
        let limit = Limit::default().then(Some(online[..2].to_vec()), &[], online.clone(), online.clone());
        let mut held = Held::default();
        limit.hold(pid, &mut held);
        let wider = limit.then(Some(online[..3].to_vec()), &[], online.clone(), online.clone());
        wider.hold(pid, &mut held);
        assert_eq!(program.runs(), [online[..2].to_vec(), online[..3].to_vec(), online[..3].to_vec(), online[..3].to_vec()]);
        wider.release(pid, &mut held);
        assert_eq!(program.runs(), chose);
    }

    /// Where the kernel refuses the limit (none of its processors can be
    /// had), the record doesn't say that the program is at it, and once it
    /// can be had it does.
    #[test]
    fn a_limit_that_was_refused_is_not_said_to_hold() {
        let Some(program) = Program::start() else { return };
        let (pid, online) = (program.pid(), online());
        // (No processor has this number.)
        let none = Limit::default().then(Some(vec![libc::CPU_SETSIZE as usize - 1]), &[], online.clone(), online.clone());
        let mut held = Held::default();
        assert_eq!(none.hold(pid, &mut held), Swept { processes: 0, threads: 0, failed: program.tids.len() });
        assert!(!held.any());
        let one = none.then(Some(online[..1].to_vec()), &[], online.clone(), online);
        one.hold(pid, &mut held);
        assert_eq!(held.to, [one.to]);
    }
}
