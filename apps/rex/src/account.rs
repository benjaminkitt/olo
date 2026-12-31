//! The Account window's state: a far host's account made ready for
//! work in one go (Ben, 2026-11-22: "have a way in the rex app where i
//! can have rex auto-setup my user on a remote server like install
//! claude code, agy, codex … get everything up and running for a user
//! as quickly and easily as possible on a new remote server").
//!
//! What the account is given is a list of [`Item`]s in groups: the
//! steps of `olo_rex_client::ready` (programs found by name, the three
//! agents, git's identity), and Olo's skill for agents, which is a
//! file in the account's own home too (it was a section of the Host
//! window). How each stands is the hub's to know (`HostStands`, asked
//! of the host over SSH); here is which host the window is of, the
//! item being done now with the line its installer wrote last, those
//! waiting behind it, and what the host said of one that couldn't be
//! done. One is done at a time on a host, off the connection's own
//! path, shown as it goes and stopped on Stop; one that fails doesn't
//! keep the rest from being tried. The window is of one host at a time
//! (there is one Account window), and each host keeps its own: what is
//! being done there goes on while the window is closed or of another
//! host, with its own queue and its own Stop, and is there when the
//! window is of that host again. A failure there while the window was
//! of another host is kept until the window has shown it.

use std::{sync::Arc, time::Instant};

use olo_rex_client::ready::Step;
use olo_sync::Mutex;

use crate::hub::{HostOp, HostThing, RexHub};

pub use olo_rex_panels::account::{Doing, Item, Shown};

/// Each host's account that the window shows or that work goes on in,
/// and the host the window is of.
struct Live {
    hosts: Vec<Host>,
    window: Option<String>,
    /// The number the last item begun (or stopped) took: each is new.
    runs: u64,
}

/// A host's account: what the window shows of it, the item begun there
/// last, and what stops that item.
struct Host {
    shown: Shown,
    /// The number of the item under way here: its end is heard only
    /// while it is still this number (not once it was stopped, or
    /// another was begun).
    run: u64,
    stop: Option<tokio::task::AbortHandle>,
    /// An item failed here while the window was of another host: kept
    /// until the window has been of this one.
    unseen: bool,
}

impl Host {
    fn of(shown: Shown) -> Host {
        Host { shown, run: 0, stop: None, unseen: false }
    }
}

impl Live {
    fn host(&mut self, key: &str) -> Option<&mut Host> {
        self.hosts.iter_mut().find(|host| host.shown.key == key)
    }

    /// The host the window is of.
    fn shown(&mut self) -> Option<&mut Host> {
        let key = self.window.clone()?;
        self.host(&key)
    }

    fn shown_for(&mut self, key: &str, instance: u64) -> Option<&mut Host> {
        if key.is_empty() || instance == 0 || self.window.as_deref() != Some(key) {
            return None;
        }
        self.host(key).filter(|h| h.shown.host_instance_id == instance)
    }

    /// A number no item has had.
    fn fresh(&mut self) -> u64 {
        self.runs += 1;
        self.runs
    }

    /// Lets go of each host the window isn't of, with nothing being
    /// done or waiting there and no failure it hasn't shown.
    fn tidy(&mut self) {
        let window = self.window.clone();
        self.hosts.retain(|host| host.shown.busy() || host.shown.checking || host.unseen || window.as_deref() == Some(host.shown.key.as_str()));
    }
}

static LIVE: Mutex<Live> = Mutex::new(Live { hosts: Vec::new(), window: None, runs: 0 });
/// When the window was last told of a line (an installer's bar writes
/// many a second: the window is told of ten).
static TOLD: Mutex<Option<Instant>> = Mutex::new(None);

fn live() -> olo_sync::MutexGuard<'static, Live> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host the window is of, if it is open (or something is still
/// being done to its account).
pub fn current() -> Option<Shown> {
    live().shown().map(|host| host.shown.clone())
}

pub fn selected(key: &str, instance: u64) -> bool {
    live().shown_for(key, instance).is_some()
}

/// A settings copy owns its place in the queue even when the window
/// switches hosts. Stop releases a waiting copy immediately.
pub(crate) fn settings_copy(key: &str, instance: u64) -> Option<&'static str> {
    let mut live = live();
    let host = live.host(key).filter(|host| host.shown.host_instance_id == instance)?;
    if host.shown.doing(Item::Carry).is_some() { Some(olo_kit::words::tr("Copying…")) } else { host.shown.queue.contains(&Item::Carry).then(|| olo_kit::words::tr("Queued")) }
}

