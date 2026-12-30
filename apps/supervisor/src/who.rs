//! Who is background work: a program on the person's Background list, by
//! the name they know it by (`olo_protocol::program`), and everything it
//! has started, for as long as none of that has had the active window.
//!
//! What a listed program starts is background work too (cargo's build
//! scripts, a shell a makefile runs), but a window the person has used is
//! theirs, whatever started it (`cargo run`, a development server's
//! browser): it and what it starts are the person's own from then on. A
//! listed program with a window is background work whenever that window
//! isn't the active one, and one that becomes another program (`gradle`
//! becomes `java`) stays background work until its window is used. What the
//! desktop runs on and what starts an app (`flatpak run`) never is, nor
//! what those start, though a build started them.

use std::collections::{HashMap, HashSet};

use crate::sample::Proc;

/// The active window's app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Front {
    pub pid: i32,
    /// When it started: its number is another's once it has ended, which
    /// can be while app_server isn't there to say what is active.
    pub start: u64,
    pub name: String,
}

/// The windows the person uses, as app_server says.
#[derive(Default)]
pub struct Windows {
    pub front: Option<Front>,
    /// Every process that has had the active window, and when it started.
    pub had: HashMap<i32, u64>,
    /// Every process that has had a window, the active one or not.
    pub any: HashMap<i32, u64>,
    /// Whether `had` is known: from the supervisor before this one, or
    /// since this one first saw the windows ([`Windows::open`]).
    pub told: bool,
    /// Processes with a window whose start couldn't be read. Each is
    /// protected like those in `any` until its start can be read or it has
    /// ended.
    pub unsure: HashMap<i32, Unsure>,
    /// The active window's process and app, while it is one of those.
    turning_to: Option<(i32, String)>,
    /// Those treated as background work now: a look is due at once when
    /// one of them gets the active window.
    pub background: HashSet<i32>,
}

/// When a process was seen to have a window (in clock ticks after boot, as a
/// process's start is). Another process may have got its number since, and a
/// window seen before that one started isn't that one's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unsure {
    /// The last time it had a window at all.
    pub seen: u64,
    /// The last time it had the active one, if it did.
    pub active: Option<u64>,
}

impl Unsure {
    /// Both, as this and `other` say.
    pub fn add(&mut self, other: Unsure) {
        (self.seen, self.active) = (self.seen.max(other.seen), self.active.max(other.active));
    }
}

impl Windows {
    pub fn has_had(&self, p: &Proc) -> bool {
        self.had.get(&p.pid) == Some(&p.start)
    }

    /// The processes that have a window now, as app_server says them all.
    /// A supervisor that wasn't there when they opened takes each to have
    /// had its turn as the active one.
    pub fn open(&mut self, pids: impl IntoIterator<Item = i32>) {
        let told = std::mem::replace(&mut self.told, true);
        let now = crate::ticks();
        for pid in pids {
            self.has_window(pid, Unsure { seen: now, active: (!told).then_some(now) });
        }
    }

    /// Process `pid` had a window, as `seen` says.
    fn has_window(&mut self, pid: i32, seen: Unsure) {
        self.unsure.entry(pid).or_default().add(seen);
        self.resolve(pid);
    }

    /// Asks when process `pid` started, one of `unsure`: it is known what it
    /// is once that can be read.
    fn resolve(&mut self, pid: i32) {
        let Ok(start) = crate::began(pid) else { return };
        let Some(was) = self.unsure.remove(&pid) else { return };
        let turning_to = self.turning_to.take_if(|(front, _)| *front == pid);
        // (One that started after a window was seen isn't that window's.)
        let Some(start) = start.filter(|start| *start <= was.seen) else { return };
        self.any.insert(pid, start);
        if was.active.is_some_and(|active| start <= active) {
            self.had.insert(pid, start);
            if let Some((_, name)) = turning_to {
                self.front = Some(Front { pid, start, name });
            }
        }
    }

    /// Those whose start couldn't be read, asked about again.
    pub fn ask_again(&mut self) {
        for pid in self.unsure.keys().copied().collect::<Vec<_>>() {
            self.resolve(pid);
        }
    }

    /// Whether `p` has had a window, as far as can be told now.
    pub fn may_have_one(&self, p: &Proc) -> bool {
        self.any.get(&p.pid) == Some(&p.start) || self.unsure.get(&p.pid).is_some_and(|unsure| p.start <= unsure.seen)
    }