fn selection() -> Option<(String, u64)> {
    live().shown().map(|h| (h.shown.key.clone(), h.shown.host_instance_id))
}

/// The hub calls this while replacing the host, before a new account can
/// open under the same key. Remove the queue before an old worker can finish.
pub(crate) fn retire(key: &str, instance: u64) -> bool {
    let mut live = live();
    let Some(index) = live.hosts.iter().position(|h| h.shown.key == key && h.shown.host_instance_id == instance) else { return false };
    let host = live.hosts.remove(index);
    if live.window.as_deref() == Some(key) {
        live.window = None;
    }
    drop(live);
    if let Some(stop) = host.stop {
        stop.abort();
    }
    crate::ui::account_changed();
    host.shown.busy() || host.shown.checking
}

/// This computer's name and address for git, from git's own files (the
/// person's, then the one under the config folder). Rex's demo has a
/// made-up one, and so do its tests: a test never reads the account's
/// files, and what a failing one prints never names the person.
fn this_computers_git() -> Option<(String, String)> {
    if crate::server::demo_mode() || cfg!(test) {
        return Some(("You".to_owned(), "you@example.org".to_owned()));
    }
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    let config = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"));
    [home.join(".gitconfig"), config.join("git/config")].iter().find_map(|path| std::fs::read_to_string(path).ok().and_then(|text| olo_rex_client::ready::who_in(&text)))
}

/// Who the person is on this computer: who SSH signs in as on a host
/// whose address names nobody (the window's head says it). Rex's demo
/// and its tests have a made-up one.
fn here() -> String {
    if crate::server::demo_mode() || cfg!(test) { "you".to_owned() } else { std::env::var("USER").unwrap_or_default() }
}

/// Open the account of the current remote host under `key`.
/// (What is being done on another host's account goes on, with its own
/// queue and Stop, and is shown again when the window is of that host.)
/// The host is asked how its account stands.
pub fn open(hub: &Arc<RexHub>, key: &str) -> bool {
    let instance = {
        // Use the same lock order as host removal. A rename keeps its
        // instance and ongoing work. A replacement gets a fresh account.
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(registered) = state.hosts.get(key).filter(|h| !h.is_local) else { return false };
        let instance = registered.host_instance_id;
        let name = &registered.label;
        let mut live = live();
        // (The demo's is made up afresh each time, at the state it is
        // set to show.)
        if crate::server::demo_mode() {
            live.hosts.clear();
        }
        match live.host(key) {
            Some(host) => {
                host.shown.name = name.to_owned();
                host.unseen = false;
            }
            None => live.hosts.push(Host::of(Shown { key: key.to_owned(), host_instance_id: instance, name: name.to_owned(), ..demo() })),
        }
        live.window = Some(key.to_owned());
        live.tidy();
        instance
    };
    // (Git's file is read off the window's thread.)
    let of = key.to_owned();
    std::thread::spawn(move || {
        let who = this_computers_git();
        if let Some(host) = live().host(&of).filter(|h| h.shown.host_instance_id == instance) {
            host.shown.who = who;
            host.shown.here = here();
        }
        crate::ui::account_changed();
    });
    check_for(hub, key, instance)
}