    /// The active window is `front`'s now (its process and app).
    pub fn turned_to(&mut self, front: Option<(i32, String)>) {
        (self.front, self.turning_to) = (None, front);
        if let Some((pid, _)) = self.turning_to {
            let now = crate::ticks();
            self.has_window(pid, Unsure { seen: now, active: Some(now) });
        }
    }

    fn in_front(&self, p: &Proc) -> bool {
        self.front.as_ref().is_some_and(|front| (front.pid, front.start) == (p.pid, p.start))
    }
}

/// What a process is to the supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Background work, by `listed`, a name on the list: its own, or that
    /// of the program that started it (`started_by`, as it is called).
    Background { listed: String, started_by: Option<String> },
    /// The person's own: it, or what started it, has had the active
    /// window, is a listed program that has it now, or is never background
    /// work. `inherited`: a background program is above it, so it may have
    /// been born with what that one was given.
    Own { inherited: bool },
    /// Neither.
    Other,
}

/// What was background work at the last look: when it started, the name
/// on the list, what to call the program of that name, and whether it was
/// that program itself (`direct`) or one it started.
pub struct Before {
    pub start: u64,
    pub listed: String,
    pub by: String,
    pub direct: bool,
}

/// What a process's program is to the Background list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind<'a> {
    /// Its own name is on it: this one.
    Listed(&'a str),
    /// Never background work (`Program::never_background`).
    Never,
    Unlisted,
}

/// Each of `procs`' place. `kind`: what each one's own program is to the
/// list. `name`: what a process is called. `before`: what was background
/// work already, by a name still on the list: it stays so when what
/// started it has ended, and when it becomes another program (`cargo run`
/// becomes what it built, in a terminal that is the person's own).
pub fn places<'a>(procs: &'a [Proc], kind: &dyn Fn(i32) -> Kind<'a>, name: &dyn Fn(i32) -> String, windows: &Windows, before: &HashMap<i32, Before>) -> HashMap<i32, Place> {
    let by_pid: HashMap<i32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let place = |p: &Proc, above: Option<&Place>| {
        let kind = kind(p.pid);
        if let Kind::Listed(listed) = kind {
            return if windows.in_front(p) { Place::Own { inherited: true } } else { Place::Background { listed: listed.to_owned(), started_by: None } };
        }
        let before = before.get(&p.pid).filter(|b| b.start == p.start);
        let inherited = before.is_some() || matches!(above, Some(Place::Background { .. } | Place::Own { inherited: true }));
        if windows.has_had(p) {
            return Place::Own { inherited };
        }
        if kind == Kind::Never {
            return if inherited || matches!(above, Some(Place::Own { .. })) { Place::Own { inherited } } else { Place::Other };
        }
        let still = |b: &Before| Place::Background { listed: b.listed.clone(), started_by: Some(b.by.clone()) };
        match (above, before) {
            (_, Some(b)) if b.direct => still(b),
            (Some(Place::Background { listed, started_by }), _) => Place::Background { listed: listed.clone(), started_by: Some(started_by.clone().unwrap_or_else(|| name(p.ppid))) },
            (Some(own @ Place::Own { .. }), _) => own.clone(),
            (_, Some(b)) => still(b),
            _ => Place::Other,
        }
    };
    let mut places: HashMap<i32, Place> = HashMap::with_capacity(procs.len());
    for p in procs {
        // What started it first, from the topmost not placed yet.
        let mut chain: Vec<&Proc> = Vec::new();
        let mut at = Some(p);
        while let Some(q) = at.filter(|q| !places.contains_key(&q.pid) && !chain.iter().any(|c| c.pid == q.pid)) {
            chain.push(q);
            at = by_pid.get(&q.ppid).copied();
        }
        for q in chain.into_iter().rev() {
            let place = place(q, places.get(&q.ppid));
            places.insert(q.pid, place);
        }
    }
    places
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::Sample;

    fn proc(pid: i32, ppid: i32, name: &str) -> Proc {
        Proc { pid, ppid, job: Default::default(), name: name.into(), state: 'S', threads: 1, start: pid as u64, runs: Default::default(), sample: Sample::default() }
    }

    /// Each of `procs`' place, in words: by a name on the list "" for its
    /// own.
    fn look(procs: &[Proc], windows: &Windows, before: &HashMap<i32, Before>) -> HashMap<i32, String> {
        const LIST: [&str; 4] = ["cargo", "rustc", "make", "gradle"];
        const NEVER: [&str; 2] = ["flatpak", "pipewire"];
        let name = |pid: i32| procs.iter().find(|p| p.pid == pid).unwrap().name.clone();
        let kind = |pid: i32| match name(pid) {
            name if NEVER.contains(&name.as_str()) => Kind::Never,
            name => LIST.into_iter().find(|n| *n == name).map_or(Kind::Unlisted, Kind::Listed),
        };
        let words = |place| match place {
            Place::Background { started_by, .. } => format!("background {}", started_by.unwrap_or_default()),
            Place::Own { inherited } => format!("own{}", if inherited { ", inherited" } else { "" }),
            Place::Other => "other".into(),
        };
        places(procs, &kind, &name, windows, before).into_iter().map(|(pid, place)| (pid, words(place))).collect()
    }

    fn front(pid: i32) -> Option<Front> {
        Some(Front { pid, start: pid as u64, name: String::new() })
    }

    fn before(start: u64, by: &str, direct: bool) -> Before {
        Before { start, listed: by.into(), by: by.into(), direct }
    }

    /// Windows whose process can't be told for a while: each is protected
    /// as one that has had a window until it can be, and is the person's
    /// own then if it had the active one.
    #[test]
    fn a_window_whose_process_cant_be_told_yet_is_not_forgotten() {
        use crate::fixtures::while_told;
        let child = crate::fixtures::WaitingChild::start("/usr/bin/cat");
        let (me, child) = (std::process::id() as i32, child.id() as i32);
        let [mine, its] = [me, child].map(|pid| Proc { start: olo_protocol::program::started(pid).unwrap().unwrap(), ..proc(pid, 1, "") });
        let mut windows = Windows { told: true, ..Default::default() };
        while_told(me, None, || {
            while_told(child, None, || {
                windows.open([me]);
                windows.turned_to(Some((child, "my-app".into())));
            })
        });
        assert!(windows.may_have_one(&mine) && windows.may_have_one(&its));
        assert_eq!((windows.front.clone(), windows.has_had(&its)), (None, false));
        windows.ask_again();
        assert!(windows.may_have_one(&mine) && !windows.has_had(&mine) && windows.has_had(&its));
        assert_eq!(windows.front.as_ref().map(|front| (front.pid, front.start)), Some((child, its.start)));
        // (It was that process's: another with its number has none.)
        let another = Proc { start: mine.start + 1, ..proc(mine.pid, 1, "") };
        assert!(!windows.may_have_one(&another));
        // Nor has one that has got the number since the window was seen,
        // before it could be told.
        let mut windows = Windows::default();
        windows.unsure.insert(another.pid, Unsure { seen: mine.start, active: Some(mine.start) });
        assert!(windows.may_have_one(&mine) && !windows.may_have_one(&another));
        while_told(another.pid, Some(another.start), || windows.ask_again());
        assert!(!windows.may_have_one(&another) && !windows.has_had(&another) && windows.unsure.is_empty());
    }

    /// The active window's process can't be told as its window becomes the
    /// active one. It is as soon as app_server is asked which windows there
    /// are and it can be read, not only at the next look. A process that has
    /// got its number since the window was last the active one, and has a
    /// window that isn't, was never the active one.
    #[test]
    fn the_active_window_is_told_by_whatever_reads_it_first() {
        use crate::fixtures::while_told;
        let child = crate::fixtures::WaitingChild::start("/usr/bin/cat");
        let pid = child.id() as i32;
        let start = olo_protocol::program::started(pid).unwrap().unwrap();
        let mut windows = Windows { told: true, ..Default::default() };
        while_told(pid, None, || windows.turned_to(Some((pid, "my-app".into()))));
        assert_eq!(windows.front, None);
        windows.open([pid]);
        assert_eq!(windows.front, Some(Front { pid, start, name: "my-app".into() }));
        let mut windows = Windows { told: true, ..Default::default() };
        while_told(pid, None, || windows.turned_to(Some((pid, "my-app".into()))));
        let active = windows.unsure[&pid].seen;
        while crate::ticks() <= active + 1 {
            std::thread::yield_now();
        }
        while_told(pid, None, || windows.open([pid]));
        let another = Proc { start: active + 1, ..proc(pid, 1, "") };
        while_told(pid, Some(another.start), || windows.ask_again());
        assert_eq!((windows.may_have_one(&another), windows.has_had(&another), windows.front), (true, false, None));
    }

    /// `cargo run` from a terminal, its app with a window, and a
    /// development server's browser: what a person would call background
    /// work, as the active window moves.
    #[test]
    fn what_a_build_starts_is_background_until_its_window_is_used() {
        let mut procs = vec![
            proc(10, 1, "bash"),
            proc(11, 10, "cargo"),
            proc(12, 11, "sh"),
            proc(13, 12, "rustc"),
            proc(20, 11, "my-app"),
            proc(21, 20, "my-app-worker"),
            proc(30, 1, "chrome"),
            proc(31, 30, "chrome"),
        ];
        let none = HashMap::new();
        let mut windows = Windows::default();
        let seen = look(&procs, &windows, &none);
        assert_eq!([10, 11, 12, 13, 20, 21, 30].map(|p| seen[&p].as_str()), ["other", "background ", "background cargo", "background ", "background cargo", "background cargo", "other"]);
        // Its window is used: the app and its worker are the person's,
        // the build stays background work.
        windows.front = front(20);
        windows.had.insert(20, 20);
        let seen = look(&procs, &windows, &none);
        assert_eq!([11, 13, 20, 21].map(|p| seen[&p].as_str()), ["background ", "background ", "own, inherited", "own, inherited"]);
        // And when another window is: they stay so.
        windows.front = front(30);
        windows.had.insert(30, 30);
        let seen = look(&procs, &windows, &none);
        assert_eq!([20, 21, 30, 31].map(|p| seen[&p].as_str()), ["own, inherited", "own, inherited", "own", "own"]);
        // A listed program's own window: the person's only while it is
        // the active one.
        windows.front = front(11);
        assert_eq!([11, 12, 13].map(|p| look(&procs, &windows, &none)[&p].clone()), ["own, inherited", "own, inherited", "background "]);
        // That app has ended, and its number is a build's now, which
        // app_server (restarting) hasn't said.
        windows.front = Some(Front { start: 3, ..front(11).unwrap() });
        assert_eq!(look(&procs, &windows, &none)[&11], "background ");
        // cargo ends, and what it started goes on: still background work,
        // by its name.
        windows.front = None;
        procs.retain(|p| p.pid != 11);
        for p in &mut procs {
            p.ppid = if p.ppid == 11 { 1 } else { p.ppid };
        }
        let left = HashMap::from([(12, before(12, "cargo", false)), (10, before(9, "cargo", false))]);
        let seen = look(&procs, &windows, &left);
        assert_eq!([12, 13, 20].map(|p| seen[&p].as_str()), ["background cargo", "background ", "own"]);
        assert_eq!(seen[&10], "other", "a pid used again is another process");
    }

    /// From a terminal, whose window the person has used, so all it starts
    /// is their own but what is on the list: `gradle`, once it has become
    /// `java`, stays background work, and so does what it starts, until it
    /// opens a window.
    #[test]
    fn a_listed_program_that_becomes_another_is_background_still() {
        let procs = [proc(5, 1, "olo-terminal"), proc(10, 5, "bash"), proc(11, 10, "java"), proc(12, 11, "javac"), proc(14, 10, "java")];
        let mut windows = Windows { front: front(5), had: HashMap::from([(5, 5)]), ..Windows::default() };
        // (14 was background work only by what started it.)
        let left = HashMap::from([(11, before(11, "gradle", true)), (14, before(14, "gradle", false))]);
        let seen = look(&procs, &windows, &left);
        assert_eq!([5, 10, 11, 12, 14].map(|p| seen[&p].as_str()), ["own", "own", "background gradle", "background gradle", "own"]);
        windows.had.insert(11, 11);
        assert_eq!(look(&procs, &windows, &left)[&11], "own, inherited");
    }

    /// A makefile that starts an app, or the sound server, doesn't make
    /// background work of it, nor of what it starts, but for a build by
    /// its own name.
    #[test]
    fn what_a_build_starts_that_never_is_background_work_isnt() {
        let procs = [proc(11, 1, "make"), proc(12, 11, "flatpak"), proc(13, 12, "gimp"), proc(14, 11, "pipewire"), proc(15, 13, "cargo"), proc(16, 11, "cc"), proc(20, 1, "pipewire")];
        let seen = look(&procs, &Windows::default(), &HashMap::new());
        assert_eq!([12, 13, 14].map(|p| seen[&p].as_str()), ["own, inherited"; 3]);
        assert_eq!([15, 16, 20].map(|p| seen[&p].as_str()), ["background ", "background make", "other"]);
    }
}