/// The demo's window in a state of its own, for its pictures
/// (`OLO_REX_DEMO_ACCOUNT`: `doing`, an item under way and one
/// waiting; `failed`, one that couldn't be done; `asking`, before the
/// host has answered).
fn demo() -> Shown {
    if !crate::server::demo_mode() {
        return Shown::default();
    }
    let who = this_computers_git();
    match crate::asks::demo_stage("OLO_REX_DEMO_ACCOUNT").as_deref() {
        Some("doing") => Shown {
            doing: Some(Doing { item: Item::Step(Step::Codex), line: "Downloading Codex 0.172.0 for x86_64-unknown-linux-musl…  62%".into(), removing: false, of: None }),
            queue: vec![Item::Step(Step::Antigravity), Item::Carry, Item::Skill],
            who,
            ..Shown::default()
        },
        Some("failed") => Shown { failed: vec![(Item::Step(Step::Codex), "curl: (6) Could not resolve host: chatgpt.com".into())], who, ..Shown::default() },
        Some("asking") => Shown { checking: true, who, ..Shown::default() },
        Some("cloning") => Shown {
            doing: Some(Doing { item: Item::Repos, line: "Receiving objects:  62% (1240/2000), 3.10 MiB | 2.40 MiB/s".into(), removing: false, of: Some("website".into()) }),
            who,
            ..Shown::default()
        },
        // (The agents' sessions being copied, how far it is.)
        Some("copying") => Shown { doing: Some(Doing { item: Item::Sessions, line: "38%  ·  0.5 of 1.2 GB  ·  about 2 minutes left".into(), removing: false, of: None }), who, ..Shown::default() },
        Some("copyfailed") => Shown { failed: vec![(Item::Sessions, "tar: .claude/projects: Cannot mkdir: No space left on device".into())], who, ..Shown::default() },
        Some("clonefailed") => Shown { failed: vec![(Item::Repos, "git@git.example.org: Permission denied (publickey).".into())], failed_repo: Some("website".into()), who, ..Shown::default() },
        _ => Shown { who, ..Shown::default() },
    }
}

/// The window closed: with nothing being done on its host, it is of no
/// host. (The demo's made-up "being done" is nothing to wait for.)
pub fn close() {
    let mut live = live();
    if crate::server::demo_mode() {
        live.hosts.clear();
        live.window = None;
        return;
    }
    if live.shown().is_some_and(|host| host.shown.busy()) {
        return;
    }
    live.window = None;
    live.tidy();
}

/// Asks the window's host again how its account stands (and whether
/// the skill is there).
pub fn check(hub: &Arc<RexHub>) {
    if let Some((key, instance)) = selection() {
        check_for(hub, &key, instance);
    }
}

pub fn check_for(hub: &Arc<RexHub>, expected: &str, instance: u64) -> bool {
    let key = {
        let mut live = live();
        let Some(host) = live.shown_for(expected, instance) else { return false };
        if host.shown.checking || crate::server::demo_mode() {
            return true;
        }
        host.shown.checking = true;
        host.shown.key.clone()
    };
    crate::ui::account_changed();
    let (of, again) = (key.clone(), hub.clone());
    hub.ask_account_for(&key, Some(instance), move || {
        let of_skill = of.clone();
        again.check_host_for(&of_skill.clone(), Some(instance), move || {
            {
                let mut live = live();
                if let Some(host) = live.host(&of_skill).filter(|h| h.shown.host_instance_id == instance) {
                    host.shown.checking = false;
                    live.tidy();
                }
            }
            crate::ui::account_changed();
        });
    });
    true
}

/// `items` done on the window's host, one after another, behind
/// whatever is being done there already.
/// Check the displayed key under the lock that guards the queue.
pub fn run_for(hub: &Arc<RexHub>, items: &[Item], expected: &str) -> bool {
    selection().is_some_and(|(_, instance)| run_on(hub, items, expected, instance))
}

pub fn run_on(hub: &Arc<RexHub>, items: &[Item], expected: &str, instance: u64) -> bool {
    // Read subscriptions before taking any host lock. Opening a comparison
    // and admitting Copy take the hub, account and settings locks in order.
    let copying = items.contains(&Item::Carry);
    let visible = copying && crate::manage::carry_shown(expected, instance);
    let key = {
        let _state = copying.then(|| hub.state.lock().unwrap_or_else(|e| e.into_inner()));
        let mut live = live();
        let Some(host) = live.shown_for(expected, instance) else { return false };
        let shown = &mut host.shown;
        if !shown.busy() {
            shown.ran = 0;
        }
        for &item in items {
            if shown.doing(item).is_some() || shown.queue.contains(&item) {
                continue;
            }
            shown.failed.retain(|(i, _)| *i != item);
            if item == Item::Carry
                && let Err(why) = crate::carry::before_account_copy(expected, instance, visible)
            {
                shown.failed.push((item, why));
                continue;
            }
            shown.queue.push(item);
        }
        shown.key.clone()
    };
    next(hub, &key, instance);
    true
}

/// The skill taken off the window's host (the one thing here that is).
pub fn remove_skill(hub: &Arc<RexHub>, expected: &str, instance: u64) -> bool {
    let (key, n) = {
        let mut live = live();
        let n = live.fresh();
        let Some(host) = live.shown_for(expected, instance) else { return false };
        if host.shown.busy() {
            return true;
        }
        host.shown.doing = Some(Doing { item: Item::Skill, line: String::new(), removing: true, of: None });
        host.shown.failed.retain(|(i, _)| *i != Item::Skill);
        host.run = n;
        (host.shown.key.clone(), n)
    };
    crate::ui::account_changed();
    let (of, again) = (key.clone(), hub.clone());
    let stop = hub.change_host_for(&key, Some(instance), HostThing::Skill, HostOp::Remove, move |result| ended(&again, &of, instance, n, Item::Skill, result));
    keep_stop(&key, instance, n, stop);
    true
}

/// `item`, begun on the host `key` as number `n`, ended: how, and on to
/// the next there. Nothing where `n` is no longer that host's (the item
/// was stopped, or another was begun since).
fn ended(hub: &Arc<RexHub>, key: &str, instance: u64, n: u64, item: Item, result: Result<(), String>) {
    let ask = {
        let mut live = live();
        let window = live.window.clone();
        let Some(host) = live.host(key).filter(|host| host.shown.host_instance_id == instance && host.run == n) else { return };
        host.stop = None;
        let shown = &mut host.shown;
        let of = shown.doing(item).and_then(|doing| doing.of.clone());
        if shown.doing(item).is_some() {
            shown.doing = None;
            shown.ran += 1;
        }
        if item == Item::Repos {
            shown.failed_repo = of.filter(|_| result.is_err());
        }
        if let Err(said) = result {
            shown.failed.retain(|(i, _)| *i != item);
            shown.failed.push((item, said));
            host.unseen |= window.as_deref() != Some(key);
        }
        window.as_deref() == Some(key) && host.shown.queue.is_empty()
    };
    // (The last of a run: the host asked how all of it stands now. One
    // item's doing changes another's standing: the skill's set-up
    // writes into the settings that were just copied.)
    if ask {
        check_for(hub, key, instance);
    }
    next(hub, key, instance);
}

/// The first of those waiting on the host `key` begun, if nothing is
/// being done there.
fn next(hub: &Arc<RexHub>, key: &str, instance: u64) {
    let (item, who, n) = {
        let mut live = live();
        let n = live.fresh();
        let Some(host) = live.host(key).filter(|host| host.shown.host_instance_id == instance && host.shown.doing.is_none() && !host.shown.queue.is_empty()) else {
            drop(live);
            crate::ui::account_changed();
            return;
        };
        let item = host.shown.queue.remove(0);
        host.shown.doing = Some(Doing { item, line: String::new(), removing: false, of: None });
        host.run = n;
        host.stop = None;
        (item, host.shown.who.clone(), n)
    };
    crate::ui::account_changed();
    let (of_line, of_done, again) = (key.to_owned(), key.to_owned(), hub.clone());
    let said = move |line: &str| {
        if let Some(doing) = live().host(&of_line).filter(|host| host.shown.host_instance_id == instance && host.run == n).and_then(|host| host.shown.doing.as_mut()).filter(|doing| doing.item == item)
        {
            // (The clones' run names each as it begins on it.)
            if let Some(name) = line.strip_prefix("Cloning ").and_then(|rest| rest.strip_suffix('…')) {
                doing.of = Some(name.to_owned());
            }
            doing.line = line.to_owned();
        }
        let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
        if told.is_none_or(|told| told.elapsed() >= std::time::Duration::from_millis(100)) {
            *told = Some(Instant::now());
            drop(told);
            crate::ui::account_changed();
        }
    };
    let done = move |result| ended(&again, &of_done, instance, n, item, result);
    let stop = match item {
        Item::Step(step) => hub.ready_step(key, instance, step, who, said, done),
        Item::Sessions => hub.copy_sessions(key, instance, said, done),
        Item::Repos => hub.clone_repos(key, instance, said, done),
        Item::Carry => hub.carry_settings(key, instance, done),
        Item::Skill => hub.change_host_for(key, Some(instance), HostThing::Skill, HostOp::Install, done),
    };
    keep_stop(key, instance, n, stop);
}

fn keep_stop(key: &str, instance: u64, n: u64, stop: Option<tokio::task::AbortHandle>) {
    // (None: it couldn't be begun, and `ended` has heard so already. Its
    // Stop is kept while it is still this host's item under way; else
    // it has ended, or was stopped before its Stop was kept, and is
    // stopped now, which does nothing to one that has ended.)
    if let Some(stop) = stop {
        let mut live = live();
        match live.host(key).filter(|host| host.shown.host_instance_id == instance && host.run == n && host.shown.doing.is_some()) {
            Some(host) => host.stop = Some(stop),
            None => stop.abort(),
        }
    }
}

/// What is being done on the window's host stopped (its script on the
/// host ends with it; what is there already stays), and what waited
/// behind it let go; the host asked how things stand now. Another
/// host's work goes on.
pub fn stop(hub: &Arc<RexHub>) {
    if let Some((key, instance)) = selection() {
        stop_for(hub, &key, instance);
    }
}

pub fn stop_for(hub: &Arc<RexHub>, expected: &str, instance: u64) -> bool {
    {
        let mut live = live();
        let n = live.fresh();
        let Some(host) = live.shown_for(expected, instance) else { return false };
        // Let a single settings or skill write finish on this host.
        // Retiring the host itself cancels those writes too.
        if host.shown.doing.as_ref().is_some_and(|doing| matches!(doing.item, Item::Step(_) | Item::Repos | Item::Sessions)) {
            host.shown.doing = None;
            // (Its end, if it still comes, is no longer this host's.)
            host.run = n;
            if let Some(stop) = host.stop.take() {
                stop.abort();
            }
        }
        host.shown.queue.clear();
    }
    crate::ui::account_changed();
    check_for(hub, expected, instance);
    true
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::HashMap,
        io::Read,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        time::Duration,
    };

    use olo_rex_client::{RexEndpoint, SshSessionPool, SshTarget};

    use super::*;
    use crate::hub::HostRuntime;

    /// The window's state is the app's alone: its tests take turns, and
    /// so does any test elsewhere that opens or closes the window.
    static TURN: Mutex<()> = Mutex::new(());

    pub(crate) fn turn() -> olo_sync::MutexGuard<'static, ()> {
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What the window shows of a host is kept while it is of that
    /// host, and while something is being done there the window's
    /// closing doesn't forget it.
    #[test]
    fn the_window_keeps_what_is_being_done_when_it_closes() {
        let _turn = turn();
        let of = |shown: Shown| {
            let mut live = live();
            live.hosts = vec![Host::of(shown)];
            live.window = Some("a".into());
        };
        of(Shown { key: "a".into(), name: "far".into(), ..Shown::default() });
        close();
        assert_eq!(current(), None, "nothing being done: of no host");
        let claude = Item::Step(Step::Claude);
        of(Shown { key: "a".into(), name: "far".into(), doing: Some(Doing { item: claude, line: "Downloading…".into(), removing: false, of: None }), queue: vec![Item::Skill], ..Shown::default() });
        close();
        let kept = current().unwrap();
        assert!(kept.busy() && kept.doing(claude).is_some());
        assert_eq!(kept.failed(Item::Skill), None);
        let mut live = live();
        live.hosts.clear();
        live.window = None;
    }

    // Keep the private manage socket's hosts busy so Clone can only
    // queue work. Neither host has a transport or a worker.
    pub(crate) fn busy_accounts(hub: &RexHub) {
        for key in ["alpha", "beta"] {
            let host = HostRuntime::test_connected(key, HashMap::new());
            let host_instance_id = host.host_instance_id;
            hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.insert(key.into(), host);
            live().hosts.push(Host::of(Shown {
                key: key.into(),
                host_instance_id,
                name: "Build".into(),
                checking: true,
                doing: Some(Doing { item: Item::Step(Step::Codex), line: String::new(), removing: false, of: None }),
                ..Shown::default()
            }));
        }
    }

    pub(crate) fn busy_alpha(hub: &RexHub) {
        busy_accounts(hub);
        live().window = Some("alpha".into());
    }

    pub(crate) fn hold_step(hub: &RexHub) -> tokio::task::JoinHandle<()> {
        let step = hub.rt.spawn(std::future::pending::<()>());
        let mut live = live();
        let host = live.shown().unwrap();
        host.shown.doing = Some(Doing { item: Item::Step(Step::Codex), line: String::new(), removing: false, of: None });
        host.stop = Some(step.abort_handle());
        step
    }

    #[test]
    fn a_repositories_click_cannot_follow_the_account_window_to_another_host() {
        use olo_rex_panels::repos_panel::ReposAsk;
        let _turn = turn();
        let hub = RexHub::test_offline(|_| {});
        // Both hosts have an item in flight. A request may only enter
        // their queues. The offline hub has no targets or transports.
        let previous = std::mem::take(&mut live().hosts);
        let previous_window = live().window.take();
        busy_alpha(&hub);
        // Repositories prepares its Clone action while it says "On alpha".
        // Before the action reaches the app another window shows beta.
        let request = |host: &str| {
            assert_eq!(current().unwrap().key, host);
            serde_json::to_value(ReposAsk::CloneOn { host: host.into(), host_instance_id: current().unwrap().host_instance_id }).unwrap()
        };
        let from_alpha = request("alpha");
        live().window = Some("beta".into());
        let stale = crate::asks::repos_ask(&hub, serde_json::from_value(from_alpha).unwrap());
        let unbound = crate::asks::repos_ask(&hub, ReposAsk::Clone);
        let after_old = current().unwrap().queue;
        let from_beta = request("beta");
        let fresh = crate::asks::repos_ask(&hub, serde_json::from_value(from_beta).unwrap());
        let after_fresh = current().unwrap().queue;
        live().hosts = previous;
        live().window = previous_window;
        assert!(stale.is_err() && unbound.is_err());
        assert!(fresh.is_ok());
        assert_eq!(after_fresh, [Item::Repos], "the current host's own request must work");
        assert!(after_old.is_empty(), "a click for alpha enqueued a clone on beta: {after_old:?}");
    }

    /// A far host's SSH port, the test's own on loopback, that never
    /// answers: each connection is held until the port is ended, which
    /// closes those held and each that comes after at once.
    struct Port {
        addr: std::net::SocketAddr,
        scratch: tempfile::TempDir,
        came: Arc<AtomicUsize>,
        /// Connections closed from the other end.
        gone: Arc<AtomicUsize>,
        end: Arc<AtomicBool>,
        quit: Arc<AtomicBool>,
    }

    impl Port {
        fn new() -> Port {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = Port {
                addr: listener.local_addr().unwrap(),
                scratch: crate::test_dir::with_limit("rex-account-", 88),
                came: Arc::default(),
                gone: Arc::default(),
                end: Arc::default(),
                quit: Arc::default(),
            };
            let (came, gone, end, quit) = (port.came.clone(), port.gone.clone(), port.end.clone(), port.quit.clone());
            std::thread::spawn(move || {
                let mut held: Vec<std::net::TcpStream> = Vec::new();
                while !quit.load(SeqCst) {
                    if let Ok((stream, _)) = listener.accept() {
                        came.fetch_add(1, SeqCst);
                        stream.set_nonblocking(true).unwrap();
                        held.push(stream);
                    }
                    if end.load(SeqCst) {
                        held.clear();
                    }
                    // (What comes is the client's greeting, never answered.)
                    held.retain_mut(|stream| match stream.read(&mut [0; 512]) {
                        Ok(0) => {
                            gone.fetch_add(1, SeqCst);
                            false
                        }
                        Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
                            gone.fetch_add(1, SeqCst);
                            false
                        }
                        _ => true,
                    });
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            port
        }

        fn endpoint(&self) -> RexEndpoint {
            let mut target = SshTarget::parse(&format!("ssh://tester@127.0.0.1:{}", self.addr.port())).unwrap();
            target.agent_socket = Some(self.scratch.path().join("no-agent.sock"));
            // (No SSH config of the account's is read: none of its ProxyCommands started.)
            target.config_file = Some(std::path::PathBuf::from("/dev/null"));
            RexEndpoint::Ssh { target, pool: Arc::new(SshSessionPool::default()), askpass: None }
        }
    }

    impl Drop for Port {
        fn drop(&mut self) {
            self.quit.store(true, SeqCst);
        }
    }

    /// The hub's tasks run until `done`, for 5 s at the most.
    fn drive(hub: &RexHub, what: &str, done: impl Fn() -> bool) {
        hub.rt.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < deadline, "{what}: not in 5 s");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
    }

    #[test]
    fn returning_to_an_account_keeps_its_pending_check() {
        let _turn = turn();
        let hub = RexHub::test_offline(|_| {});
        let port = Port::new();
        let mut first = HostRuntime::test_connected("first", HashMap::new());
        first.endpoint = Some(port.endpoint());
        hub.state.lock().unwrap().hosts.insert("first".into(), first);
        hub.state.lock().unwrap().hosts.insert("second".into(), HostRuntime::test_connected("second", HashMap::new()));

        assert!(open(&hub, "first"));
        drive(&hub, "the first account check", || port.came.load(SeqCst) > 0);
        // The pending check has its own connection. A duplicate check
        // during this disconnect would return at once and hide it.
        hub.state.lock().unwrap().hosts.get_mut("first").unwrap().endpoint = None;
        assert!(open(&hub, "second"));
        assert!(open(&hub, "first"));
        assert!(current().unwrap().checking);
        port.end.store(true, SeqCst);
        drive(&hub, "the original check to finish", || !current().unwrap().checking);
        close();
    }

    /// The window moved from one host to another while the first's item
    /// ran, and the second's begun: each host keeps its own item, Stop
    /// and failure. (Before, the second's Stop took the place of the
    /// first's and the first's end let go of it, so Stop stopped
    /// neither; and the first's item and its failure were forgotten, so
    /// its window showed nothing being done and Run began it again.)
    #[test]
    fn each_host_keeps_its_own_item_stop_and_failure() {
        let _turn = turn();
        let hub = RexHub::test_offline(|_| {});
        let (a, b) = (Port::new(), Port::new());
        for key in ["a", "b"] {
            hub.state.lock().unwrap().hosts.insert(key.into(), HostRuntime::test_connected(key, HashMap::new()));
        }
        // (A host is reached only while its item is begun: the window's
        // own asks of it, on opening and on Stop, end at once, so each
        // port's one connection is its item's.)
        let reach = |key: &str, port: Option<&Port>| {
            let endpoint = port.map(Port::endpoint);
            hub.state.lock().unwrap().hosts.get_mut(key).unwrap().endpoint = endpoint;
        };
        let claude = Item::Step(Step::Claude);
        let begin = |key: &str, port: &Port| {
            reach(key, Some(port));
            assert!(run_for(&hub, &[claude], key));
            reach(key, None);
        };
        assert!(open(&hub, "a"));
        begin("a", &a);
        assert!(open(&hub, "b"));
        begin("b", &b);
        drive(&hub, "each item's connection", || a.came.load(SeqCst) > 0 && b.came.load(SeqCst) > 0);

        // A's window again while its item runs: the item is there, and
        // Run doesn't begin it a second time.
        assert!(open(&hub, "a"));
        let shown = current().unwrap();
        assert!(shown.doing(claude).is_some(), "A's item, under way, isn't shown: {shown:?}");
        begin("a", &a);
        let shown = current().unwrap();
        assert!(shown.doing(claude).is_some() && shown.queue.is_empty(), "A's item was begun again: {shown:?}");

        // Back to B, and A's item ends: its host closes the connection.
        assert!(open(&hub, "b"));
        a.end.store(true, SeqCst);
        drive(&hub, "A's item's end", || live().host("a").is_some_and(|host| host.shown.doing.is_none()));

        // B's Stop stops B's item: its connection is let go of.
        stop(&hub);
        drive(&hub, "B's item stopped by its Stop", || b.gone.load(SeqCst) > 0);
        let shown = current().unwrap();
        assert!(!shown.busy() && shown.failed(claude).is_none(), "B, stopped: {shown:?}");

        // A's window again: what A's item ended with is there.
        assert!(open(&hub, "a"));
        let shown = current().unwrap();
        assert!(!shown.busy() && shown.failed(claude).is_some(), "A's failure, while the window was of B, is lost: {shown:?}");
        close();
        assert_eq!(current(), None, "nothing being done, the window closed: of no host");
    }

    #[test]
    fn every_item_has_a_name_of_its_own_and_is_in_a_group() {
        let all: Vec<Item> = Item::all().collect();
        assert_eq!(all.len(), 9);
        for item in &all {
            assert_eq!(Item::of(item.id()), Some(*item));
        }
        // (Every step of the client's is an item here.)
        assert!(Step::ALL.into_iter().all(|step| all.contains(&Item::Step(step))));
    }
}
